//! A demo world with everything that separate processes need to take part in it: the
//! server's configuration and one profile per principal.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use mas_core::Principal;
use mas_demo::{names, DemoOptions, DemoWorld, Language, CONSUMERS, PROVIDER};
use mas_server::{ServerConfig, TokenEntry};
use mas_vocab::{roles, DEFAULT_SPACE};

use crate::files::{create_private, create_private_dir, random_token};
use crate::participant::Participant;
use crate::profile::{FlowTuning, MergeTuning, Profile, RunnerTuning, Token, WorkerTuning};
use crate::proposal::Proposal;
use crate::span::Span;
use crate::{Error, Result};

/// How fast things move in a demo world. The libraries' defaults suit people and networks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    /// How long tasks, patches and requests stay claimed without renewal.
    pub lease: Span,
    /// How long an unclaimed task waits for its owner.
    pub stall_after: Span,
    /// Longest wait between two looks at the space.
    pub poll: Span,
    /// The hub's first pause before a task that failed is offered again.
    pub backoff_ms: u64,
}

/// What `mas world create` can be told.
#[derive(Debug, Clone)]
pub struct WorldOptions {
    /// What the services are written in.
    pub language: Language,
    /// Directory with the services, kits and scripted agents, in that language.
    pub fixtures: PathBuf,
    /// Address of the hub. The profiles contain it, so port 0 makes no sense.
    pub listen: SocketAddr,
    /// `None` for the libraries' defaults.
    pub pace: Option<Pace>,
    /// Further settings for all workers.
    pub worker: WorkerTuning,
}

/// A demo world on disk.
///
/// | Path | Contents |
/// |---|---|
/// | what [`DemoWorld`] documents | repositories, keys, kits |
/// | `server.toml` | configuration for `mas serve`, with the hashes of all tokens |
/// | `hub/space.sqlite` | the hub's database, once it has run |
/// | `profiles/<principal>.toml` | one participant each, with its token |
/// | `proposal.json` | the change alice proposes, for `mas propose` |
#[derive(Debug)]
pub struct WorldDir {
    /// The repositories, keys, policies and kits.
    pub world: DemoWorld,
}

impl WorldDir {
    /// Fails if no world can be built there. Makes nothing.
    pub fn check(dir: &Path, options: &WorldOptions) -> Result<()> {
        if options.listen.port() == 0 {
            return Err(Error::new("the hub of a world needs a fixed port"));
        }
        let services = [PROVIDER].into_iter().chain(CONSUMERS);
        let services = services.map(|realm| format!("service-{realm}"));
        let mut needed = services.chain(["agents".to_owned(), "kits".to_owned()]);
        if !needed.all(|name| options.fixtures.join(name).is_dir()) {
            let name = match options.language {
                Language::Python => "demo/fixtures",
                Language::Go => "demo/fixtures-go",
            };
            return Err(Error::new(format!(
                "the four services are not at {}. They are part of the source code; name the \
                 directory {name} of a checkout with --fixtures",
                options.fixtures.display()
            )));
        }
        if let Ok(mut entries) = std::fs::read_dir(dir) {
            if entries.next().is_some() {
                return Err(Error::new(format!("{} is not empty", dir.display())));
            }
        }
        Ok(())
    }

