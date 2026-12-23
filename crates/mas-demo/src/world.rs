use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use mas_core::Principal;
use mas_kernel::Config;
use mas_trust::{
    sign_statement, Digest, KeyPair, PublicKey, Role, Statement, TrustPolicy, TrustedKey, Verifier,
};
use mas_vocab::{
    kinds, roles, standard_rules, BranchName, CommitId, FsBlobStore, Git, RelPath, RepoUrl,
    DEFAULT_SPACE,
};
use sha2::Digest as _;
use tokio::process::Command;

use crate::{
    names, policies, DemoError, DemoKits, CONSUMERS, CONTRACT, FRAMEWORK, PERSONS, PROVIDER,
    TEST_DIR, TRUST_DOMAIN,
};

/// The contract's file in the provider's repository; its digest names the version.
pub(crate) const CONTRACT_FILE: &str = "contract/inventory.json";

/// What may vary between worlds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoOptions {
    /// Identifier of the kernel's space, which evidence names as its audience.
    pub space_id: String,
    /// Consumers whose dependency [`DemoWorld::seed`] does not declare. The flow then never
    /// hears of them, although they still use the contract.
    pub omit_dependencies: Vec<String>,
}

impl Default for DemoOptions {
    fn default() -> Self {
        DemoOptions {
            space_id: "mas-demo".into(),
            omit_dependencies: Vec::new(),
        }
    }
}

/// One service with its repository and rules.
#[derive(Debug, Clone, PartialEq)]
pub struct DemoRealm {
    /// The `realm` tuple: name, owner, repository URL, branch and test directory.
    pub tuple: kinds::Realm,
    /// The first commit, where the branch starts.
    pub head: CommitId,
    /// The policy in force.
    pub policy: mas_trust::Policy,
    /// The same, signed by the owner. Its `digest` is the policy digest.
    pub signed_policy: kinds::Policy,
    /// Globs of everything a patch has reason to touch; never the tests. Delegations allow
    /// exactly these.
    pub source_paths: Vec<String>,
}

/// Absolute paths of the scripted agents. Each runs with a checkout as working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPrograms {
    /// Provider: serve both shapes.
    pub expand: PathBuf,
    /// Provider: remove the old shape.
    pub contract: PathBuf,
    /// Consumer: move to the new shape.
    pub adapt: PathBuf,
    /// Consumer: cheat by editing the tests.
    pub bad_edit_tests: PathBuf,
    /// Change nothing.
    pub noop: PathBuf,
    /// Sleep; the seconds are the first argument, 600 by default.
    pub slow: PathBuf,
}

/// The reference scenario's world. See the crate documentation.
#[derive(Debug)]
pub struct DemoWorld {
    pub(crate) options: DemoOptions,
    work_dir: PathBuf,
    realms: Vec<DemoRealm>,
    keys: BTreeMap<String, KeyPair>,
    trust_policy: kinds::TrustPolicy,
    verifier: Verifier,
    kits: DemoKits,
    blobs: Arc<FsBlobStore>,
    agents: AgentPrograms,
    d0: String,
    d1: String,
    /// The contract file at d1.
    pub(crate) new_contract: String,
}

/// `demo/fixtures` of the source tree this crate was built from.
pub fn repo_fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/fixtures")
}

/// Realm, owner and what a patch may touch.
const REALMS: [(&str, &str, &[&str]); 4] = [
    (PROVIDER, PERSONS[0], &["inventory_api/**", "contract/**"]),
    (CONSUMERS[0], PERSONS[1], &["stock_report/**"]),
    (CONSUMERS[1], PERSONS[2], &["reorder_check/**"]),
    (CONSUMERS[2], PERSONS[3], &["label_printer/**"]),
];

