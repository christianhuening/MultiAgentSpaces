//! The assembled system in one process: a hub and all actors, talking over HTTP.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use mas_cli::actors::{self, AgentCommand, Ended, Extent, HarnessSpec, WorkDir};
use mas_cli::world::{Pace, WorldDir, WorldOptions};
use mas_cli::{Participant, Proposal, Span};
use mas_demo::{names, repo_fixtures_dir};
use mas_server::{ServerConfig, ServerHandle};
use mas_trust::TaskRole;
use mas_vocab::{scan_kind, Kind, Typed};
use tempfile::TempDir;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub const A_MINUTE: Duration = Duration::from_secs(60);

/// Shows what the actors log if a test fails or `--nocapture` is given.
pub fn log() {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(tracing::Level::INFO)
        .try_init();
}

/// A port that was free a moment ago.
pub fn free_port() -> SocketAddr {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.local_addr().unwrap()
}

pub fn pace() -> Pace {
    let span = |ms| Span(Duration::from_millis(ms));
    Pace {
        lease: span(3_000),
        stall_after: span(2_000),
        poll: span(500),
        backoff_ms: 100,
    }
}

pub async fn world(dir: &TempDir) -> WorldDir {
    let options = WorldOptions {
        language: Default::default(),
        fixtures: repo_fixtures_dir(),
        listen: free_port(),
        pace: Some(pace()),
        worker: Default::default(),
    };
    let world = WorldDir::create(&dir.path().join("world"), &options).await;
    world.unwrap()
}

pub struct Assembled {
    pub dir: TempDir,
    pub world: WorldDir,
    pub server: Option<ServerHandle>,
    pub cancel: CancellationToken,
    actors: JoinSet<(&'static str, mas_cli::Result<Ended>)>,
    pub observer: Participant,
}

pub fn program(path: &std::path::Path) -> AgentCommand {
    AgentCommand {
        program: path.to_owned(),
        args: Vec::new(),
    }
}

impl Assembled {
    /// The hub with the starting state, and no actor.
    pub async fn hub_only() -> Self {
        log();
        let dir = tempfile::tempdir().unwrap();
        let world = world(&dir).await;
        let config = ServerConfig::load(world.server_config()).unwrap();
        let server = mas_server::serve(config).await.unwrap();
        world.seed().await.unwrap();
        let observer = world.participant(names::ADMIN).unwrap();
        Assembled {
            dir,
            world,
            server: Some(server),
            cancel: CancellationToken::new(),
            actors: JoinSet::new(),
            observer,
        }
    }

    /// The hub, the flow rules, the runner and all merge actors.
    pub async fn start() -> Self {
        let mut s = Self::hub_only().await;
        let cancel = s.cancel.clone();
        let p = s.world.participant(names::FLOW).unwrap();
        let c = cancel.clone();
        s.actors
            .spawn(async move { ("flow", actors::flow(&p, Extent::Forever, &c).await) });
        let p = s.world.participant(names::RUNNER).unwrap();
        let c = cancel.clone();
        s.actors.spawn(async move {
            let dir = WorkDir::open(None).unwrap();
            let ended = actors::runner(&p, dir.path(), Extent::Forever, &c).await;
            ("runner", ended)
        });
        for realm in ["a", "b", "c", "d"] {
            let p = s.world.participant(&names::merge_actor(realm)).unwrap();
            let c = cancel.clone();
            s.actors
                .spawn(async move { ("merge", actors::merge(&p, Extent::Forever, &c).await) });
        }
        s
    }

    /// The honest scripted agents.
    pub fn honest(&self) -> HarnessSpec {
        let agents = self.world.world.agents();
        HarnessSpec::Command {
            default: None,
            by_role: BTreeMap::from([
                (TaskRole::Expand, program(&agents.expand)),
                (TaskRole::Adapt, program(&agents.adapt)),
                (TaskRole::Contract, program(&agents.contract)),
            ]),
        }
    }

    pub fn worker(&mut self, person: &str, harness: HarnessSpec, extent: Extent) {
        let p = self.world.participant(&names::agent(person)).unwrap();
        let c = self.cancel.clone();
        self.actors.spawn(async move {
            let dir = WorkDir::open(None).unwrap();
            let ended = actors::worker(&p, dir.path(), &harness, extent, &c).await;
            ("worker", ended)
        });
    }

    pub async fn propose(&self) {
        let alice = self.world.participant(&names::owner("alice")).unwrap();
        let proposal = Proposal::load(&self.world.proposal()).unwrap();
        proposal.submit(alice.space(), "dev").await.unwrap();
    }

    pub async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let found = scan_kind(self.observer.space(), &T::template(), 1_000).await;
        let found = found.unwrap();
        assert!(found.malformed.is_empty());
        found.items
    }

    /// Waits for a condition; fails after `limit`, or if an actor ends with an error.
    pub async fn until<F: Future<Output = bool>>(
        &mut self,
        what: &str,
        limit: Duration,
        mut done: impl FnMut() -> F,
    ) {
        let deadline = tokio::time::Instant::now() + limit;
        while !done().await {
            while let Some(ended) = self.actors.try_join_next() {
                let (name, ended) = ended.unwrap();
                let ended = ended.unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(ended, Ended::Stopped, "{name}");
            }
            assert!(tokio::time::Instant::now() < deadline, "waiting: {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn stop(mut self) {
        self.cancel.cancel();
        while let Some(ended) = self.actors.join_next().await {
            let (name, ended) = ended.unwrap();
            let ended = ended.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(ended, Ended::Stopped, "{name}");
        }
        self.server.take().unwrap().shutdown().await.unwrap();
    }
}
