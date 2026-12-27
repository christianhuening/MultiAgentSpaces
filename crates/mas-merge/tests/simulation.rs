//! Work on two tickets by the real flow rules and merge actors on a real space with real
//! repositories, while everybody else does what the dice say: agents report all kinds of things or
//! vanish, processes crash, branches move, get tests that fail and are mended, the runner is away for
//! a while, tickets are withdrawn and keys revoked. Then all do their best, and the tickets have to
//! come to an end.
//!
//! The same seed leads to the same run. For others:
//! `MAS_SEEDS=100..200 cargo test -p mas-merge --test simulation`, and `MAS_STEPS` says how many
//! things happen in each before all do their best.

mod common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use mas_core::{
    Claimed, EventBatch, Lease, OutOpts, OutResult, Snapshot, Space, SpaceError, Step, Stored,
    Template, Timestamp, Tuple,
};
use mas_demo::names;
use mas_flow::{FlowConfig, Rules};
use mas_kernel::{Handle, ManualClock};
use mas_merge::{Checkpoint, MergeConfig, MergeError};
use mas_trust::{sign_statement, KeyPair, Phase, Policy, RequireLine, Revocation, Role};
use mas_trust::{Statement, TaskRole, TestResult, TrustedKey};
use mas_vocab::kinds::{
    Found, IssueState, Job, JobState, MergeIntent, Patch, Problem, Realm, Report, ReportOutcome,
    Task, Tests, Ticket, TicketState, VerifyRequest, Wants,
};
use mas_vocab::{
    is_passing, out_kind, task_counts, tests_in_force, ticket_in_force, transition, BlobStore, Git,
    GitError, Kind, StepExt, Typed, DEFAULT_SPACE as DEV, TESTS_FAIL_WITHOUT_PATCH,
};
use tokio_util::sync::CancellationToken;

/// By the bridge, and by the owner whose key is stolen.
const TICKETS: [&str; 2] = ["acme.shop.12", "own-1"];
/// Those that take tickets, with their owners.
const REALMS: [(&str, &str); 3] = [("a", "alice"), ("b", "bob"), ("c", "carol")];
const LEASE: Duration = Duration::from_secs(5);
/// In how many rounds at most the tickets are over once everybody does their best.
const ROUNDS: usize = 60;
/// How many rounds of these a test still fails on a branch.
const FLAWED_FOR: usize = 4;
/// Tests in a branch: one that passes, one that does not, and the new one for a job.
const OLD: &str = "test_old.T.test";
const FLAWED: &str = "test_old.T.flawed";
const NEW: &str = "test_new.T.test";

/// Numbers that look random and are the same for the same seed (splitmix64).
#[derive(Clone)]
struct Dice(Arc<Mutex<u64>>);

impl Dice {
    fn below(&self, n: usize) -> usize {
        let mut state = self.0.lock().unwrap();
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    /// True in so many of a hundred cases.
    fn chance(&self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn one_of<'a, T>(&self, all: &'a [T]) -> &'a T {
        &all[self.below(all.len())]
    }
}

/// A space whose connection breaks before or after one of the steps.
struct Breaking {
    inner: Handle,
    /// How many are made before that.
    left: AtomicUsize,
    after: bool,
}

type Result<T> = std::result::Result<T, SpaceError>;

#[async_trait]
impl Space for Breaking {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.inner.out(tuple, opts).await
    }
    async fn rd(&self, t: &Template, wait: Duration) -> Result<Option<Stored>> {
        self.inner.rd(t, wait).await
    }
    async fn scan(&self, t: &Template, limit: usize) -> Result<Snapshot> {
        self.inner.scan(t, limit).await
    }
    async fn events(&self, t: &Template, r: u64, m: usize, d: Duration) -> Result<EventBatch> {
        self.inner.events(t, r, m, d).await
    }
    async fn claim(&self, t: &Template, ttl: Duration, d: Duration) -> Result<Option<Claimed>> {
        self.inner.claim(t, ttl, d).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.inner.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, wait: Duration) -> Result<Option<mas_core::Commit>> {
        let breaks = self.left.fetch_sub(1, SeqCst) == 0;
        if breaks && !self.after {
            return Err(SpaceError::unavailable("before the step"));
        }
        let done = self.inner.step(step, wait).await?;
        match breaks {
            true => Err(SpaceError::unavailable("after the step")),
            false => Ok(done),
        }
    }
}

