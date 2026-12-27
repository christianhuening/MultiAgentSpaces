//! Work on tickets, with everybody but the flow rules played by hand.
#![allow(dead_code)]

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mas_core::*;
use mas_demo::names;
use mas_flow::{tickets, FlowConfig, JobStatus, Rules, Tick, TicketStatus};
use mas_kernel::Handle;
use mas_trust::{sign_statement, Digest, KeyPair, Phase, Policy as Accepted, RequireLine};
use mas_trust::{Revocation, Role, Statement, SubjectSelector, TaskRole, TestResult};
use mas_trust::{TrustPolicy as Trusted, TrustedKey};
use mas_vocab::kinds::*;
use mas_vocab::{out_kind, scan_kind, transition, CommitId, Kind, StepExt, Typed};
use mas_vocab::{BlobStore, DEFAULT_SPACE};
use serde_json::json;
use tokio::sync::Notify;

use crate::common::{commit, Setup, BRIDGE, NOW};

pub const TICKET: &str = "acme.shop.12";
const LEASE: Duration = Duration::from_secs(60);

/// How the rules are applied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// One copy, undisturbed.
    Alone,
    /// Before each step, another copy makes a pass, so every step rests on what has changed.
    Overtaken,
    /// Two copies at the same time.
    Two,
    /// Two of three steps end the pass: one before it is made, one after it. The third is all
    /// right.
    Crashing,
}

pub struct Desk {
    pub s: Setup,
    /// The ticket that is looked at.
    pub id: String,
    pub mode: Mode,
    pub config: FlowConfig,
    steps: AtomicUsize,
    commits: AtomicUsize,
    /// Whether a merge actor has got a new key.
    has_new_key: AtomicBool,
}

fn new_key() -> KeyPair {
    KeyPair::from_seed([77; 32])
}

/// A space with somebody in it who is faster, or whose connection breaks.
struct Disturbed<'a> {
    inner: Handle,
    rival: Option<Rules<Handle>>,
    crash: Option<&'a AtomicUsize>,
    /// After how many calls somebody else has a turn, how to tell them, and how they tell that
    /// they are done.
    pause: Option<Pause>,
}

struct Pause {
    after: AtomicUsize,
    here: Notify,
    done: Notify,
}

impl Disturbed<'_> {
    async fn called(&self) {
        let Some(pause) = &self.pause else { return };
        if pause.after.fetch_sub(1, SeqCst) == 0 {
            pause.here.notify_one();
            pause.done.notified().await;
        }
    }
}

#[async_trait]
impl Space for Disturbed<'_> {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.called().await;
        self.inner.out(tuple, opts).await
    }
    async fn rd(&self, t: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.called().await;
        self.inner.rd(t, timeout).await
    }
    async fn scan(&self, t: &Template, limit: usize) -> Result<Snapshot> {
        self.called().await;
        self.inner.scan(t, limit).await
    }
    async fn events(&self, t: &Template, r: u64, m: usize, d: Duration) -> Result<EventBatch> {
        self.called().await;
        self.inner.events(t, r, m, d).await
    }
    async fn claim(&self, t: &Template, ttl: Duration, d: Duration) -> Result<Option<Claimed>> {
        self.called().await;
        self.inner.claim(t, ttl, d).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.called().await;
        self.inner.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.called().await;
        self.inner.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.called().await;
        self.inner.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        self.called().await;
        if let Some(rival) = &self.rival {
            rival.tick().await.unwrap();
        }
        // Those that change nothing only ask for the time.
        let crash = self.crash.filter(|_| !step.ops.is_empty());
        let turn = crash.map_or(2, |n| n.fetch_add(1, SeqCst) % 3);
        if turn == 0 {
            return Err(SpaceError::unavailable("before the step"));
        }
        let done = self.inner.step(step, timeout).await?;
        match turn {
            1 => Err(SpaceError::unavailable("after the step")),
            _ => Ok(done),
        }
    }
}

/// What an agent hands in.
pub fn said(outcome: ReportOutcome, summary: &str) -> Report {
    Report {
        ticket: String::new(),
        job: String::new(),
        realm: String::new(),
        author: String::new(),
        role: TaskRole::Test,
        round: 0,
        task: String::new(),
        outcome,
        offers: false,
        summary: summary.into(),
        needs: vec![],
        found: vec![],
    }
}

