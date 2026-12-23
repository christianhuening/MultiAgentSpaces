//! A seeded world on a kernel with virtual time, and the other roles played by hand.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use mas_core::{Claimed, OutResult, Space, Step};
use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld, CONTRACT};
use mas_flow::{FlowConfig, Rules, Tick};
use mas_kernel::{Handle, Kernel, Location, ManualClock};
use mas_trust::{sign_statement, Statement, TaskRole};
use mas_vocab::kinds::*;
use mas_vocab::{
    out_kind, scan_kind, task_key, transition, CommitId, Kind, StepExt, Typed, DEFAULT_SPACE,
};
use tempfile::TempDir;

pub const NOW: Duration = Duration::ZERO;
pub const STALL: Duration = Duration::from_secs(600);

pub struct Setup {
    pub dir: TempDir,
    pub world: DemoWorld,
    pub kernel: Kernel,
    pub clock: Arc<ManualClock>,
}

/// A commit id that is different for every `n`.
pub fn commit(n: u32) -> CommitId {
    CommitId::new(format!("{n:040x}")).unwrap()
}

impl Setup {
    pub async fn without(consumers: &[&str]) -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let options = DemoOptions {
            omit_dependencies: consumers.iter().map(|c| c.to_string()).collect(),
            ..DemoOptions::default()
        };
        let world = DemoWorld::create(&repo_fixtures_dir(), dir.path(), options)
            .await
            .unwrap();
        let config = world.kernel_config();
        assert!(!config.open_mode);
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let kernel = Kernel::open_with_clock(&Location::Memory, config, clock.clone()).unwrap();
        world.seed(|p| kernel.handle(p)).await.unwrap();
        let s = Setup {
            dir,
            world,
            kernel,
            clock,
        };
        s.world
            .propose_change(&s.owner("alice"))
            .await
            .unwrap()
            .unwrap();
        s
    }

    pub async fn new() -> Setup {
        Setup::without(&[]).await
    }

    /// Up to the first pass after the expand patch has merged.
    pub async fn fanned_out() -> Setup {
        let s = Setup::new().await;
        s.expand().await;
        assert_eq!(s.tick().await.fanned_out.len(), 3);
        s
    }

    pub fn handle(&self, name: &str) -> Handle {
        self.kernel.handle(name).unwrap()
    }
    pub fn owner(&self, person: &str) -> Handle {
        self.handle(&names::owner(person))
    }
    pub fn flow(&self) -> Handle {
        self.handle(names::FLOW)
    }
    pub fn config() -> FlowConfig {
        FlowConfig {
            stall_after: STALL,
            ..FlowConfig::default()
        }
    }
    pub fn rules(&self) -> Rules<Handle> {
        Rules::new(self.flow(), Self::config())
    }
    pub async fn tick(&self) -> Tick {
        let tick = self.rules().tick().await.unwrap();
        assert_eq!(tick.failures, Vec::<String>::new());
        tick
    }

    pub async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let found = scan_kind(&self.flow(), &T::template(), 100).await.unwrap();
        assert!(found.malformed.is_empty());
        found.items
    }
    pub async fn tasks(&self, role: TaskRole) -> Vec<Typed<Task>> {
        let mut tasks = self.all::<Task>().await;
        tasks.retain(|t| t.role == role);
        tasks
    }
    pub async fn obligation(&self, realm: &str) -> Typed<Obligation> {
        let mut all = self.all::<Obligation>().await;
        all.retain(|o| o.realm == realm);
        assert_eq!(all.len(), 1);
        all.remove(0)
    }

    pub fn merge_record(
        &self,
        realm: &str,
        role: TaskRole,
        target: &str,
        candidate: CommitId,
    ) -> MergeRecord {
        let actor = names::merge_actor(realm);
        let base = self.world.realm(realm).unwrap().head.clone();
        let statement = Statement::new(mas_trust::MergeRecord {
            realm: realm.into(),
            base: base.to_string(),
            candidate: candidate.to_string(),
            observed_ref: "refs/heads/main".into(),
        });
        MergeRecord {
            realm: realm.into(),
            contract: CONTRACT.into(),
            target: target.into(),
            base,
            candidate,
            role,
            envelope: sign_statement(&statement.unwrap(), self.world.key(&actor).unwrap()).unwrap(),
            patch: 1,
            task: task_key(realm, role, CONTRACT, target, 0),
        }
    }
    pub async fn merge(&self, realm: &str, role: TaskRole, target: &str, candidate: CommitId) {
        let actor = names::merge_actor(realm);
        let record = self.merge_record(realm, role, target, candidate);
        let out = out_kind(&self.handle(&actor), DEFAULT_SPACE, &record).await;
        assert!(out.unwrap().created);
    }
    pub async fn expand(&self) {
        let d1 = self.world.d1();
        self.merge("a", TaskRole::Expand, d1, commit(0xa)).await;
    }

    /// The merge actor's transition.
    pub async fn set(&self, realm: &str, state: ObligationState) {
        let old = self.obligation(realm).await;
        let actor = self.handle(&names::merge_actor(realm));
        transition(&actor, &old, &old.with_state(state), NOW)
            .await
            .unwrap()
            .unwrap();
    }
    pub async fn prove(&self, realm: &str, candidate: CommitId) {
        let target = self.obligation(realm).await.target.clone();
        self.merge(realm, TaskRole::Adapt, &target, candidate).await;
        self.set(realm, ObligationState::Proven).await;
    }
    pub async fn prove_all(&self) {
        for (n, realm) in ["b", "c", "d"].into_iter().enumerate() {
            self.prove(realm, commit(0xb0 + n as u32)).await;
        }
    }

    pub async fn depend(&self, person: &str, realm: &str) -> OutResult {
        let dependency = Dependency {
            realm: realm.into(),
            contract: CONTRACT.into(),
        };
        out_kind(&self.owner(person), DEFAULT_SPACE, &dependency)
            .await
            .unwrap()
    }

    pub async fn claim(&self, person: &str, realm: &str, role: TaskRole) -> (Handle, Claimed) {
        let agent = self.handle(&names::agent(person));
        let template = Task::template().realm(realm).role(role);
        let ttl = Duration::from_secs(60);
        let claimed = agent.claim(&template, ttl, NOW).await.unwrap().unwrap();
        (agent, claimed)
    }
    /// Claims the task and consumes it, as if a patch had been offered.
    pub async fn work_off(&self, person: &str, realm: &str, role: TaskRole) {
        let (agent, claimed) = self.claim(person, realm, role).await;
        let step = Step::new().guard(claimed.consume());
        agent.step(&step, NOW).await.unwrap().unwrap();
    }

    /// Alice proposes another version on top of `from`.
    pub async fn propose(&self, contract: &str, from: Option<&str>, to: &str, change: Change) {
        let mut step = Step::new();
        if let Some(from) = from {
            step = step.take(Lineage::template().contract(contract).head(from).into());
        }
        let lineage = Lineage {
            contract: contract.into(),
            head: to.into(),
        };
        let step = step.out_kind(DEFAULT_SPACE, &lineage).unwrap();
        let step = step.out_kind(DEFAULT_SPACE, &change).unwrap();
        let alice = self.owner("alice");
        alice.step(&step, NOW).await.unwrap().unwrap();
    }
}