struct Sim {
    b: Bench,
    clock: Arc<ManualClock>,
    dice: Dice,
    /// Whether everybody does their best.
    good: Arc<AtomicBool>,
    /// The realms with a test in the branch that fails.
    flawed: Arc<Mutex<BTreeSet<String>>>,
    /// `None` while it is away.
    runner: Mutex<Option<Runner>>,
    /// The present keys of the merge actors that have got another one.
    keys: Mutex<Vec<(String, KeyPair)>>,
    files: AtomicUsize,
    /// What has happened, which is printed if something is wrong.
    story: Mutex<Vec<String>>,
    seed: u64,
}

impl Drop for Sim {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let story = self.story.lock().unwrap_or_else(|e| e.into_inner());
            eprintln!("seed {}:\n{}", self.seed, story.join("\n"));
        }
    }
}

/// The lines that `mas init` writes for tickets.
fn with_tickets(policy: &mut Policy) {
    let lines: Vec<RequireLine> = serde_json::from_str(
        r#"[
        {"phase": "control", "oracle": ["pre-existing"], "subject": "base", "expect": "FAILED",
         "applies_to": ["test", "code"]},
        {"phase": "green", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "min_runs": 2, "applies_to": ["code"]},
        {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "applies_to": ["code"]}]"#,
    )
    .unwrap();
    policy.require.extend(lines);
}

fn owner_of(realm: &str) -> &'static str {
    let all = REALMS.iter().find(|(r, _)| *r == realm);
    all.map_or("dave", |(_, owner)| owner)
}

impl Sim {
    async fn new(seed: u64) -> Self {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        let b = Bench::bare(clock.clone()).await;
        let dice = Dice(Arc::new(Mutex::new(seed)));
        for (realm, _) in REALMS {
            b.repolicy(realm, with_tickets).await;
        }
        for (id, by) in [
            (TICKETS[0], names::FLOW.to_owned()),
            (TICKETS[1], names::owner("bob")),
        ] {
            let ticket = Ticket {
                ticket: id.into(),
                realm: "b".into(),
                state: TicketState::Open,
                wants: *dice.one_of(&[Wants::Code, Wants::Code, Wants::Answer]),
                title: "Discounts".into(),
                body: "There should be some.".into(),
                url: None,
                shown: None,
                approved_by: None,
                approval: None,
            };
            out_kind(&b.handle(&by), DEV, &ticket).await.unwrap();
        }
        Sim {
            b,
            clock,
            dice,
            good: Arc::default(),
            flawed: Arc::default(),
            runner: Mutex::default(),
            keys: Mutex::default(),
            files: AtomicUsize::new(0),
            story: Mutex::default(),
            seed,
        }
    }

    fn tell(&self, what: impl Into<String>) {
        self.story.lock().unwrap().push(what.into());
    }

    fn is_good(&self) -> bool {
        self.good.load(SeqCst)
    }

    fn rules<S: Space>(&self, space: S) -> Rules<S> {
        let config = FlowConfig {
            max_jobs: 5,
            max_depth: 2,
            max_follow_ups: 3,
            ..FlowConfig::default()
        };
        let blobs = self.b.world.blobs().clone();
        Rules::new(space, self.b.world.verifier().clone(), config).with_blobs(blobs)
    }

    /// Passes of the flow rules until nothing is left to do.
    async fn settle(&self) {
        let rules = self.rules(self.b.handle(names::FLOW));
        for _ in 0..50 {
            let tick = rules.tick().await.unwrap();
            assert_eq!(tick.failures, [] as [String; 0]);
            if tick.is_idle() {
                return;
            }
            self.tell(format!("flow: {tick}"));
        }
        panic!("the flow rules find no end");
    }

    async fn crashing_flow(&self) {
        let space = Breaking {
            inner: self.b.handle(names::FLOW),
            left: AtomicUsize::new(self.dice.below(3)),
            after: self.dice.chance(50),
        };
        let done = self.rules(space).tick().await;
        let done = done.map_or_else(|e| e.to_string(), |tick| tick.to_string());
        self.tell(format!("flow, crashing: {done}"));
    }

