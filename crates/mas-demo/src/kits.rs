use std::path::Path;

use mas_trust::{KeyPair, KitManifest, OracleClass};
use mas_vocab::kinds::TestKit;
use mas_vocab::{pack_dir, tree_digest, BlobStore};

use crate::{DemoError, Language, PROVIDER};

/// The provider's published kits. Archive and tree digest are of a kit's tests alone, with paths
/// relative to the manifest's `test_dir` ([`mas_vocab::TestFiles`]).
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
        language: Language,
        dir: &Path,
        blobs: &dyn BlobStore,
        author: &str,
        key: &KeyPair,
    ) -> Result<Self, DemoError> {
        let files = language.tests()?;
        let test_dir = files.dir();
        let publish = |name: &'static str, role: &'static str| async move {
            let tests = test_dir.in_checkout(&dir.join(name));
            let archive = blobs.put(&pack_dir(&tests)?).await?;
            let manifest = KitManifest {
                name: name.into(),
                role: role.into(),
                oracle: OracleClass::Provider,
                realm: Some(PROVIDER.into()),
                framework: language.framework().to_string(),
                test_dir: test_dir.to_string(),
                tree_digest: tree_digest(&tests)?,
                declared_tests: declared_tests(language, &tests)?,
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

/// The ids of all tests of a kit, sorted. Read from the source, because it takes a provider to
/// import or compile a kit.
fn declared_tests(language: Language, tests: &Path) -> Result<Vec<String>, DemoError> {
    let mut ids = Vec::new();
    let mut dirs = vec![(String::new(), tests.to_owned())];
    while let Some((prefix, dir)) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).map_err(DemoError::io(&dir))? {
            let path = entry.map_err(DemoError::io(&dir))?.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let below = format!("{prefix}{name}");
            if path.is_dir() {
                dirs.push((format!("{below}/"), path));
            } else {
                let source = std::fs::read(&path).map_err(DemoError::io(&path))?;
                ids.extend(language.tests_in(&below, &String::from_utf8_lossy(&source)));
            }
        }
    }
    if ids.is_empty() {
        return Err(DemoError::Fixtures(format!(
            "no tests in {}",
            tests.display()
        )));
    }
    ids.extend(language.implied_tests().iter().map(|id| id.to_string()));
    ids.sort();
    Ok(ids)
}
