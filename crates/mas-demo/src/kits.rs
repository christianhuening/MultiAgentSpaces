use std::path::Path;

use mas_trust::{KeyPair, KitManifest, OracleClass};
use mas_vocab::kinds::TestKit;
use mas_vocab::{pack_dir, tree_digest, BlobStore};

use crate::{DemoError, FRAMEWORK, PROVIDER, TEST_DIR};

/// The provider's published kits. Archive and tree digest are of a kit's test directory
/// itself, so the archive unpacks to what belongs *into* the manifest's `test_dir`.
#[derive(Debug, Clone, PartialEq)]
pub struct DemoKits {
    /// `inventory-v1`: the old shape, `qty`.
    pub v1: TestKit,
    /// `inventory-v2`: the new shape, `quantity`; with the old path off, no `qty`.
    pub v2: TestKit,
    /// `inventory-qty-removed`: no `qty` even with the old path on.
    pub qty_removed: TestKit,
}

impl DemoKits {
    /// Packs the kits below `dir`, puts the archives into `blobs` and signs the manifests.
    pub(crate) async fn publish(
        dir: &Path,
        blobs: &dyn BlobStore,
        author: &str,
        key: &KeyPair,
    ) -> Result<Self, DemoError> {
        let publish = |name: &'static str, role: &'static str| async move {
            let tests = dir.join(name).join(TEST_DIR);
            let archive = blobs.put(&pack_dir(&tests)?).await?;
            let manifest = KitManifest {
                name: name.into(),
                role: role.into(),
                oracle: OracleClass::Provider,
                realm: Some(PROVIDER.into()),
                framework: FRAMEWORK.into(),
                test_dir: TEST_DIR.into(),
                tree_digest: tree_digest(&tests)?,
                declared_tests: declared_tests(&tests)?,
                network: "none".into(),
            };
            let kit = TestKit::sign(&manifest, PROVIDER, author, archive, key)?;
            Ok::<_, DemoError>(kit)
        };
        Ok(DemoKits {
            v1: publish("inventory-v1", "old-shape").await?,
            v2: publish("inventory-v2", "new-shape").await?,
            qty_removed: publish("inventory-qty-removed", "removal").await?,
        })
    }

    /// All three.
    pub fn all(&self) -> [&TestKit; 3] {
        [&self.v1, &self.v2, &self.qty_removed]
    }
}

/// The ids `python3 -m unittest discover -s <dir>` gives the kit's tests, sorted. Read from
/// the source, because importing a kit needs a provider. Knows only the fixtures' plain
/// style; a test holds the result against the real thing.
fn declared_tests(dir: &Path) -> Result<Vec<String>, DemoError> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(DemoError::io(dir))? {
        let path = entry.map_err(DemoError::io(dir))?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Some(module) = name.strip_suffix(".py").filter(|n| n.starts_with("test")) else {
            continue;
        };
        let source = std::fs::read_to_string(&path).map_err(DemoError::io(&path))?;
        let mut class = None;
        for line in source.lines() {
            if let Some(rest) = line.strip_prefix("class ") {
                class = rest
                    .split_once("(unittest.TestCase)")
                    .map(|(name, _)| name.to_owned());
            } else if let (Some(class), Some(rest)) = (&class, line.strip_prefix("    def test")) {
                let method = rest.split('(').next().unwrap_or("");
                ids.push(format!("{module}.{class}.test{method}"));
            }
        }
    }
    if ids.is_empty() {
        return Err(DemoError::Fixtures(format!(
            "no tests in {}",
            dir.display()
        )));
    }
    ids.sort();
    Ok(ids)
}
