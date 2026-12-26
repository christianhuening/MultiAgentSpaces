//! A seeded world on a kernel with virtual time, and the other roles played by hand.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use mas_core::{Claimed, OutOpts, OutResult, Principal, Space, Step};
use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld, CONTRACT};
use mas_flow::{FlowConfig, Rules, Tick};
use mas_kernel::{Handle, Kernel, Location, ManualClock};
use mas_trust::{
    sign_statement, Audience, Digest, KeyPair, Statement, TaskRole, TrustPolicy as Trusted,
};
use mas_vocab::kinds::*;
use mas_vocab::{
    out_kind, roles, scan_kind, task_key, transition, CommitId, Kind, StepExt, Typed,
    DEFAULT_SPACE, FIRST_ROUND,
};
use tempfile::TempDir;

pub const NOW: Duration = Duration::ZERO;
pub const STALL: Duration = Duration::from_secs(600);
/// Principal that tickets come from.
pub const BRIDGE: &str = "bridge";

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
        let mut config = world.kernel_config();
        assert!(!config.open_mode);
        if config.principals.iter().all(|p| p.name != BRIDGE) {
            let bridge = Principal::new(BRIDGE, roles::BRIDGE);
            config.principals.push(bridge);
        }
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
        self.rules_on(self.flow(), Self::config())
    }
    pub fn rules_on<S: Space>(&self, space: S, config: FlowConfig) -> Rules<S> {
        Rules::new(space, self.world.verifier().clone(), config)
    }
    pub async fn tick(&self) -> Tick {
        let tick = self.rules().tick().await.unwrap();
        assert_eq!(tick.failures, Vec::<String>::new());
        tick
    }

    pub async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let found = scan_kind(&self.flow(), &T::template(), usize::MAX)
            .await
            .unwrap();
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
        self.record_of(CONTRACT, realm, role, target, candidate)
    }
    pub fn record_of(
        &self,
        contract: &str,
        realm: &str,
        role: TaskRole,
        target: &str,
        candidate: CommitId,
    ) -> MergeRecord {
        let base = self.world.realm(realm).unwrap().head.clone();
        let record = MergeRecord {
            realm: realm.into(),
            contract: contract.into(),
            target: target.into(),
            base,
            candidate,
            role,
            // Of the right type, for the moment.
            envelope: self.world.trust_policy().envelope.clone(),
            patch: 1,
            task: task_key(realm, role, contract, target, FIRST_ROUND),
        };
        let actor = names::merge_actor(realm);
        self.signed_by(self.world.key(&actor).unwrap(), record)
    }
    /// The record with a statement that says what its fields say, signed with this key.
    pub fn signed_by(&self, key: &KeyPair, record: MergeRecord) -> MergeRecord {
        Self::signed_for(self.world.space_id(), key, record)
    }
    /// The same record as it would be signed in the space `space_id`.
    pub fn signed_for(space_id: &str, key: &KeyPair, record: MergeRecord) -> MergeRecord {
        let statement = Statement::new(mas_trust::MergeRecord {
            audience: Audience::new(space_id),
            realm: record.realm.clone(),
            base: record.base.to_string(),
            candidate: record.candidate.to_string(),
            observed_ref: "refs/heads/main".into(),
            role: record.role,
            lineage: mas_trust::Lineage {
                contract: record.contract.clone(),
                target: record.target.clone(),
            },
        });
        MergeRecord {
            envelope: sign_statement(&statement.unwrap(), key).unwrap(),
            ..record
        }
    }
    /// The record of a merge. The task for it has been worked off, if there is one that nobody
    /// holds.
    pub async fn merge(&self, realm: &str, role: TaskRole, target: &str, candidate: CommitId) {
        let task = Task::template().realm(realm).role(role).target(target);
        let done = Step::new().take(task.into());
        self.flow().step(&done, NOW).await.unwrap();
        let actor = names::merge_actor(realm);
        let record = self.merge_record(realm, role, target, candidate);
        self.announce(&record).await;
        let out = out_kind(&self.handle(&actor), DEFAULT_SPACE, &record).await;
        assert!(out.unwrap().created);
    }
    /// The merge intent that precedes a record. It stays when the merge is recorded.
    pub async fn announce(&self, record: &MergeRecord) {
        let intent = MergeIntent {
            realm: record.realm.clone(),
            contract: record.contract.clone(),
            target: record.target.clone(),
            base: record.base.clone(),
            candidate: record.candidate.clone(),
            role: record.role,
            patch: record.patch,
            task: record.task.clone(),
        };
        let actor = self.handle(&names::merge_actor(&record.realm));
        let tuple = intent.to_tuple(DEFAULT_SPACE).unwrap();
        actor.out(tuple, OutOpts::new()).await.unwrap();
    }
    /// The merge actor does not find in the branch what it had announced.
    pub async fn withdraw_intent(&self, realm: &str, role: TaskRole) {
        let intent = MergeIntent::template().realm(realm).role(role);
        let step = Step::new().take(intent.into());
        let actor = self.handle(&names::merge_actor(realm));
        actor.step(&step, NOW).await.unwrap().unwrap();
    }
    /// Outs a record as the merge actor of `realm`, whatever it says, and returns its id.
    pub async fn plant(&self, realm: &str, record: &MergeRecord) -> u64 {
        let actor = self.handle(&names::merge_actor(realm));
        let tuple = record.to_tuple(DEFAULT_SPACE).unwrap();
        let out = actor.out(tuple, OutOpts::new()).await.unwrap();
        assert!(out.created);
        out.tuple.id()
    }
    /// Publishes a trust policy that says what the first one does, but for `edit`.
    pub async fn trust(&self, signer: &str, version: u64, edit: impl FnOnce(&mut Trusted)) {
        let mut trust = self.world.verifier().trust_policy().clone();
        trust.version = version;
        edit(&mut trust);
        let statement = Statement::new(trust).unwrap();
        let envelope = sign_statement(&statement, self.world.key(signer).unwrap()).unwrap();
        let policy = TrustPolicy { version, envelope };
        let admin = self.handle(names::ADMIN);
        let tuple = policy.to_tuple(DEFAULT_SPACE).unwrap();
        admin.out(tuple, OutOpts::new()).await.unwrap();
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
    /// Claims the task and consumes it by offering a patch. Returns the patch's id.
    pub async fn work_off(&self, person: &str, realm: &str, role: TaskRole) -> u64 {
        let (agent, claimed) = self.claim(person, realm, role).await;
        let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
        let patch = self.patch(person, &task);
        let step = Step::new().guard(claimed.consume());
        let step = step.out_kind(DEFAULT_SPACE, &patch).unwrap();
        let commit = agent.step(&step, NOW).await.unwrap().unwrap();
        commit.outs[0].tuple.id()
    }
    /// Claims the task and consumes it without a result.
    pub async fn waste(&self, person: &str, realm: &str, role: TaskRole) {
        let (agent, claimed) = self.claim(person, realm, role).await;
        let step = Step::new().guard(claimed.consume());
        agent.step(&step, NOW).await.unwrap().unwrap();
    }
    /// A signed patch for the task, with a diff nobody can read.
    pub fn patch(&self, person: &str, task: &Task) -> Patch {
        let diff = Digest::of_bytes(format!("{} by {person}", task.key()));
        let base = self.world.realm(&task.realm).unwrap().head.clone();
        let statement = Statement::new(mas_trust::Patch {
            realm: task.realm.clone(),
            base: base.to_string(),
            diff: diff.clone(),
            task: task.key(),
            author: person.into(),
        });
        let key = self.world.key(&names::agent(person)).unwrap();
        Patch {
            realm: task.realm.clone(),
            contract: task.contract.clone(),
            target: task.target.clone(),
            author: person.into(),
            role: task.role,
            round: task.round,
            base,
            diff,
            task: task.key(),
            envelope: sign_statement(&statement.unwrap(), key).unwrap(),
            summary: String::new(),
            touched: Vec::new(),
        }
    }
    /// Lets the leases of the realm's merge actor on a patch run out until it is given up.
    pub async fn wear_out_patch(&self, realm: &str) {
        let actor = self.handle(&names::merge_actor(realm));
        let patches = Patch::template().realm(realm);
        let ttl = Duration::from_secs(60);
        while actor.rd(&patches, NOW).await.unwrap().is_some() {
            actor.claim(&patches, ttl, NOW).await.unwrap();
            self.clock.advance(ttl);
        }
    }
    /// Says as the merge actor of `by` that this patch for the realm is turned down.
    pub async fn turn_down(&self, by: &str, realm: &str, patch: u64) {
        let rejection = Rejection {
            realm: realm.into(),
            reason: "given-up".into(),
            patch,
            task: mas_vocab::NONE.into(),
            detail: String::new(),
        };
        let actor = self.handle(&names::merge_actor(by));
        let tuple = rejection.to_tuple(DEFAULT_SPACE).unwrap();
        actor.out(tuple, OutOpts::new()).await.unwrap();
    }
    /// Consumes the only patch for the realm as its merge actor would, or as that of `by`.
    pub async fn consume_patch(&self, by: &str, realm: &str) {
        let actor = self.handle(&names::merge_actor(by));
        let ttl = Duration::from_secs(60);
        let patches = Patch::template().realm(realm);
        let claimed = actor.claim(&patches, ttl, NOW).await.unwrap().unwrap();
        let step = Step::new().guard(claimed.consume());
        actor.step(&step, NOW).await.unwrap().unwrap();
    }

    /// Alice declares that her realm provides the contract too.
    pub async fn provide(&self, contract: &str) {
        let mut all = self.all::<Realm>().await;
        all.retain(|r| r.realm == "a");
        let mut realm = all[0].item.clone();
        if !realm.provides.iter().any(|c| c == contract) {
            realm.provides.push(contract.into());
            let alice = self.owner("alice");
            transition(&alice, &all[0], &realm, NOW)
                .await
                .unwrap()
                .unwrap();
        }
    }

    /// Alice proposes another version on top of `from`.
    pub async fn propose(&self, contract: &str, from: Option<&str>, to: &str, change: Change) {
        self.provide(contract).await;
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
