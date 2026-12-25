use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use mas_core::{Principal, Tuple};
use mas_kernel::Config;
use mas_trust::{
    sign_statement, Audience, Digest, KeyPair, Observed, PublicKey, Role, Statement, TrustError,
    TrustPolicy, TrustedKey, Verifier,
};
use mas_vocab::{
    kinds, roles, standard_rules, BranchName, CommitId, FsBlobStore, Git, Kind, RepoUrl,
    SignedKind, VocabError, DEFAULT_SPACE,
};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use tokio::process::Command;

use crate::file::{self, KitFiles, RealmFile, WorldFile};
use crate::{
    names, policies, DemoError, DemoKits, Language, CONSUMERS, CONTRACT, PERSONS, PROVIDER,
    TRUST_DOMAIN,
};

/// What may vary between worlds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DemoOptions {
    /// Identifier of the kernel's space, which policies, delegations, evidence, verdicts and
    /// merge records name as their audience.
    pub space_id: String,
    /// Consumers whose dependency [`DemoWorld::seed`] does not declare. The flow then never
    /// hears of them, although they still use the contract.
    pub omit_dependencies: Vec<String>,
    /// What the services are written in. The fixtures must be in the same language.
    pub language: Language,
}

impl Default for DemoOptions {
    fn default() -> Self {
        DemoOptions {
            space_id: "mas-demo".into(),
            omit_dependencies: Vec::new(),
            language: Language::default(),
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
    root: PublicKey,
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

/// The fixtures for the default options, those in Python: `demo/fixtures` of the source tree this
/// crate was built from.
pub fn repo_fixtures_dir() -> PathBuf {
    Language::default().fixtures_dir()
}

/// Realm and owner.
const REALMS: [(&str, &str); 4] = [
    (PROVIDER, PERSONS[0]),
    (CONSUMERS[0], PERSONS[1]),
    (CONSUMERS[1], PERSONS[2]),
    (CONSUMERS[2], PERSONS[3]),
];

impl DemoWorld {
    /// Builds the world below `work_dir`, which is created if necessary and must not
    /// already hold a world. The crate documentation says what is where. Other processes
    /// get the same world from [`Self::open`].
    ///
    /// Everything but the paths depends on the fixtures and the options alone: if they are
    /// equal, so are commits, keys, signatures and digests.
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
        let agents_dir = fixtures.join("agents");
        let agents = AgentPrograms::find(&agents_dir)?;
        fs::create_dir_all(work_dir).map_err(DemoError::io(work_dir))?;
        let work_dir = fs::canonicalize(work_dir).map_err(DemoError::io(work_dir))?;

        let keys = make_keys();
        let keys_dir = work_dir.join("keys");
        fs::create_dir(&keys_dir).map_err(DemoError::io(&keys_dir))?;
        for (name, key) in &keys {
            key.save(key_file(&keys_dir, name))?;
        }
        let root = keys[names::ROOT].public();
        file::write_public_key(&work_dir, &root)?;
        let trust = Statement::new(trust_policy(&keys, &options.space_id))?;
        let envelope = sign_statement(&trust, &keys[names::ROOT])?;
        let verifier = Verifier::new(root.clone(), &options.space_id, &envelope)?;

        let mut realms = Vec::new();
        let source_paths = options.language.source_paths();
        for ((realm, owner), source_paths) in REALMS.into_iter().zip(source_paths) {
            let key = &keys[&names::owner(owner)];
            realms.push(
                DemoRealm::create(
                    &options,
                    &fixtures,
                    &work_dir,
                    (realm, owner, source_paths),
                    key,
                )
                .await?,
            );
        }

        let blobs = Arc::new(FsBlobStore::open(work_dir.join("blobs"))?);
        let (_, author) = REALMS[0];
        let author_key = &keys[&names::owner(author)];
        let kits_dir = fixtures.join("kits");
        let kits =
            DemoKits::publish(options.language, &kits_dir, &*blobs, author, author_key).await?;

        let (old, new) = contract_versions(&options, &realms[0], &agents.expand).await?;
        if old == new {
            return Err(DemoError::Fixtures(
                "the expand script does not change the contract".into(),
            ));
        }

        let world = DemoWorld {
            options,
            work_dir,
            root,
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
        };
        world.to_file(agents_dir)?.write(&world.work_dir)?;
        Ok(world)
    }

    /// The world that [`Self::create`] has built below `work_dir`, perhaps in another
    /// process. Both agree on everything, except that [`Self::keys`] has only those keys
    /// whose files are there and may be read. Fails if there is no complete world.
    pub fn open(work_dir: &Path) -> Result<Self, DemoError> {
        let work_dir = fs::canonicalize(work_dir).map_err(DemoError::io(work_dir))?;
        let file = WorldFile::read(&work_dir)?;
        if file.work_dir != work_dir {
            let reason = format!("it was created at {}", file.work_dir.display());
            return Err(DemoError::world(&work_dir, reason));
        }

        let root = file::read_public_key(&work_dir)?;
        let trust_policy = kinds::TrustPolicy::from_tuple(&file.trust_policy)?;
        let space_id = &file.options.space_id;
        let verifier = Verifier::new(root.clone(), space_id, &trust_policy.envelope)?;
        let mut keys = BTreeMap::new();
        for name in key_names() {
            if let Some(key) = load_key(&key_file(&work_dir.join("keys"), &name))? {
                keys.insert(name, key);
            }
        }

        let realms = file
            .realms
            .into_iter()
            .map(|realm| DemoRealm::from_file(realm, &verifier))
            .collect::<Result<Vec<_>, _>>()?;
        // The provider must be the first, and all must be there.
        let names = realms.iter().map(|r| r.tuple.realm.as_str());
        if !names.eq(REALMS.iter().map(|(realm, _)| *realm)) {
            return Err(DemoError::world(
                &work_dir,
                "not the realms of the scenario",
            ));
        }
        let kit = |tuple| signed::<kinds::TestKit>(tuple, &verifier).map(|(kit, _)| kit);
        let kits = DemoKits {
            v1: kit(&file.kits.v1)?,
            v2: kit(&file.kits.v2)?,
            qty_removed: kit(&file.kits.qty_removed)?,
        };

        Ok(DemoWorld {
            options: file.options,
            realms,
            keys,
            root,
            trust_policy,
            verifier,
            kits,
            blobs: Arc::new(FsBlobStore::open(work_dir.join("blobs"))?),
            agents: AgentPrograms::find(&file.agents)?,
            d0: file.d0,
            d1: Digest::of_bytes(&file.new_contract).to_string(),
            new_contract: file.new_contract,
            work_dir,
        })
    }

    fn to_file(&self, agents: PathBuf) -> Result<WorldFile, DemoError> {
        let realms = self.realms.iter().map(|r| {
            Ok(RealmFile {
                realm: r.tuple.to_tuple(DEFAULT_SPACE)?,
                head: r.head.clone(),
                policy: r.signed_policy.to_tuple(DEFAULT_SPACE)?,
                source_paths: r.source_paths.clone(),
            })
        });
        Ok(WorldFile {
            format: file::FORMAT,
            work_dir: self.work_dir.clone(),
            options: self.options.clone(),
            agents,
            trust_policy: self.trust_policy.to_tuple(DEFAULT_SPACE)?,
            realms: realms.collect::<Result<_, DemoError>>()?,
            kits: KitFiles {
                v1: self.kits.v1.to_tuple(DEFAULT_SPACE)?,
                v2: self.kits.v2.to_tuple(DEFAULT_SPACE)?,
                qty_removed: self.kits.qty_removed.to_tuple(DEFAULT_SPACE)?,
            },
            d0: self.d0.clone(),
            new_contract: self.new_contract.clone(),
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
    /// [`names::owner`], [`names::agent`] and [`names::merge_actor`]. In a world that was
    /// opened, only if its file could be read.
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

    /// All keys by name; in a world that was opened, those whose files could be read.
    pub fn keys(&self) -> &BTreeMap<String, KeyPair> {
        &self.keys
    }

    /// The root public key that verifiers pin.
    pub fn root_public(&self) -> PublicKey {
        self.root.clone()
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

    /// What the services are written in.
    pub fn language(&self) -> Language {
        self.options.language
    }

    /// A default-deny kernel configuration: the standard rules on [`DEFAULT_SPACE`] and one
    /// principal per actor, under the names of [`names`].
    pub fn kernel_config(&self) -> Config {
        let mut principals = vec![
            Principal::new(names::ADMIN, roles::ADMIN),
            Principal::new(names::FLOW, roles::FLOW),
            Principal::new(names::RUNNER, roles::RUNNER),
        ];
        for (realm, person) in REALMS {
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
        options: &DemoOptions,
        fixtures: &Path,
        work_dir: &Path,
        (realm, owner, source_paths): (&str, &str, &[&str]),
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
        let tests = options.language.tests()?;
        let is_provider = realm == PROVIDER;
        let policy = if is_provider {
            policies::provider(&options.space_id, realm, owner, &tests)
        } else {
            policies::consumer(&options.space_id, realm, owner, &tests)
        };
        Ok(DemoRealm {
            tuple: kinds::Realm {
                realm: realm.into(),
                owner: owner.into(),
                repo_url,
                branch,
                test_dir: tests.dir().clone(),
                framework: tests.framework().to_string(),
                provides: Vec::from_iter(is_provider.then(|| CONTRACT.into())),
                go: Default::default(),
            },
            head,
            signed_policy: kinds::Policy::sign(&policy, owner_key)?,
            policy,
            source_paths: source_paths.iter().map(|p| p.to_string()).collect(),
        })
    }
}

impl DemoRealm {
    fn from_file(file: RealmFile, verifier: &Verifier) -> Result<Self, DemoError> {
        let (signed_policy, policy) = signed(&file.policy, verifier)?;
        Ok(DemoRealm {
            tuple: kinds::Realm::from_tuple(&file.realm)?,
            head: file.head,
            policy,
            signed_policy,
            source_paths: file.source_paths,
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

/// Reads a key file; `None` if this process has none or must not read it.
fn load_key(path: &Path) -> Result<Option<KeyPair>, DemoError> {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    match KeyPair::load(path) {
        Ok(key) => Ok(Some(key)),
        Err(TrustError::Io { source, .. })
            if matches!(source.kind(), NotFound | PermissionDenied) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// An item with the statement in it, if that is genuine and says the same.
fn signed<T: SignedKind>(
    tuple: &Tuple,
    verifier: &Verifier,
) -> Result<(T, T::Statement), DemoError> {
    let item = T::from_tuple(tuple)?;
    let verified = verifier.verify(item.envelope(), Observed::default())?;
    let statement = verified
        .get::<T::Statement>()
        .ok_or_else(|| TrustError::PredicateType(verified.predicate().predicate_type().into()))?;
    if let Some(field) = item.mismatch(&verified, statement) {
        let kind = T::KIND;
        return Err(VocabError::Mismatch { kind, field }.into());
    }
    let statement = statement.clone();
    Ok((item, statement))
}

fn key_names() -> Vec<String> {
    let mut names = vec![names::ROOT.to_owned(), names::RUNNER.to_owned()];
    for (realm, person) in REALMS {
        names.push(names::merge_actor(realm));
        names.push(names::owner(person));
        names.push(names::agent(person));
    }
    names
}

fn make_keys() -> BTreeMap<String, KeyPair> {
    key_names()
        .into_iter()
        .map(|name| {
            let seed = sha2::Sha256::digest(format!("mas-demo key {name}"));
            (name, KeyPair::from_seed(seed.into()))
        })
        .collect()
}

fn trust_policy(keys: &BTreeMap<String, KeyPair>, space_id: &str) -> TrustPolicy {
    let trusted = |name: &str, role, subject: &str, realms: &[&str]| {
        TrustedKey::new(keys[name].public(), role, subject, realms)
    };
    let mut trusted_keys = vec![trusted(names::RUNNER, Role::Runner, names::RUNNER, &[])];
    for (realm, person) in REALMS {
        let merge = names::merge_actor(realm);
        trusted_keys.extend([
            trusted(&names::owner(person), Role::Owner, person, &[realm]),
            trusted(&merge, Role::MergeActor, &merge, &[realm]),
            trusted(&names::agent(person), Role::Agent, person, &[]),
        ]);
    }
    TrustPolicy {
        audience: Audience::new(space_id),
        version: 1,
        trust_domain: TRUST_DOMAIN.into(),
        keys: trusted_keys,
        revoked: Vec::new(),
    }
}

/// The provider's contract file, as it is and after the expand script edited a scratch export.
async fn contract_versions(
    options: &DemoOptions,
    provider: &DemoRealm,
    expand: &Path,
) -> Result<(String, String), DemoError> {
    let temp = std::env::temp_dir();
    let mut scratch = tempfile::Builder::new();
    #[cfg(unix)]
    scratch.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let scratch = scratch.tempdir().map_err(DemoError::io(&temp))?;
    let checkout = scratch.path().join("a");
    Git::new()
        .export_commit(&provider.tuple.repo_url, &provider.head, &checkout)
        .await?;
    let file = checkout.join(options.language.contract_file());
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