    /// Builds a world below `dir`, which must be missing or empty.
    pub async fn create(dir: &Path, options: &WorldOptions) -> Result<Self> {
        Self::check(dir, options)?;
        create_private_dir(dir)?;
        let scenario = DemoOptions {
            language: options.language,
            ..DemoOptions::default()
        };
        let world = DemoWorld::create(&options.fixtures, dir, scenario).await?;
        let this = WorldDir { world };

        let mut kernel = this.world.kernel_config();
        if let Some(pace) = &options.pace {
            kernel.backoff_base_ms = pace.backoff_ms;
        }
        for principal in &mut kernel.principals {
            // Which agent a worker drives is decided when it is started. It says so itself, in
            // its capacity and usage tuples.
            (principal.provider, principal.model) = (None, None);
        }
        let tokens = kernel
            .principals
            .iter()
            .map(|p| Ok((p.name.clone(), random_token()?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        create_private_dir(&this.path("profiles"))?;
        for principal in &kernel.principals {
            let token = Token::new(&tokens[&principal.name]);
            let profile = this.profile(principal, token, options);
            profile.save(&this.profile_path(&principal.name))?;
        }

        create_private_dir(&this.path("hub"))?;
        let server = ServerConfig {
            listen: options.listen,
            database: "hub/space.sqlite".into(),
            // Where the kits' archives are already.
            blobs: "blobs".into(),
            tokens: tokens
                .iter()
                .map(|(name, token)| TokenEntry::new(name, token))
                .collect(),
            limits: Default::default(),
            kernel,
        };
        let text = toml::to_string(&server)
            .map_err(|e| Error::new(format!("cannot write the server's configuration: {e}")))?;
        create_private(&this.server_config(), text.as_bytes())?;

        let proposal = Proposal {
            change: this.world.change(),
            task: this.world.expand_task(),
        };
        proposal.save(&this.path("proposal.json"), DEFAULT_SPACE)?;
        Ok(this)
    }

    /// Opens a world that [`Self::create`] has built.
    pub fn open(dir: &Path) -> Result<Self> {
        let world = DemoWorld::open(dir)?;
        Ok(WorldDir { world })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.world.work_dir().join(name)
    }

    /// The file for `mas serve --config`.
    pub fn server_config(&self) -> PathBuf {
        self.path("server.toml")
    }

    /// The hub's database.
    pub fn database(&self) -> PathBuf {
        self.path("hub/space.sqlite")
    }

    /// The file for `mas propose`.
    pub fn proposal(&self) -> PathBuf {
        self.path("proposal.json")
    }

    /// The root public key, for `mas evidence verify --root`.
    pub fn root_key(&self) -> PathBuf {
        self.path("keys/root.pub.json")
    }

    /// A principal's profile; for the names see [`mas_demo::names`].
    pub fn profile_path(&self, principal: &str) -> PathBuf {
        self.path("profiles").join(format!("{principal}.toml"))
    }

    /// Takes part as a principal of this world.
    pub fn participant(&self, principal: &str) -> Result<Participant> {
        Participant::load(&self.profile_path(principal))
    }

    fn profile(&self, principal: &Principal, token: Token, options: &WorldOptions) -> Profile {
        let name = &principal.name;
        let realms = self.world.realms().iter().map(|r| &r.tuple);
        let realms = realms.filter(|r| {
            principal.owner.as_ref() == Some(&r.owner) || *name == names::merge_actor(&r.realm)
        });
        // Admin and flow sign nothing.
        let signs = self.world.key(name).is_ok();
        let mut profile = Profile {
            url: format!("http://{}", options.listen),
            token,
            principal: name.clone(),
            person: principal.owner.clone(),
            space_id: self.world.space_id().into(),
            space: DEFAULT_SPACE.into(),
            key: signs.then(|| format!("../keys/{name}.json").into()),
            root: self.world.root_public(),
            realms: realms.map(|r| r.realm.clone()).collect(),
            worker: WorkerTuning::default(),
            runner: RunnerTuning::default(),
            merge: MergeTuning::default(),
            flow: FlowTuning::default(),
            bridge: None,
        };
        let pace = options.pace;
        match principal.role.as_str() {
            roles::AGENT => {
                profile.worker = WorkerTuning {
                    lease: pace.map(|p| p.lease),
                    poll: pace.map(|p| p.poll),
                    ..options.worker.clone()
                }
            }
            roles::RUNNER => {
                profile.runner = RunnerTuning {
                    lease: pace.map(|p| p.lease),
                    poll: pace.map(|p| p.poll),
                    ..RunnerTuning::default()
                }
            }
            roles::MERGE_ACTOR => {
                profile.merge = MergeTuning {
                    lease: pace.map(|p| p.lease),
                    poll: pace.map(|p| p.poll),
                    retry_after: pace.map(|p| p.poll),
                    ..MergeTuning::default()
                }
            }
            roles::FLOW => {
                profile.flow = FlowTuning {
                    stall_after: pace.map(|p| p.stall_after),
                    ..FlowTuning::default()
                }
            }
            _ => {}
        }
        profile
    }

    /// Puts the starting state into the space, each part as the principal that answers for
    /// it: admin and the owners. The hub must be running. Harmless to repeat.
    pub async fn seed(&self) -> Result<()> {
        // The closure can only report a `SpaceError`, so the profiles are read before.
        let mut clients = BTreeMap::new();
        for principal in self.world.kernel_config().principals {
            if matches!(principal.role.as_str(), roles::ADMIN | roles::OWNER) {
                let participant = self.participant(&principal.name)?;
                clients.insert(principal.name, participant.space().clone());
            }
        }
        let client = |name: &str| {
            clients.get(name).cloned().ok_or_else(|| {
                mas_core::SpaceError::invalid(format!("no profile of a principal {name:?}"))
            })
        };
        Ok(self.world.seed(client).await?)
    }
}