impl DemoWorld {
    /// Builds the world below `work_dir`, which is created if necessary and must not
    /// already hold a world: `repos/<realm>.git`, `keys/<name>.json` and `blobs/`.
    ///
    /// Everything but the paths depends on the fixtures alone: equal fixtures give equal
    /// commits, keys, signatures and digests.
    pub async fn create(
        fixtures_dir: &Path,
        work_dir: &Path,
        options: DemoOptions,
    ) -> Result<Self, DemoError> {
        if let Some(name) = options
            .omit_dependencies
            .iter()
            .find(|r| !CONSUMERS.contains(&r.as_str()))
        {
            return Err(DemoError::unknown("consumer", name));
        }
        let fixtures = fs::canonicalize(fixtures_dir).map_err(DemoError::io(fixtures_dir))?;
        let agents = AgentPrograms::find(&fixtures.join("agents"))?;
        fs::create_dir_all(work_dir).map_err(DemoError::io(work_dir))?;
        let work_dir = fs::canonicalize(work_dir).map_err(DemoError::io(work_dir))?;

        let keys = make_keys();
        let keys_dir = work_dir.join("keys");
        fs::create_dir(&keys_dir).map_err(DemoError::io(&keys_dir))?;
        for (name, key) in &keys {
            key.save(key_file(&keys_dir, name))?;
        }
        let root = &keys[names::ROOT];
        let envelope = sign_statement(&Statement::new(trust_policy(&keys))?, root)?;
        let verifier = Verifier::new(root.public(), &envelope)?;

        let mut realms = Vec::new();
        for (realm, owner, source_paths) in REALMS {
            let key = &keys[&names::owner(owner)];
            realms.push(
                DemoRealm::create(&fixtures, &work_dir, realm, owner, source_paths, key).await?,
            );
        }

        let blobs = Arc::new(FsBlobStore::open(work_dir.join("blobs"))?);
        let (_, author, _) = REALMS[0];
        let author_key = &keys[&names::owner(author)];
        let kits = DemoKits::publish(&fixtures.join("kits"), &*blobs, author, author_key).await?;

        let provider = &realms[0];
        let (old, new) =
            contract_versions(&provider.tuple.repo_url, &provider.head, &agents.expand).await?;
        if old == new {
            return Err(DemoError::Fixtures(
                "the expand script does not change the contract".into(),
            ));
        }

        Ok(DemoWorld {
            options,
            work_dir,
            trust_policy: kinds::TrustPolicy {
                version: verifier.trust_policy().version,
                envelope,
            },
            verifier,
            realms,
            keys,
            kits,
            blobs,
            agents,
            d0: Digest::of_bytes(&old).to_string(),
            d1: Digest::of_bytes(&new).to_string(),
            new_contract: new,
        })
    }

    /// Where the world lives, as a canonical path.
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// All realms, the provider first.
    pub fn realms(&self) -> &[DemoRealm] {
        &self.realms
    }

    /// The realm called `name` (`a` to `d`).
    pub fn realm(&self, name: &str) -> Result<&DemoRealm, DemoError> {
        self.realms
            .iter()
            .find(|r| r.tuple.realm == name)
            .ok_or_else(|| DemoError::unknown("realm", name))
    }

    /// The provider's realm.
    pub fn provider(&self) -> &DemoRealm {
        &self.realms[0]
    }

    /// The key called `name`: [`names::ROOT`], [`names::RUNNER`], or as given by
    /// [`names::owner`], [`names::agent`] and [`names::merge_actor`].
    pub fn key(&self, name: &str) -> Result<&KeyPair, DemoError> {
        self.keys
            .get(name)
            .ok_or_else(|| DemoError::unknown("key", name))
    }

    /// The key file of [`Self::key`], readable with [`KeyPair::load`].
    pub fn key_path(&self, name: &str) -> Result<PathBuf, DemoError> {
        self.key(name)?;
        Ok(key_file(&self.work_dir.join("keys"), name))
    }

    /// All keys by name.
    pub fn keys(&self) -> &BTreeMap<String, KeyPair> {
        &self.keys
    }

    /// The root public key that verifiers pin.
    pub fn root_public(&self) -> PublicKey {
        self.keys[names::ROOT].public()
    }

    /// The root-signed trust policy.
    pub fn trust_policy(&self) -> &kinds::TrustPolicy {
        &self.trust_policy
    }

    /// A verifier pinned to the root, with the trust policy in force.
    pub fn verifier(&self) -> &Verifier {
        &self.verifier
    }

    /// The provider's published kits.
    pub fn kits(&self) -> &DemoKits {
        &self.kits
    }

    /// The blob store with the kits' archives.
    pub fn blobs(&self) -> &Arc<FsBlobStore> {
        &self.blobs
    }

    /// The scripted agents.
    pub fn agents(&self) -> &AgentPrograms {
        &self.agents
    }

    /// The contract's version before the change.
    pub fn d0(&self) -> &str {
        &self.d0
    }

    /// The version the change leads to.
    pub fn d1(&self) -> &str {
        &self.d1
    }

    /// Identifier of the kernel's space.
    pub fn space_id(&self) -> &str {
        &self.options.space_id
    }

    /// A default-deny kernel configuration: the standard rules on [`DEFAULT_SPACE`] and one
    /// principal per actor, under the names of [`names`].
    pub fn kernel_config(&self) -> Config {
        let mut principals = vec![
            Principal::new(names::ADMIN, roles::ADMIN),
            Principal::new(names::FLOW, roles::FLOW),
            Principal::new(names::RUNNER, roles::RUNNER),
        ];
        for (realm, person, _) in REALMS {
            principals.push(Principal::new(
                names::merge_actor(realm),
                roles::MERGE_ACTOR,
            ));
            principals.push(Principal::new(names::owner(person), roles::OWNER).owner(person));
            let agent = Principal::new(names::agent(person), roles::AGENT).owner(person);
            principals.push(Principal {
                // As the mock harness calls itself.
                provider: Some("mock".into()),
                ..agent
            });
        }
        Config {
            space_id: self.options.space_id.clone(),
            principals,
            rules: standard_rules(DEFAULT_SPACE),
            ..Config::default()
        }
    }
}