pub fn done(summary: &str) -> Report {
    said(ReportOutcome::Done, summary)
}

/// Finished, with a patch.
pub fn patched(summary: &str) -> Report {
    Report {
        offers: true,
        ..done(summary)
    }
}

pub fn blocked(needs: &[&str], found: Vec<Found>) -> Report {
    Report {
        needs: needs.iter().map(|n| n.to_string()).collect(),
        found,
        ..said(ReportOutcome::Blocked, "Something is in the way.")
    }
}

/// Work that the ticket needs.
pub fn need(realm: &str, title: &str) -> Found {
    let found = json!({"title": title, "realm": realm, "needed": true,
                       "description": format!("All about {title}.")});
    serde_json::from_value(found).unwrap()
}

/// Work that it does not need.
pub fn extra(realm: &str, title: &str) -> Found {
    Found {
        needed: false,
        ..need(realm, title)
    }
}

pub fn ticket(id: &str, realm: &str, wants: Wants) -> Ticket {
    Ticket {
        ticket: id.into(),
        realm: realm.into(),
        state: TicketState::Open,
        wants,
        title: "Discounts".into(),
        body: "Customers get discounts.".into(),
        url: Some("https://github.com/acme/shop/issues/12".into()),
        shown: Some("acme/shop#12".into()),
        approved_by: Some("ann".into()),
        approval: Some("77".into()),
    }
}

/// The person who owns a realm of the demo.
pub fn owner_of(realm: &str) -> &'static str {
    match realm {
        "a" => "alice",
        "b" => "bob",
        "c" => "carol",
        _ => "dave",
    }
}

impl Desk {
    /// Realms `a` to `c` take tickets, and `d` does not.
    pub async fn new() -> Desk {
        Desk::with(Mode::Alone).await
    }

    pub async fn with(mode: Mode) -> Desk {
        let s = Setup::new().await;
        let desk = Desk {
            s,
            id: TICKET.into(),
            mode,
            config: Setup::config(),
            steps: AtomicUsize::new(0),
            commits: AtomicUsize::new(0x1000),
            has_new_key: AtomicBool::new(false),
        };
        for realm in ["a", "b", "c"] {
            desk.take_tickets(realm).await;
        }
        desk
    }

    /// The owner of a realm publishes a policy with lines for tickets.
    pub async fn take_tickets(&self, realm: &str) {
        self.publish(realm, 2, |_| {}).await;
    }

    /// The same as this version, but for `edit`.
    pub async fn publish(&self, realm: &str, version: u64, edit: impl FnOnce(&mut Accepted)) {
        let mut policy = self.s.world.realm(realm).unwrap().policy.clone();
        policy.version = version;
        let line = |phase, subject, expect, roles: &[TaskRole]| RequireLine {
            phase,
            oracle: vec![mas_trust::OracleClass::PreExisting],
            subject,
            fixture_old_path: None,
            expect,
            min_runs: 1,
            applies_to: Some(roles.to_vec()),
            kit: None,
        };
        let (base, candidate) = (SubjectSelector::Base, SubjectSelector::Candidate);
        let both = [TaskRole::Test, TaskRole::Code];
        policy.require.extend([
            line(Phase::Control, base, TestResult::Failed, &both),
            line(Phase::Green, candidate, TestResult::Passed, &both[1..]),
        ]);
        edit(&mut policy);
        let person = names::owner(owner_of(realm));
        let policy = Policy::sign(&policy, self.s.world.key(&person).unwrap()).unwrap();
        self.put(&person, &policy).await;
    }

    /// The key of a realm's merge actor turns out to be somebody else's, too. Nothing done with it
    /// counts any more, and there is a new one.
    pub async fn distrust_merge_actor(&self, realm: &str) {
        let name = names::merge_actor(realm);
        let old = self.s.world.key(&name).unwrap().public().key_id();
        self.has_new_key.store(true, SeqCst);
        let new = TrustedKey::new(new_key().public(), Role::MergeActor, &name, &[realm]);
        let edit = |t: &mut Trusted| {
            t.keys.push(new);
            t.revoked.push(Revocation {
                key_id: old,
                distrust_from_rev: 0,
            });
        };
        self.s.trust(names::ROOT, 2, edit).await;
    }