    /// The merge actor of a realm starts, repairs what it finds and takes a patch.
    async fn merge(&self, realm: &str) {
        let mut config = MergeConfig {
            lease: LEASE,
            ..self.b.config(realm)
        };
        let is_tested = self.runner.lock().unwrap().is_some();
        if !is_tested {
            config.evidence_timeout = Duration::from_millis(20);
        }
        let name = names::merge_actor(realm);
        let key = {
            let keys = self.keys.lock().unwrap();
            let own = keys.iter().rev().find(|(of, _)| *of == name);
            own.map_or_else(|| self.b.world.key(&name).unwrap().clone(), |k| k.1.clone())
        };
        let mut actor = self.b.actor_with_key(config, key);
        if !self.is_good() && self.dice.chance(40) {
            let at = [
                Checkpoint::Published,
                Checkpoint::Requested,
                Checkpoint::Decided,
                Checkpoint::Pushed,
            ];
            actor = crash_at(actor, *self.dice.one_of(&at));
        }
        let cancel = CancellationToken::new();
        // It takes some time to be sure that nobody tests anything.
        for n in 0..if is_tested { 2 } else { 4 } {
            let done = match n {
                0 => actor.reconcile(&cancel).await,
                _ => actor.process_one(NOW, &cancel).await.map(Vec::from_iter),
            };
            match done {
                Ok(reports) => {
                    for report in reports {
                        self.tell(format!("merge actor of {realm}: {:?}", report.outcome));
                    }
                }
                Err(MergeError::Stopped(at)) => {
                    return self.tell(format!("merge actor of {realm} crashes at {at:?}"));
                }
                // As long as nobody declares the realm.
                Err(MergeError::NotReady(why)) => {
                    self.tell(format!("merge actor of {realm}: {why}"))
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// The agent of a realm's owner takes a task, if there is one.
    async fn work(&self, realm: &str) {
        let person = owner_of(realm);
        let agent = self.b.handle(&names::agent(person));
        let any = Task::template().realm(realm);
        let Some(claimed) = agent.claim(&any, LEASE, NOW).await.unwrap() else {
            return;
        };
        let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
        let is_good = self.is_good();
        if !is_good && self.dice.chance(5) {
            return self.tell(format!("{person} takes {} and vanishes", task.key()));
        }
        if !is_good && self.dice.chance(5) {
            let id = claimed.id();
            agent.fail(id, claimed.fence, "refused: no").await.unwrap();
            return self.tell(format!("{person} fails with {}", task.key()));
        }
        let mut report = Report {
            ticket: task.contract.clone(),
            job: task.target.clone(),
            realm: realm.into(),
            author: person.into(),
            role: task.role,
            round: task.round,
            task: task.key(),
            outcome: ReportOutcome::Done,
            offers: false,
            summary: "It is so.".into(),
            needs: Vec::new(),
            found: Vec::new(),
        };
        // Even good ones find at times that nothing is left to do.
        let does_it = self.dice.chance(if is_good { 85 } else { 55 });
        let mut patch = None;
        if does_it && task.role != TaskRole::Answer {
            match self.write(person, &task).await {
                Ok(written) => patch = Some(written),
                Err(why) => {
                    report.outcome = ReportOutcome::TestsDoNotApply;
                    report.summary = why;
                }
            }
        } else if !does_it && !is_good {
            report.outcome = match self.dice.below(4) {
                0 | 1 => ReportOutcome::Done,
                2 if task.role == TaskRole::Code => ReportOutcome::TestsWrong,
                _ => ReportOutcome::Blocked,
            };
            report.needs = (0..self.dice.below(2))
                .map(|_| (self.dice.below(5) + 1).to_string())
                .collect();
        }
        if !is_good {
            report.found = (0..self.dice.below(3)).map(|_| self.found()).collect();
        }
        report.offers = patch.is_some();
        let mut step = Step::new().guard(claimed.consume());
        if let Some(patch) = &patch {
            step = step.out_kind(DEV, patch).unwrap();
        }
        let step = step.out_kind(DEV, &report).unwrap();
        agent.step(&step, NOW).await.unwrap().unwrap();
        self.tell(format!(
            "{person} answers {} with {}, a patch: {}, needs {:?}, found {:?}",
            task.key(),
            report.outcome,
            report.offers,
            report.needs,
            report.found
        ));
    }

    fn found(&self) -> Found {
        Found {
            title: (*self.dice.one_of(&["Field", "Price", "Trap"])).into(),
            description: String::new(),
            realm: Some((*self.dice.one_of(&["a", "b", "c", "c", "nowhere"])).into()),
            wants: *self.dice.one_of(&[Wants::Code, Wants::Code, Wants::Answer]),
            needed: self.dice.chance(60),
        }
    }

    /// What a good agent offers. The error is why its worker did not let it begin.
    async fn write(&self, person: &str, task: &Task) -> std::result::Result<Patch, String> {
        let number = self.files.fetch_add(1, SeqCst);
        let path = match task.role {
            TaskRole::Test => format!("tests/test_{number}.py"),
            _ => format!("src_{number}.py"),
        };
        let git = Git::new();
        let head = self.b.head(&task.realm).await;
        let url = &self.b.world.realm(&task.realm).unwrap().tuple.repo_url;
        let dir = tempfile::tempdir_in(self.b.dir.path()).unwrap();
        let ws = dir.path().join("ws");
        let base = match task
            .base_hint
            .as_ref()
            .filter(|_| task.role == TaskRole::Code)
        {
            None => git.clone_at(url, &head, &ws).await.map(|()| head),
            Some(tests) => git.clone_on(url, tests, &head, &ws).await,
        };
        let base = match base {
            Err(e @ GitError::DoesNotApply(_)) => return Err(e.to_string()),
            base => base.unwrap(),
        };
        if task.role == TaskRole::Code {
            self.has_what_it_waited_for(task, &ws);
        }
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::write(ws.join(path), task.key()).unwrap();
        let diff = git.diff_workspace(&ws, &base).await.unwrap();
        let digest = self.b.world.blobs().put(&diff.diff).await.unwrap();
        let statement = mas_trust::Patch {
            realm: task.realm.clone(),
            base: base.to_string(),
            diff: digest.clone(),
            task: task.key(),
            author: person.into(),
        };
        let key = self.b.world.key(&names::agent(person)).unwrap();
        let envelope = sign_statement(&Statement::new(statement).unwrap(), key).unwrap();
        Ok(Patch {
            realm: task.realm.clone(),
            contract: task.contract.clone(),
            target: task.target.clone(),
            author: person.into(),
            role: task.role,
            round: task.round,
            base,
            diff: digest,
            task: task.key(),
            envelope,
            summary: String::new(),
            touched: diff.touched,
        })
    }

    /// Whoever writes code sees everything that was merged in its repository.
    fn has_what_it_waited_for(&self, task: &Task, ws: &std::path::Path) {
        let there = |dir: &str| -> BTreeSet<_> {
            let files = std::fs::read_dir(ws.join(dir)).unwrap();
            let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
            names.filter(|n| n.contains("_")).collect()
        };
        let merged = self
            .b
            .git(&task.realm, &["ls-tree", "--name-only", "main", "."]);
        let missing: Vec<_> = merged
            .lines()
            .filter(|n| n.starts_with("src_") && !there(".").contains(*n))
            .collect();
        assert!(missing.is_empty(), "{} lacks {missing:?}", task.key());
    }

    /// Somebody moves a branch, perhaps so that the tests for a job have no place on it any more.
    async fn push(&self, realm: &str) {
        let mut tests = self.b.all::<Tests>().await;
        tests.retain(|t| t.realm == realm && !t.touched.is_empty());
        match tests.is_empty() || self.dice.chance(50) {
            true => self.push_more(realm).await,
            false => {
                let path = &self.dice.one_of(&tests).touched[0];
                self.push_file(realm, path).await;
            }
        }
    }

    /// Somebody moves a branch, which is in nobody's way.
    async fn push_more(&self, realm: &str) {
        let number = self.files.fetch_add(1, SeqCst);
        self.push_file(realm, &format!("later_{number}.txt")).await;
    }

    async fn push_file(&self, realm: &str, path: &str) {
        let tuple = &self.b.world.realm(realm).unwrap().tuple;
        let base = self.b.head(realm).await;
        let number = self.files.fetch_add(1, SeqCst);
        let dir = tempfile::tempdir_in(self.b.dir.path()).unwrap();
        let (ws, git) = (dir.path().join("ws"), Git::new());
        git.clone_at(&tuple.repo_url, &base, &ws).await.unwrap();
        std::fs::write(ws.join(path), format!("theirs {number}")).unwrap();
        let diff = git.diff_workspace(&ws, &base).await.unwrap().diff;
        let at = Timestamp(1_800_000_000_000);
        let built = git.build_candidate(&tuple.repo_url, realm, &base, &diff, at);
        let built = built.await.unwrap();
        git.publish(&built).await.unwrap();
        let moved = git.advance_branch(&tuple.repo_url, &tuple.branch, &base, &built.commit);
        moved.await.unwrap();
        self.tell(format!("somebody pushes {path} to {realm}"));
    }

    /// Somebody pushes a test that fails, or mends it.
    async fn flaw(&self, realm: &str, is_there: bool) {
        self.push_more(realm).await;
        let mut flawed = self.flawed.lock().unwrap();
        match is_there {
            true => flawed.insert(realm.to_owned()),
            false => flawed.remove(realm),
        };
        drop(flawed);
        self.tell(format!("a test on the branch of {realm} fails: {is_there}"));
    }

    fn start_runner(&self) {
        let (dice, good, flawed) = (self.dice.clone(), self.good.clone(), self.flawed.clone());
        let runner = self.b.runner(move |r| {
            if flawed.lock().unwrap().contains(&r.realm) {
                return match r.phase {
                    Phase::Control => Answer::Ran(vec![OLD], vec![FLAWED, NEW]),
                    Phase::Green => Answer::Ran(vec![OLD, NEW], vec![FLAWED]),
                    _ => Answer::Ran(vec![OLD], vec![FLAWED]),
                };
            }
            if good.load(SeqCst) || dice.chance(90) {
                return truth(r);
            }
            // The work is no good, or something else is wrong.
            match (dice.chance(20), r.phase) {
                (true, _) => Answer::CutShort,
                (false, Phase::Control) => Answer::Signed(TestResult::Passed),
                (false, _) => Answer::Signed(TestResult::Failed),
            }
        });
        *self.runner.lock().unwrap() = Some(runner);
    }

    /// The runner goes away once it is through with what there is, or it is back.
    async fn turn_runner(&self) {
        let is_there = self.runner.lock().unwrap().is_some();
        if is_there {
            while !self.b.all::<VerifyRequest>().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            *self.runner.lock().unwrap() = None;
        } else {
            self.start_runner();
        }
        self.tell(format!("the runner is there: {}", !is_there));
    }

    async fn ticket(&self, id: &str) -> Option<Typed<Ticket>> {
        let tickets = self.b.all::<Ticket>().await;
        let (jobs, verifier) = (self.b.all::<Job>().await, self.b.verifier().await);
        ticket_in_force(&verifier, &tickets, &jobs, id).cloned()
    }

    async fn jobs(&self, id: &str) -> Vec<Typed<Job>> {
        let mut jobs = self.b.all::<Job>().await;
        jobs.retain(|j| j.ticket == id);
        jobs
    }

    async fn withdraw(&self, id: &str) {
        let ticket = self.ticket(id).await;
        let Some(ticket) = ticket.filter(|t| t.state == TicketState::Open) else {
            return;
        };
        let bob = self.b.handle(&names::owner("bob"));
        let new = ticket.with_state(TicketState::Withdrawn);
        transition(&bob, &ticket, &new, NOW).await.unwrap().unwrap();
        self.tell(format!("bob withdraws {id}"));
    }

    /// By the hub's permissions any owner can take a ticket, and any agent a task, whoever they are
    /// for.
    async fn steal(&self) {
        let step = if self.dice.chance(50) {
            let any = Ticket::template().ticket(*self.dice.one_of(&TICKETS));
            let dave = self.b.handle(&names::owner("dave"));
            dave.step(&Step::new().take(any.into()), NOW).await
        } else {
            let dave = self.b.handle(&names::agent("dave"));
            let task = dave.claim(&Task::template().into(), LEASE, NOW).await;
            let Some(task) = task.unwrap() else { return };
            dave.step(&Step::new().guard(task.consume()), NOW).await
        };
        let gone = step.unwrap().is_some();
        self.tell(format!("dave takes something: {gone}"));
    }

    /// People have seen to it, or say so. As with `mas problem close`, all go that have the key.
    async fn close(&self, problem: &Typed<Problem>) {
        let named = problem.key.rsplit_once('#').and_then(|(key, _)| {
            let realm = key.rsplit_once(':')?.1;
            REALMS.iter().find(|(r, _)| *r == realm)
        });
        let owner = named.map_or("bob", |(_, owner)| owner);
        let closed = Problem {
            state: IssueState::Closed,
            ..problem.item.clone()
        };
        let all = self.b.all::<Problem>().await.into_iter();
        let same = all.filter(|p| p.key == problem.key);
        let step = same.fold(Step::new(), |step, p| step.take(p.this()));
        let step = step.out_kind(DEV, &closed).unwrap();
        let owner = self.b.handle(&names::owner(owner));
        owner.step(&step, NOW).await.unwrap().unwrap();
        self.tell(format!("closed {}", problem.key));
    }

    /// A merge actor gets another key, as the last may have been stolen.
    async fn rotate(&self, realm: &str) {
        let name = names::merge_actor(realm);
        let new = KeyPair::from_seed([self.files.fetch_add(1, SeqCst) as u8; 32]);
        let entry = TrustedKey::new(new.public(), Role::MergeActor, &name, &[realm]);
        let since = match self.dice.chance(50) {
            true => 0,
            false => self.b.rev().await,
        };
        let mut keys = self.keys.lock().unwrap().clone();
        let old = keys.iter().rev().find(|(of, _)| *of == name);
        let old = old.map_or_else(
            || self.b.world.key(&name).unwrap().key_id(),
            |k| k.1.key_id(),
        );
        self.b
            .trust(|t| {
                t.keys.push(entry);
                t.revoked.push(Revocation {
                    key_id: old,
                    distrust_from_rev: since,
                });
            })
            .await;
        keys.push((name, new));
        *self.keys.lock().unwrap() = keys;
        self.tell(format!(
            "the merge actor of {realm} has a new key, and the old one counts for nothing from \
             revision {since} on"
        ));
    }

    /// It turns out that somebody else wrote the ticket with bob's key.
    async fn revoke_author(&self) {
        let own = self.b.all::<Ticket>().await;
        let Some(own) = own.iter().find(|t| t.ticket == TICKETS[1]) else {
            return;
        };
        let key_id = self.b.world.key(&names::owner("bob")).unwrap().key_id();
        let verifier = self.b.verifier().await;
        if verifier
            .trust_policy()
            .revoked
            .iter()
            .any(|r| r.key_id == key_id)
        {
            return;
        }
        let new = KeyPair::from_seed([255; 32]);
        let entry = TrustedKey::new(new.public(), Role::Owner, "bob", &["b"]);
        let distrust_from_rev = own.envelope.rev;
        self.b
            .trust(|t| {
                t.keys.push(entry);
                t.revoked.push(Revocation {
                    key_id,
                    distrust_from_rev,
                });
            })
            .await;
        self.tell(format!(
            "bob's key counts for nothing from {distrust_from_rev} on"
        ));
    }

    /// The owner of realm c stops to declare it, or does so again.
    async fn declare(&self, there: bool) {
        let mut realms = self.b.all::<Realm>().await;
        realms.retain(|r| r.realm == "c");
        let carol = self.b.handle(&names::owner("carol"));
        match (realms.pop(), there) {
            (Some(realm), false) => {
                let step = Step::new().take(realm.this());
                carol.step(&step, NOW).await.unwrap().unwrap();
            }
            (None, true) => {
                let realm = &self.b.world.realm("c").unwrap().tuple;
                out_kind(&carol, DEV, realm).await.unwrap();
            }
            _ => return,
        }
        self.tell(format!("realm c is declared: {there}"));
    }

    async fn pass_time(&self, seconds: u64) {
        self.clock.advance(Duration::from_secs(seconds));
        self.b.kernel.tick().await.unwrap();
    }

    async fn intents(&self) -> Vec<Typed<MergeIntent>> {
        self.b.all().await
    }

    /// One of these realms, or any if there is none.
    fn one_with_work<'a>(&self, realms: impl Iterator<Item = &'a str>) -> &'a str {
        let known = |r: &&str| REALMS.iter().any(|(realm, _)| realm == r);
        let realms: Vec<_> = realms.filter(known).collect();
        match realms.is_empty() {
            true => self.dice.one_of(&REALMS).0,
            false => self.dice.one_of(&realms),
        }
    }

    /// Something happens.
    async fn happen(&self) {
        self.pass_time(1).await;
        let (realm, _) = *self.dice.one_of(&REALMS);
        match self.dice.below(110) {
            0..=29 => {
                let tasks = self.b.all::<Task>().await;
                let realms = tasks.iter().map(|t| &*t.realm);
                self.work(self.one_with_work(realms)).await;
            }
            30..=59 => {
                let (patches, intents) = (self.b.all::<Patch>().await, self.intents().await);
                let realms = patches.iter().map(|p| &*p.realm);
                let realms = realms.chain(intents.iter().map(|i| &*i.realm));
                self.merge(self.one_with_work(realms)).await;
            }
            60..=74 => self.settle().await,
            75..=81 => self.crashing_flow().await,
            82..=86 => self.push(realm).await,
            87..=93 => {
                let problems = self.b.problems().await;
                if !problems.is_empty() {
                    self.close(self.dice.one_of(&problems)).await;
                }
            }
            94 => self.steal().await,
            95 => self.rotate(realm).await,
            96 => self.withdraw(self.dice.one_of(&TICKETS)).await,
            97 => self.revoke_author().await,
            98 | 99 => self.declare(self.dice.chance(50)).await,
            100..=105 => {
                let is_there = self.flawed.lock().unwrap().contains(realm);
                self.flaw(realm, !is_there).await;
            }
            _ => self.turn_runner().await,
        }
    }

    /// Nothing is lost and nothing is there twice, once the flow rules have had their turn.
    async fn check(&self) {
        // Nobody holds anything any more, and what had to rest after that has done so.
        self.pass_time(10).await;
        self.pass_time(10).await;
        self.settle().await;
        let verifier = self.b.verifier().await;
        let mut tasks = self.b.all::<Task>().await;
        tasks.retain(|t| t.role.is_for_ticket() && task_counts(&verifier, t));
        let (patches, intents) = (self.b.all::<Patch>().await, self.intents().await);
        let problems = self.b.problems().await;
        self.is_told_once(&problems);
        let tests = self.b.all::<Tests>().await;
        for id in TICKETS {
            let jobs = self.jobs(id).await;
            let ticket = self.ticket(id).await;
            let state = ticket.as_ref().map(|t| t.state);
            let is_open = state == Some(TicketState::Open);
            assert!(
                is_open || jobs.iter().all(|j| is_over(j)),
                "{id}: {jobs:#?}"
            );
            assert!(!is_open || !jobs.is_empty(), "{id} was never begun");
            let names_it =
                |p: &&Typed<Problem>, slug: &str| p.key.starts_with(&format!("{id}/{slug}"));
            for job in &jobs {
                let key = job.key();
                let own = tasks
                    .iter()
                    .filter(|t| (&*t.contract, &t.target) == (id, &job.job));
                let own = own.count();
                let offered = patches
                    .iter()
                    .filter(|p| (&*p.contract, &p.target) == (id, &job.job));
                let offered = offered.count();
                let in_doubt = intents
                    .iter()
                    .any(|i| (&*i.contract, &i.target) == (id, &job.job));
                match job.state {
                    JobState::Open => {
                        let is_known = problems.iter().any(|p| names_it(&p, ""));
                        assert!(own <= 1, "{key} has {own} tasks");
                        assert!(offered <= 1, "{key} has {offered} patches");
                        assert!(own == 0 || offered == 0, "{key} has a task and a patch");
                        assert!(
                            own + offered == 1 || in_doubt || is_known,
                            "nobody works on {key}"
                        );
                    }
                    JobState::Failed => {
                        let slug = format!("failed:{}#", job.job);
                        let told = problems.iter().filter(|p| names_it(p, &slug)).count();
                        assert_eq!((own, told), (0, 1), "{key}");
                    }
                    _ => assert_eq!(own, 0, "{key} is {} and has a task", job.state),
                }
                if job.state == JobState::Done {
                    self.has_a_result(job, &jobs, &tests).await;
                }
            }
            if !is_open && !jobs.is_empty() {
                let asks =
                    |p: &&Typed<Problem>| names_it(p, "failed:") || names_it(p, "tests-fail");
                let asked: Vec<_> = problems.iter().filter(asks).collect();
                assert!(asked.is_empty(), "{asked:#?}");
                let lost = problems
                    .iter()
                    .filter(|p| names_it(p, "ticket-does-not-count"));
                assert!(state.is_some() || lost.count() <= 1);
            }
        }
        // Nothing is merged twice, and nothing for a question.
        let questions = self.b.all::<Ticket>().await;
        let questions = questions.iter().filter(|t| t.wants == Wants::Answer);
        let questions: Vec<_> = questions.map(|t| format!("{} ", t.ticket)).collect();
        for (realm, _) in REALMS {
            let log = self.b.git(realm, &["log", "--format=%s", "main"]);
            let mut seen = BTreeSet::new();
            for title in log
                .lines()
                .filter(|l| TICKETS.iter().any(|t| l.starts_with(t)))
            {
                assert!(seen.insert(title), "{title} is there twice");
                assert!(!questions.iter().any(|q| title.starts_with(q)), "{title}");
            }
        }
    }

    /// However often the branch has moved since its tests began to fail.
    fn is_told_once(&self, problems: &[Typed<Problem>]) {
        let flaws = problems.iter().filter_map(|p| p.key.rsplit_once('#'));
        let flaws = flaws.filter(|(of, _)| of.contains(TESTS_FAIL_WITHOUT_PATCH));
        let mut seen = BTreeSet::new();
        for (of, _) in flaws {
            assert!(seen.insert(of), "{of} is there twice: {problems:#?}");
        }
    }

    /// Something was merged for the job, or for one that it has waited for, or it wants an answer.
    async fn has_a_result(&self, job: &Typed<Job>, all: &[Typed<Job>], tests: &[Typed<Tests>]) {
        let result = job.result.as_ref();
        if job.wants == Wants::Answer {
            let is_there = result.is_some_and(|r| !r.summary.is_empty());
            return assert!(is_there, "{} has no answer", job.key());
        }
        if result.is_some_and(|r| r.commit.is_some()) {
            return;
        }
        let verifier = self.b.verifier().await;
        let tests = tests_in_force(&verifier, tests, &job.realm, &job.ticket, &job.job);
        let since = tests.map_or(0, |t| t.id());
        let needed = all.iter().filter(|j| job.needs.contains(&j.job));
        let mut merged = false;
        for needed in needed {
            let records = self.b.records(&needed.realm).await;
            let own = |r: &&Typed<_>| is_record_of(r, needed);
            merged |= records.iter().filter(own).any(|r| r.id() > since);
        }
        assert!(
            merged,
            "{} is done, and nothing was merged for it",
            job.key()
        );
    }

    /// From here on everybody does their best, and the tickets come to an end.
    async fn finish(&self) {
        self.good.store(true, SeqCst);
        self.tell("now everybody does their best");
        self.declare(true).await;
        let is_away = self.runner.lock().unwrap().is_none();
        if is_away {
            self.turn_runner().await;
        }
        for round in 0..ROUNDS {
            self.pass_time(400).await;
            self.settle().await;
            // The branches go on for a while before somebody mends their tests.
            let flawed = self.flawed.lock().unwrap().clone();
            for realm in &flawed {
                match round < FLAWED_FOR {
                    true => self.push_more(realm).await,
                    false => self.flaw(realm, false).await,
                }
            }
            self.is_told_once(&self.b.problems().await);
            for problem in self.b.problems().await {
                // The first are over once the runner is back, the others once the tests are mended.
                let is_flaw = problem.key.contains(TESTS_FAIL_WITHOUT_PATCH);
                if !is_passing(&problem) && !(is_flaw && !flawed.is_empty()) {
                    self.close(&problem).await;
                }
            }
            self.settle().await;
            for (realm, _) in REALMS {
                self.work(realm).await;
            }
            self.settle().await;
            for (realm, _) in REALMS {
                self.merge(realm).await;
            }
            self.settle().await;
            if self.is_all_over().await {
                self.check().await;
                return;
            }
        }
        for id in TICKETS {
            eprintln!("{:#?}", self.jobs(id).await);
        }
        eprintln!("{:#?}", self.b.problems().await);
        panic!("the tickets are not over after {ROUNDS} rounds");
    }

    async fn is_all_over(&self) -> bool {
        for id in TICKETS {
            let ticket = self.ticket(id).await;
            let is_open = ticket.is_some_and(|t| t.state == TicketState::Open);
            if is_open || !self.jobs(id).await.iter().all(|j| is_over(j)) {
                return false;
            }
        }
        // Some may be left of a ticket that was withdrawn, for the merge actors to turn down.
        self.b.all::<Task>().await.is_empty()
            && self.b.all::<Patch>().await.is_empty()
            && self.b.problems().await.is_empty()
    }
}

fn is_over(job: &Job) -> bool {
    [JobState::Done, JobState::Dropped].contains(&job.state)
}

fn is_record_of(record: &Typed<mas_vocab::kinds::MergeRecord>, job: &Job) -> bool {
    (&record.contract, &record.target, record.role) == (&job.ticket, &job.job, TaskRole::Code)
}

async fn run(seed: u64, steps: usize) {
    let sim = Sim::new(seed).await;
    sim.start_runner();
    sim.settle().await;
    for n in 0..steps {
        sim.happen().await;
        if n % 10 == 9 {
            sim.check().await;
        }
    }
    sim.finish().await;
}

/// The seeds that `MAS_SEEDS` names, as in `100..200`.
fn seeds() -> std::ops::Range<u64> {
    let Ok(range) = std::env::var("MAS_SEEDS") else {
        return 10..17;
    };
    let (from, to) = range.split_once("..").expect("a range like 100..200");
    from.parse().unwrap()..to.parse().unwrap()
}

#[test]
fn tickets_come_to_an_end_whatever_happens() {
    let steps = std::env::var("MAS_STEPS").map_or(40, |n| n.parse().unwrap());
    let seeds = Mutex::new(seeds());
    // Each run is on a thread of its own, where the same seed leads to the same.
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let failed = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..cores {
            scope.spawn(|| loop {
                let Some(seed) = seeds.lock().unwrap().next() else {
                    return;
                };
                let runtime = tokio::runtime::Builder::new_current_thread();
                let runtime = { runtime }.enable_all().build().unwrap();
                let run = || runtime.block_on(run(seed, steps));
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).is_err() {
                    failed.lock().unwrap().push(seed);
                }
            });
        }
    });
    let failed = failed.into_inner().unwrap();
    assert!(failed.is_empty(), "seeds {failed:?}");
}