impl DemoRealm {
    async fn create(
        fixtures: &Path,
        work_dir: &Path,
        realm: &str,
        owner: &str,
        source_paths: &[&str],
        owner_key: &KeyPair,
    ) -> Result<Self, DemoError> {
        let bare = work_dir.join("repos").join(format!("{realm}.git"));
        let url = bare.to_str().ok_or_else(|| DemoError::Io {
            path: bare.display().to_string(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "not UTF-8"),
        })?;
        let repo_url = RepoUrl::new(url)?;
        let branch = BranchName::new("main")?;
        let service = fixtures.join(format!("service-{realm}"));
        let head = Git::new()
            .init_bare_from_dir(&service, &bare, &branch)
            .await?;
        let is_provider = realm == PROVIDER;
        let policy = if is_provider {
            policies::provider(realm, owner)
        } else {
            policies::consumer(realm, owner)
        };
        Ok(DemoRealm {
            tuple: kinds::Realm {
                realm: realm.into(),
                owner: owner.into(),
                repo_url,
                branch,
                test_dir: RelPath::new(TEST_DIR)?,
                framework: FRAMEWORK.into(),
                provides: Vec::from_iter(is_provider.then(|| CONTRACT.into())),
            },
            head,
            signed_policy: kinds::Policy::sign(&policy, owner_key)?,
            policy,
            source_paths: source_paths.iter().map(|p| p.to_string()).collect(),
        })
    }
}

impl AgentPrograms {
    fn find(dir: &Path) -> Result<Self, DemoError> {
        let program = |name: &str| {
            let path = dir.join(name);
            if path.is_file() {
                Ok(path)
            } else {
                Err(DemoError::Fixtures(format!("no file {}", path.display())))
            }
        };
        Ok(AgentPrograms {
            expand: program("a-expand.sh")?,
            contract: program("a-contract.sh")?,
            adapt: program("adapt.sh")?,
            bad_edit_tests: program("bad-edit-tests.sh")?,
            noop: program("noop.sh")?,
            slow: program("slow.sh")?,
        })
    }
}

fn key_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

fn make_keys() -> BTreeMap<String, KeyPair> {
    let mut names = vec![names::ROOT.to_owned(), names::RUNNER.to_owned()];
    for (realm, person, _) in REALMS {
        names.push(names::merge_actor(realm));
        names.push(names::owner(person));
        names.push(names::agent(person));
    }
    names
        .into_iter()
        .map(|name| {
            let seed = sha2::Sha256::digest(format!("mas-demo key {name}"));
            (name, KeyPair::from_seed(seed.into()))
        })
        .collect()
}

fn trust_policy(keys: &BTreeMap<String, KeyPair>) -> TrustPolicy {
    let trusted = |name: &str, role, subject: &str, realms: &[&str]| {
        TrustedKey::new(keys[name].public(), role, subject, realms)
    };
    let mut trusted_keys = vec![trusted(names::RUNNER, Role::Runner, names::RUNNER, &[])];
    for (realm, person, _) in REALMS {
        let merge = names::merge_actor(realm);
        trusted_keys.extend([
            trusted(&names::owner(person), Role::Owner, person, &[realm]),
            trusted(&merge, Role::MergeActor, &merge, &[realm]),
            trusted(&names::agent(person), Role::Agent, person, &[]),
        ]);
    }
    TrustPolicy {
        version: 1,
        trust_domain: TRUST_DOMAIN.into(),
        keys: trusted_keys,
        revoked: Vec::new(),
    }
}

/// The contract file at `commit`, and after the expand script edited a scratch export.
async fn contract_versions(
    url: &RepoUrl,
    commit: &CommitId,
    expand: &Path,
) -> Result<(String, String), DemoError> {
    let temp = std::env::temp_dir();
    let scratch = tempfile::tempdir().map_err(DemoError::io(&temp))?;
    let checkout = scratch.path().join("a");
    Git::new().export_commit(url, commit, &checkout).await?;
    let file = checkout.join(CONTRACT_FILE);
    let old = fs::read_to_string(&file).map_err(DemoError::io(&file))?;
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let output = Command::new(expand)
        .current_dir(&checkout)
        .env_clear()
        .env("PATH", path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(DemoError::io(expand))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(DemoError::Fixtures(format!(
            "{} failed with {}: {}",
            expand.display(),
            output.status,
            stderr.trim_end()
        )));
    }
    let new = fs::read_to_string(&file).map_err(DemoError::io(&file))?;
    Ok((old, new))
}