    pub async fn put<T: Kind>(&self, who: &str, item: &T) -> Typed<T> {
        let out = out_kind(&self.s.handle(who), DEFAULT_SPACE, item).await;
        let out = out.unwrap();
        assert!(out.created);
        out.tuple.try_into().unwrap()
    }

    /// A ticket comes in.
    pub async fn open(&self, realm: &str, wants: Wants) -> Typed<Ticket> {
        self.put(BRIDGE, &ticket(&self.id, realm, wants)).await
    }

    /// Applies the rules until there is nothing left to do.
    pub async fn settle(&self) -> Vec<Tick> {
        let mut ticks = Vec::new();
        for _ in 0..300 {
            let Some(mut tick) = self.pass().await else {
                continue;
            };
            if self.mode != Mode::Alone && tick.is_idle() {
                // Perhaps only because somebody else was faster.
                tick = self.rules_on(self.s.flow()).tick().await.unwrap();
            }
            assert_eq!(tick.failures, Vec::<String>::new());
            self.check().await;
            if tick.is_idle() {
                return ticks;
            }
            ticks.push(tick);
        }
        panic!("the rules never come to rest: {ticks:#?}");
    }

    /// One pass; `None` if it broke off.
    async fn pass(&self) -> Option<Tick> {
        let rules = || self.rules_on(self.s.flow());
        match self.mode {
            Mode::Alone => Some(rules().tick().await.unwrap()),
            Mode::Overtaken => {
                let space = Disturbed {
                    inner: self.s.flow(),
                    rival: Some(rules()),
                    crash: None,
                    pause: None,
                };
                Some(self.rules_on(space).tick().await.unwrap())
            }
            Mode::Two => {
                let (one, other) = (rules(), rules());
                let one = tokio::spawn(async move { one.tick().await.unwrap() });
                let other = tokio::spawn(async move { other.tick().await.unwrap() });
                let (one, other) = (one.await.unwrap(), other.await.unwrap());
                Some(if one.is_idle() { other } else { one })
            }
            Mode::Crashing => {
                let space = Disturbed {
                    inner: self.s.flow(),
                    rival: None,
                    crash: Some(&self.steps),
                    pause: None,
                };
                match self.rules_on(space).tick().await {
                    Ok(tick) => Some(tick),
                    Err(mas_vocab::VocabError::Space(SpaceError::Unavailable { .. })) => None,
                    Err(e) => panic!("{e}"),
                }
            }
        }
    }

    /// Makes a pass in the middle of which, after this many calls to the space, something else
    /// happens. If the pass is over by then, it happens afterwards, and the result is `false`.
    pub async fn during(&self, calls: usize, act: impl Future<Output = ()>) -> bool {
        let pause = Pause {
            after: calls.into(),
            here: Notify::new(),
            done: Notify::new(),
        };
        let space = Arc::new(Disturbed {
            inner: self.s.flow(),
            rival: None,
            crash: None,
            pause: Some(pause),
        });
        let rules = self.rules_on(space.clone());
        let pause = space.pause.as_ref().unwrap();
        let mut pass = Box::pin(rules.tick());
        let over = tokio::select! {
            biased;
            tick = &mut pass => Some(tick),
            () = pause.here.notified() => None,
        };
        act.await;
        let is_over = over.is_some();
        let tick = match over {
            Some(tick) => tick,
            None => {
                pause.done.notify_one();
                pass.await
            }
        };
        assert_eq!(tick.unwrap().failures, Vec::<String>::new());
        !is_over
    }

    /// One by another copy of the rules.
    pub async fn another_pass(&self) {
        self.rules_on(self.s.flow()).tick().await.unwrap();
    }

    pub fn rules_on<S: Space>(&self, space: S) -> Rules<S> {
        let blobs = self.s.world.blobs().clone();
        self.s
            .rules_on(space, self.config.clone())
            .with_blobs(blobs)
    }

    /// What holds after every step: one ticket per id, one job per number, and no job that two
    /// can work on.
    async fn check(&self) {
        let unique = |keys: Vec<String>| {
            let all: std::collections::BTreeSet<_> = keys.iter().collect();
            assert_eq!(all.len(), keys.len(), "{keys:?}");
        };
        let jobs = self.s.all::<Job>().await;
        unique(jobs.iter().map(|j| j.key()).collect());
        let mut tasks = self.s.all::<Task>().await;
        tasks.retain(|t| t.role.is_for_ticket());
        let of = |t: &Typed<Task>| format!("{}/{}", t.contract, t.target);
        unique(tasks.iter().map(of).collect());
    }

    /// Tasks for tickets that somebody works on or can take.
    pub async fn live_tasks(&self) -> Vec<Typed<Task>> {
        let mut tasks = self.s.all::<Task>().await;
        tasks.retain(|t| t.role.is_for_ticket() && t.contract == self.id);
        tasks
    }

    /// Their keys, without the ticket.
    pub async fn tasks(&self) -> Vec<String> {
        let tasks = self.live_tasks().await;
        let of = |t: &Typed<Task>| t.key().replace(&format!("/{}/", t.contract), "/");
        tasks.iter().map(of).collect()
    }

    /// The task for a job.
    pub async fn task(&self, job: &str) -> Typed<Task> {
        let mut tasks = self.live_tasks().await;
        tasks.retain(|t| t.target == job);
        assert_eq!(tasks.len(), 1, "tasks for job {job}: {tasks:#?}");
        tasks.remove(0)
    }

    /// A document in the brief of a job's task.
    pub async fn told(&self, job: &str, name: &str) -> String {
        let task = self.task(job).await;
        let mut docs = task.brief.context.iter();
        let doc = docs.find(|d| d.name == name);
        doc.unwrap_or_else(|| panic!("no {name:?} in {:#?}", task.brief))
            .content
            .clone()
    }

    pub async fn job(&self, number: &str) -> Typed<Job> {
        let mut jobs = self.s.all::<Job>().await;
        jobs.retain(|j| (&*j.ticket, &*j.job) == (&*self.id, number));
        assert_eq!(jobs.len(), 1);
        jobs.remove(0)
    }
    /// The states of all jobs, by their numbers.
    pub async fn states(&self) -> String {
        let mut jobs = self.s.all::<Job>().await;
        jobs.retain(|j| j.ticket == self.id);
        jobs.sort_by_key(|j| j.job.parse::<u32>().unwrap());
        let states: Vec<_> = jobs.iter().map(|j| j.state.to_string()).collect();
        states.join(" ")
    }
    pub async fn the_ticket(&self) -> Typed<Ticket> {
        let mut tickets = self.s.all::<Ticket>().await;
        tickets.retain(|t| t.ticket == self.id);
        assert_eq!(tickets.len(), 1);
        tickets.remove(0)
    }
    pub async fn status(&self) -> TicketStatus {
        let (space, verifier) = (self.s.flow(), self.s.world.verifier());
        let all = tickets(&space, verifier, DEFAULT_SPACE, Some(&self.id)).await;
        let mut all = all.unwrap().tickets;
        assert_eq!(all.len(), 1);
        all.remove(0)
    }
    pub async fn job_status(&self, job: &str) -> JobStatus {
        let mut jobs = self.status().await.jobs;
        jobs.retain(|j| j.job == job);
        jobs.remove(0)
    }

    pub async fn claim(&self, job: &str) -> (&'static str, Handle, Claimed) {
        let task = self.task(job).await;
        let person = owner_of(&task.realm);
        let agent = self.s.handle(&names::agent(person));
        let claimed = agent.claim(&task.this(), LEASE, NOW).await.unwrap();
        (person, agent, claimed.expect("somebody has the task"))
    }

    /// The owner's agent consumes the task of a job and hands in nothing.
    pub async fn waste(&self, job: &str) {
        let (_, agent, claimed) = self.claim(job).await;
        let step = Step::new().guard(claimed.consume());
        agent.step(&step, NOW).await.unwrap().unwrap();
    }

    /// Somebody's agent takes the task of a job and hands in this report, without a patch.
    pub async fn hand_in_by(&self, person: &str, job: &str, report: Report) {
        let task = self.task(job).await;
        let agent = self.s.handle(&names::agent(person));
        let claimed = agent.claim(&task.this(), LEASE, NOW).await.unwrap();
        let step = Step::new().guard(claimed.unwrap().consume());
        let report = Desk::on(&task, person, report);
        let step = step.out_kind(DEFAULT_SPACE, &report).unwrap();
        agent.step(&step, NOW).await.unwrap().unwrap();
    }

    /// The report as it belongs to a task.
    pub fn on(task: &Task, person: &str, report: Report) -> Report {
        Report {
            ticket: task.contract.clone(),
            job: task.target.clone(),
            realm: task.realm.clone(),
            author: person.into(),
            role: task.role,
            round: task.round,
            task: task.key(),
            ..report
        }
    }

    /// The owner's agent takes the task of a job and hands in its report, and the patch if it
    /// says that it offers one. Returns the id of that.
    pub async fn hand_in(&self, job: &str, report: Report) -> u64 {
        let (person, agent, claimed) = self.claim(job).await;
        let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
        let report = Desk::on(&task, person, report);
        let mut step = Step::new().guard(claimed.consume());
        step = step.out_kind(DEFAULT_SPACE, &report).unwrap();
        if report.offers {
            let diff = format!("+ {} of round {}", report.summary, report.round);
            let diff = self.s.world.blobs().put(diff.as_bytes()).await.unwrap();
            let patch = self.patch(person, &task, diff);
            step = step.out_kind(DEFAULT_SPACE, &patch).unwrap();
        }
        let commit = agent.step(&step, NOW).await.unwrap().unwrap();
        assert!(commit.outs.iter().all(|o| o.created));
        commit.outs.last().unwrap().tuple.id()
    }

    fn patch(&self, person: &str, task: &Task, diff: Digest) -> Patch {
        let patch = self.s.patch(person, task);
        let statement = Statement::new(mas_trust::Patch {
            realm: patch.realm.clone(),
            base: patch.base.to_string(),
            diff: diff.clone(),
            task: patch.task.clone(),
            author: person.into(),
        });
        let key = self.s.world.key(&names::agent(person)).unwrap();
        Patch {
            diff,
            envelope: sign_statement(&statement.unwrap(), key).unwrap(),
            ..patch
        }
    }

    /// The merge actor of its realm takes the patch for a job.
    async fn judge(&self, job: &str) -> (Handle, Typed<Patch>, Step) {
        let mut patches = self.s.all::<Patch>().await;
        patches.retain(|p| (&*p.contract, &*p.target) == (&*self.id, job));
        assert_eq!(patches.len(), 1, "patches for job {job}");
        let patch = patches.remove(0);
        let actor = self.s.handle(&names::merge_actor(&patch.realm));
        let claimed = actor.claim(&patch.this(), LEASE, NOW).await.unwrap();
        let step = Step::new().guard(claimed.unwrap().consume());
        (actor, patch, step)
    }

    fn next_commit(&self) -> CommitId {
        commit(self.commits.fetch_add(1, SeqCst) as u32)
    }

    /// The tests have failed as they should. Returns the commit that has them.
    pub async fn accept_tests(&self, job: &str) -> CommitId {
        let (actor, patch, step) = self.judge(job).await;
        assert_eq!(patch.role, TaskRole::Test);
        let tests = Tests {
            ticket: patch.contract.clone(),
            job: patch.target.clone(),
            realm: patch.realm.clone(),
            round: patch.round,
            base: patch.base.clone(),
            commit: self.next_commit(),
            diff: patch.diff.clone(),
            patch: patch.id(),
            author: patch.author.clone(),
            touched: vec!["tests/test_new.py".into()],
        };
        let step = step.out_kind(DEFAULT_SPACE, &tests).unwrap();
        actor.step(&step, NOW).await.unwrap().unwrap();
        tests.commit
    }

    /// The code is on the branch. Returns the commit.
    pub async fn merge(&self, job: &str) -> CommitId {
        let (actor, patch, step) = self.judge(job).await;
        assert_eq!(patch.role, TaskRole::Code);
        let (ticket, realm) = (&patch.contract, &patch.realm);
        let merged = self.next_commit();
        let record = self
            .s
            .record_of(ticket, realm, patch.role, job, merged.clone());
        let record = match self.has_new_key.load(SeqCst) {
            true => self.s.signed_by(&new_key(), record),
            false => record,
        };
        let step = step.out_kind(DEFAULT_SPACE, &record).unwrap();
        actor.step(&step, NOW).await.unwrap().unwrap();
        merged
    }

    /// The patch for a job is turned down, and the merge actor puts out this round next, if any.
    pub async fn turn_down(&self, job: &str, reason: &str, next: Option<u32>) {
        self.turn_down_saying(job, reason, next, "The detail.")
            .await;
    }

    pub async fn turn_down_saying(&self, job: &str, reason: &str, next: Option<u32>, why: &str) {
        let (actor, patch, step) = self.judge(job).await;
        let rejection = Rejection {
            realm: patch.realm.clone(),
            reason: reason.into(),
            patch: patch.id(),
            task: patch.task.clone(),
            detail: why.into(),
        };
        let mut step = step.out_kind(DEFAULT_SPACE, &rejection).unwrap();
        if let Some(round) = next {
            let former = self.last_task(&patch.task).await;
            let next = former.with_round(round);
            step = step.out_kind(DEFAULT_SPACE, &next).unwrap();
        }
        actor.step(&step, NOW).await.unwrap().unwrap();
    }

    /// The last task there was with this key.
    async fn last_task(&self, key: &str) -> Task {
        let mut all = self.history::<Task>().await;
        all.retain(|t| t.key() == key);
        all.pop().unwrap().item
    }

    /// Everything of a kind that was ever put out, in that order.
    pub async fn history<T: Kind>(&self) -> Vec<Typed<T>> {
        let events = self.s.flow();
        let template = T::template().into();
        let events = events.events(&template, 0, 100_000, NOW).await.unwrap();
        let outs = events.events.into_iter();
        let outs = outs.filter(|e| e.kind == EventKind::Out);
        outs.map(|e| e.tuple.try_into().unwrap()).collect()
    }

    /// Every attempt at the task of a job fails until the space gives it up.
    pub async fn wear_out(&self, job: &str, reason: &str) {
        let task = self.task(job).await;
        for _ in 0..task.envelope.max_attempts {
            let (_, agent, claimed) = self.claim(job).await;
            let failed = agent.fail(claimed.id(), claimed.fence, reason).await;
            failed.unwrap();
            self.s.clock.advance(Duration::from_secs(3600));
        }
        assert!(self.live_tasks().await.iter().all(|t| t.target != job));
    }

    pub async fn withdraw(&self) {
        let open = self.the_ticket().await;
        let withdrawn = open.with_state(TicketState::Withdrawn);
        let bridge = self.s.handle(BRIDGE);
        let done = transition(&bridge, &open, &withdrawn, NOW).await.unwrap();
        done.unwrap();
    }

    /// The open problems about tickets.
    pub async fn problems(&self) -> Vec<Typed<Problem>> {
        let open = Problem::template().state(IssueState::Open);
        let found = scan_kind(&self.s.flow(), &open, 100).await.unwrap();
        found.items
    }

    /// Closes a problem as the command line does.
    pub async fn close(&self, person: &str, problem: &Problem, note: Option<&str>) {
        let mut step = Step::new();
        for p in self.s.all::<Problem>().await {
            if p.key == problem.key {
                step = step.take(p.this());
            }
        }
        let note = note.map_or_else(String::new, |n| format!("\n\nClosed: {n}"));
        let closed = Problem {
            state: IssueState::Closed,
            text: format!("{}{note}", problem.text),
            ..problem.clone()
        };
        let step = step.out_kind(DEFAULT_SPACE, &closed).unwrap();
        let owner = self.s.owner(person);
        owner.step(&step, NOW).await.unwrap().unwrap();
    }

    /// Brings a job from its first task to its merge.
    pub async fn finish(&self, job: &str) -> CommitId {
        self.hand_in(job, patched("Tests.")).await;
        self.accept_tests(job).await;
        self.settle().await;
        self.hand_in(job, patched("Code.")).await;
        let merged = self.merge(job).await;
        self.settle().await;
        merged
    }
}
