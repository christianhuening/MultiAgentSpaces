//! The demo world over a real kernel, with the other actors played by hand.
#![allow(dead_code)]

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use mas_core::{Claimed, Space, Step, Template};
use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld, CONSUMERS, CONTRACT};
use mas_kernel::{Clock, Config, Handle, Kernel, Location, ManualClock, SystemClock};
use mas_merge::{Checkpoint, MergeActor, MergeConfig, Outcome};
use mas_trust::*;
use mas_vocab::kinds::{
    Evidence, IssueState, MergeRecord, Obligation, ObligationState, OpenTo, Patch, Problem, Task,
    TaskBrief, TestKit, VerifyRequest,
};
use mas_vocab::{
    out_kind, scan_kind, transition, BlobStore, CommitId, Framework, FsBlobStore, Git, Kind,
    KitSelector, StepExt, Typed, DEFAULT_SPACE as DEV,
};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub type Actor = MergeActor<Handle, Arc<FsBlobStore>>;
pub const NOW: Duration = Duration::ZERO;

pub struct Bench {
    pub dir: TempDir,
    pub world: Arc<DemoWorld>,
    pub kernel: Kernel,
}

/// What the played runner does with a request.
#[derive(Clone)]
pub enum Answer {
    /// Signs this result.
    Signed(TestResult),
    /// Signs the expected result with another key.
    Forged(String),
    /// Signs the expected result, but observed on another commit.
    Misplaced(CommitId),
    /// Signs that the run was killed at the time limit.
    CutShort,
    /// The same, but one test had failed by then.
    FailedAndCutShort,
    /// Signs the expected result, with one test skipped.
    Skipped,
    /// Signs that these tests passed and those failed.
    Ran(Vec<&'static str>, Vec<&'static str>),
    /// Signs this, but about another list of the realm's own tests, as if its settings or the
    /// runner's version of the language had changed.
    About(&'static str, Box<Answer>),
    /// Takes the request and never answers.
    Silence,
}

/// What the scenario's tests really do.
pub fn truth(r: &VerifyRequest) -> Answer {
    Answer::Signed(match r.phase {
        Phase::Control => TestResult::Failed,
        _ => TestResult::Passed,
    })
}

/// Answers requests until dropped.
pub struct Runner(JoinHandle<()>);
impl Drop for Runner {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Bench {
    /// The seeded world, before the change is proposed.
    pub async fn bare(clock: Arc<dyn Clock>) -> Self {
        Self::bare_with(clock, |_| {}).await
    }

    /// The same, with other settings of the space.
    async fn bare_with(clock: Arc<dyn Clock>, edit: impl FnOnce(&mut Config)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let options = DemoOptions::default();
        let world = DemoWorld::create(&repo_fixtures_dir(), &dir.path().join("w"), options)
            .await
            .unwrap();
        let mut config = world.kernel_config();
        config.backoff_base_ms = 1;
        edit(&mut config);
        let kernel = Kernel::open_with_clock(&Location::Memory, config, clock).unwrap();
        world.seed(|p| kernel.handle(p)).await.unwrap();
        // So that every movement of a branch leaves a line in its log.
        for r in world.realms() {
            let args = ["config", "core.logAllRefUpdates", "always"];
            let mut git = Command::new("git");
            git.arg("-C").arg(r.tuple.repo_url.as_str()).args(args);
            assert!(git.status().unwrap().success());
        }
        Bench {
            dir,
            world: Arc::new(world),
            kernel,
        }
    }

    /// Another space with the same root key, people, keys and repositories, as somebody has
    /// who works on the same services in two spaces.
    pub async fn elsewhere(&self) -> DemoWorld {
        let options = DemoOptions {
            space_id: "elsewhere".into(),
            ..DemoOptions::default()
        };
        let dir = self.dir.path().join("elsewhere");
        let there = DemoWorld::create(&repo_fixtures_dir(), &dir, options)
            .await
            .unwrap();
        assert_eq!(there.root_public(), self.world.root_public());
        there
    }

    /// The change is proposed.
    pub async fn proposed() -> Self {
        Self::proposed_at(Arc::new(SystemClock::new())).await
    }

    pub async fn proposed_at(clock: Arc<dyn Clock>) -> Self {
        Self::proposed_with(clock, |_| {}).await
    }

    async fn proposed_with(clock: Arc<dyn Clock>, edit: impl FnOnce(&mut Config)) -> Self {
        let b = Self::bare_with(clock, edit).await;
        let alice = b.handle(&names::owner("alice"));
        b.world.propose_change(&alice).await.unwrap().unwrap();
        b
    }

    /// The provider has expanded, and every consumer has its obligation and task.
    pub async fn expanded() -> Self {
        Self::expanded_at(Arc::new(SystemClock::new())).await
    }

    pub async fn manual() -> (Self, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::new(1_800_000_000_000));
        (Self::expanded_at(clock.clone()).await, clock)
    }

    async fn expanded_at(clock: Arc<dyn Clock>) -> Self {
        Self::expanded_with(clock, |_| {}).await
    }

    pub async fn expanded_with(clock: Arc<dyn Clock>, edit: impl FnOnce(&mut Config)) -> Self {
        let b = Self::proposed_with(clock, edit).await;
        let runner = b.runner(truth);
        b.offer("alice", "a", "inventory_api/expand.py").await;
        b.expect_merge("a").await;
        drop(runner);
        let flow = b.handle(names::FLOW);
        for realm in CONSUMERS {
            let obligation = Obligation {
                contract: CONTRACT.into(),
                realm: realm.into(),
                target: b.world.d1().into(),
                state: ObligationState::Open,
                round: 1,
            };
            out_kind(&flow, DEV, &obligation).await.unwrap();
            b.task(realm, TaskRole::Adapt, Some(obligation.key())).await;
        }
        b
    }

    /// Every consumer has adapted and the provider's contract task is out.
    pub async fn all_adapted() -> Self {
        let b = Self::expanded().await;
        let _runner = b.runner(truth);
        for (person, realm) in [("bob", "b"), ("carol", "c"), ("dave", "d")] {
            b.offer(person, realm, "stock_report/x.py").await;
            b.expect_merge(realm).await;
        }
        b.task("a", TaskRole::Contract, None).await;
        b
    }

    pub async fn task(&self, realm: &str, role: TaskRole, obligation: Option<String>) {
        let task = Task {
            realm: realm.into(),
            contract: CONTRACT.into(),
            target: self.world.d1().into(),
            role,
            round: 1,
            open_to: OpenTo::Owner,
            obligation,
            brief: TaskBrief {
                objective: "do it".into(),
                ..TaskBrief::default()
            },
            base_hint: None,
            fixture: None,
        };
        let flow = self.handle(names::FLOW);
        out_kind(&flow, DEV, &task).await.unwrap();
    }

    pub fn handle(&self, name: &str) -> Handle {
        self.kernel.handle(name).unwrap()
    }

    pub fn config(&self, realm: &str) -> MergeConfig {
        MergeConfig {
            evidence_timeout: Duration::from_secs(10),
            retry_after: NOW,
            poll: Duration::from_millis(20),
            ..MergeConfig::new(realm, self.world.space_id())
        }
    }

    pub fn actor(&self, realm: &str) -> Actor {
        self.actor_with(self.config(realm))
    }

    pub fn actor_with(&self, config: MergeConfig) -> Actor {
        let name = names::merge_actor(&config.realm);
        let key = self.world.key(&name).unwrap().clone();
        self.actor_with_key(config, key)
    }

    pub fn actor_with_key(&self, config: MergeConfig, key: KeyPair) -> Actor {
        MergeActor::new(
            self.handle(&names::merge_actor(&config.realm)),
            self.world.blobs().clone(),
            key,
            self.world.root_public(),
            config,
        )
    }

    // --- rules ----------------------------------------------------------------------

    /// The last revision.
    pub async fn rev(&self) -> u64 {
        let flow = self.handle(names::FLOW);
        flow.scan(&Task::template(), 0).await.unwrap().rev
    }

    /// Publishes the next trust policy, changed by `edit`.
    pub async fn trust(&self, edit: impl FnOnce(&mut TrustPolicy)) {
        let mut trust = self.verifier().await.trust_policy().clone();
        trust.version += 1;
        edit(&mut trust);
        let version = trust.version;
        let root = self.world.key(names::ROOT).unwrap();
        let envelope = sign_statement(&Statement::new(trust).unwrap(), root).unwrap();
        let tuple = mas_vocab::kinds::TrustPolicy { version, envelope };
        let admin = self.handle(names::ADMIN);
        out_kind(&admin, DEV, &tuple).await.unwrap();
    }

    /// Revokes a key for everything from `rev` on.
    pub async fn revoke(&self, name: &str, rev: u64) {
        let key_id = self.world.key(name).unwrap().key_id();
        self.trust(|t| {
            t.revoked.push(Revocation {
                key_id,
                distrust_from_rev: rev,
            })
        })
        .await;
    }

    /// A verifier with the newest trust policy.
    pub async fn verifier(&self) -> Verifier {
        let mut verifier = self.world.verifier().clone();
        let all = self.all::<mas_vocab::kinds::TrustPolicy>().await;
        assert_eq!(mas_vocab::adopt(&mut verifier, &all).len(), 0);
        verifier
    }

    /// The realm's first policy, changed by `edit`, as version 2 and signed by the owner.
    pub fn next_policy(
        &self,
        realm: &str,
        edit: impl FnOnce(&mut Policy),
    ) -> mas_vocab::kinds::Policy {
        let realm = self.world.realm(realm).unwrap();
        let mut policy = realm.policy.clone();
        policy.version = 2;
        edit(&mut policy);
        let key = self.world.key(&names::owner(&realm.tuple.owner)).unwrap();
        mas_vocab::kinds::Policy::sign(&policy, key).unwrap()
    }

    /// Publishes [`Self::next_policy`].
    pub async fn repolicy(&self, realm: &str, edit: impl FnOnce(&mut Policy)) {
        let policy = self.next_policy(realm, edit);
        let owner = &self.world.realm(realm).unwrap().tuple.owner;
        let owner = self.handle(&names::owner(owner));
        out_kind(&owner, DEV, &policy).await.unwrap();
    }

    pub async fn expect_merge(&self, realm: &str) -> CommitId {
        match one(&self.actor(realm)).await {
            Outcome::Merged { candidate } => candidate,
            other => panic!("{other:?}"),
        }
    }

    // --- worker ---------------------------------------------------------------------

    /// Claims the realm's task and offers a patch that writes `path`. Returns its id.
    pub async fn offer(&self, person: &str, realm: &str, path: &str) -> u64 {
        let agent = self.handle(&names::agent(person));
        let template = Task::template().realm(realm);
        let claimed = agent
            .claim(&template, Duration::from_secs(60), NOW)
            .await
            .unwrap()
            .expect("a task");
        let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
        let patch = self.patch(person, &task, path).await;
        self.send(person, &patch, Some(&claimed)).await
    }

    pub async fn send(&self, person: &str, patch: &Patch, task: Option<&Claimed>) -> u64 {
        let agent = self.handle(&names::agent(person));
        let step = task.map_or(Step::new(), |t| Step::new().guard(t.consume()));
        let step = step.out_kind(DEV, patch).unwrap();
        let commit = agent.step(&step, NOW).await.unwrap().unwrap();
        assert!(commit.outs[0].created);
        commit.outs[0].tuple.id()
    }

    /// A signed patch for a task, on the current head.
    pub async fn patch(&self, person: &str, task: &Task, path: &str) -> Patch {
        let base = self.head(&task.realm).await;
        let scratch = tempfile::tempdir_in(self.dir.path()).unwrap();
        let ws = scratch.path().join("ws");
        let url = &self.world.realm(&task.realm).unwrap().tuple.repo_url;
        let git = Git::new();
        git.clone_at(url, &base, &ws).await.unwrap();
        let file = ws.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, format!("# {person} round {}\n", task.round)).unwrap();
        let diff = git.diff_workspace(&ws, &base).await.unwrap();
        let digest = self.world.blobs().put(&diff.diff).await.unwrap();
        let statement = mas_trust::Patch {
            realm: task.realm.clone(),
            base: base.to_string(),
            diff: digest.clone(),
            task: task.key(),
            author: person.into(),
        };
        let key = self.world.key(&names::agent(person)).unwrap();
        Patch {
            realm: task.realm.clone(),
            contract: task.contract.clone(),
            target: task.target.clone(),
            author: person.into(),
            role: task.role,
            round: task.round,
            base,
            diff: digest,
            task: task.key(),
            envelope: sign_statement(&Statement::new(statement).unwrap(), key).unwrap(),
            summary: String::new(),
            // A lie the merge actor must not fall for.
            touched: vec!["README.md".into()],
        }
    }

    // --- runner ---------------------------------------------------------------------

    pub fn runner(&self, answer: impl Fn(&VerifyRequest) -> Answer + Send + 'static) -> Runner {
        self.runner_with_log(Digest::of_bytes("log"), answer)
    }

    pub fn runner_with_log(
        &self,
        log: Digest,
        answer: impl Fn(&VerifyRequest) -> Answer + Send + 'static,
    ) -> Runner {
        let space = self.handle(names::RUNNER);
        let world = self.world.clone();
        Runner(tokio::spawn(async move {
            loop {
                let any = VerifyRequest::template();
                let lease = Duration::from_secs(60);
                let Ok(claimed) = space.claim(&any, lease, lease).await else {
                    return;
                };
                let Some(claimed) = claimed else { continue };
                let request = VerifyRequest::from_tuple(&claimed.tuple.tuple).unwrap();
                let answer = answer(&request);
                if matches!(answer, Answer::Silence) {
                    space
                        .step(&Step::new().guard(claimed.consume()), NOW)
                        .await
                        .unwrap();
                    continue;
                }
                let evidence = Evidence {
                    log: log.clone(),
                    ..evidence(&world, &request, &answer)
                };
                let step = Step::new().guard(claimed.consume());
                let step = step.out_kind(DEV, &evidence).unwrap();
                space.step(&step, NOW).await.unwrap().unwrap();
            }
        }))
    }

    // --- what is there --------------------------------------------------------------

    pub async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let flow = self.handle(names::FLOW);
        let found = scan_kind(&flow, &T::template(), 1000).await.unwrap();
        assert!(found.malformed.is_empty());
        found.items
    }

    pub async fn head(&self, realm: &str) -> CommitId {
        let t = &self.world.realm(realm).unwrap().tuple;
        let head = Git::new().branch_head(&t.repo_url, &t.branch).await;
        head.unwrap().unwrap()
    }

    /// Runs git in a realm's repository, as somebody outside would.
    pub fn git(&self, realm: &str, args: &[&str]) -> String {
        let url = &self.world.realm(realm).unwrap().tuple.repo_url;
        let out = Command::new("git")
            .arg("-C")
            .arg(url.as_str())
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(["AUTHOR", "COMMITTER"].map(|w| (format!("GIT_{w}_NAME"), "x")))
            .envs(["AUTHOR", "COMMITTER"].map(|w| (format!("GIT_{w}_EMAIL"), "x@x")))
            .envs(["AUTHOR", "COMMITTER"].map(|w| (format!("GIT_{w}_DATE"), "@1800000000 +0000")))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// How often the realm's branch has been moved since the world was made.
    pub fn moves(&self, realm: &str) -> usize {
        let url = &self.world.realm(realm).unwrap().tuple.repo_url;
        let log = Path::new(url.as_str()).join("logs/refs/heads/main");
        std::fs::read_to_string(log).map_or(0, |s| s.lines().count())
    }

    pub async fn obligation(&self, realm: &str) -> (ObligationState, u32) {
        let all = self.all::<Obligation>().await;
        let o = all.iter().find(|o| o.realm == realm).unwrap();
        (o.state, o.round)
    }

    /// Open problems.
    pub async fn problems(&self) -> Vec<Typed<Problem>> {
        let mut all = self.all::<Problem>().await;
        all.retain(|p| p.state == IssueState::Open);
        all
    }

    /// How often the runner has answered about a realm.
    pub async fn answered(&self, realm: &str) -> usize {
        let all = self.all::<Evidence>().await;
        all.iter().filter(|e| e.request.realm == realm).count()
    }

    pub async fn records(&self, realm: &str) -> Vec<Typed<MergeRecord>> {
        let mut all = self.all::<MergeRecord>().await;
        all.retain(|r| r.realm == realm);
        all
    }

    pub async fn tasks(&self, realm: &str) -> Vec<Typed<Task>> {
        let mut all = self.all::<Task>().await;
        all.retain(|r| r.realm == realm);
        all
    }

    /// Waits until requests for verification are out.
    pub async fn requested(&self) {
        let flow = self.handle(names::FLOW);
        let found = flow
            .rd(&VerifyRequest::template(), Duration::from_secs(10))
            .await;
        found.unwrap().expect("a request");
    }
}

/// Processes one patch, which must be there.
pub async fn one(actor: &Actor) -> Outcome {
    let cancel = CancellationToken::new();
    let report = actor.process_one(NOW, &cancel).await.unwrap();
    report.expect("a patch").outcome
}

/// Asserts a rejection and returns its explanation.
pub fn rejected(outcome: Outcome, want: &str) -> String {
    match outcome {
        Outcome::Rejected { reason, detail, .. } if reason == want => detail,
        other => panic!("expected a rejection for {want}: {other:?}"),
    }
}

/// Asserts a deferral and returns what stood in the way.
pub fn deferred(outcome: Outcome) -> String {
    match outcome {
        Outcome::Deferred { why } => why,
        other => panic!("expected a deferral: {other:?}"),
    }
}

/// Asserts that a reason names this space and the one of [`Bench::elsewhere`].
pub fn names_both_spaces(b: &Bench, why: &str) {
    let here = b.world.space_id();
    assert!(why.contains(here) && why.contains("elsewhere"), "{why}");
}

/// Offers a patch for realm b and stops its actor when the branch has moved, before the merge is
/// on record. Its lease does not outlast it for long.
pub async fn stop_when_pushed(b: &Bench) {
    b.offer("bob", "b", "stock_report/x.py").await;
    let config = MergeConfig {
        lease: Duration::from_millis(300),
        ..b.config("b")
    };
    let actor = crash_at(b.actor_with(config), Checkpoint::Pushed);
    let cancel = CancellationToken::new();
    actor.process_one(NOW, &cancel).await.unwrap_err();
}

/// Stops an actor at a checkpoint.
pub fn crash_at(actor: Actor, at: Checkpoint) -> Actor {
    use std::ops::ControlFlow::{Break, Continue};
    actor.with_checkpoints(move |c| if c == at { Break(()) } else { Continue(()) })
}

/// The list of tests of a realm in Go, see [`own_tests`].
pub const IN_GO: &str = "in go";

/// A realm's own tests as the runner publishes them. One test is only on this list.
pub fn own_tests(world: &DemoWorld, realm: &str, list: &str) -> TestKit {
    let framework = match list {
        IN_GO => Framework::GoTest,
        _ => Framework::PythonUnittest,
    };
    let manifest = KitManifest {
        name: format!("pre-existing:{realm}"),
        role: "pre-existing".into(),
        oracle: OracleClass::PreExisting,
        realm: None,
        framework: framework.name().into(),
        test_dir: "tests".into(),
        tree_digest: Digest::of_bytes(realm),
        declared_tests: ["a", "b", &format!("only_{list}")]
            .map(|name| format!("test_it.T.{name}"))
            .into(),
        network: "none".into(),
    };
    let key = world.key(names::RUNNER).unwrap();
    let archive = Digest::of_bytes("archive");
    TestKit::sign(&manifest, realm, names::RUNNER, archive, key).unwrap()
}

pub fn evidence(world: &DemoWorld, r: &VerifyRequest, answer: &Answer) -> Evidence {
    let Answer::Signed(expected) = truth(r) else {
        unreachable!()
    };
    let (list, answer) = match answer {
        Answer::About(list, answer) => (*list, &**answer),
        answer => ("", answer),
    };
    let (result, key, subject) = match answer {
        Answer::Signed(result) => (*result, names::RUNNER, &r.subject),
        Answer::Forged(key) => (expected, key.as_str(), &r.subject),
        Answer::Misplaced(commit) => (expected, names::RUNNER, commit),
        Answer::CutShort | Answer::FailedAndCutShort => {
            (TestResult::Failed, names::RUNNER, &r.subject)
        }
        Answer::Skipped => (expected, names::RUNNER, &r.subject),
        Answer::Ran(_, failed) => {
            let result = match failed.is_empty() {
                true => TestResult::Passed,
                false => TestResult::Failed,
            };
            (result, names::RUNNER, &r.subject)
        }
        Answer::Silence | Answer::About(..) => unreachable!(),
    };
    let (kit, tree) = match &r.kit {
        KitSelector::PreExisting => {
            let of = |what: &str| Digest::of_bytes(format!("{what} {} {}", r.realm, r.tests_from));
            let kit = KitRef {
                manifest_digest: match list {
                    "" => of("kit"),
                    list => own_tests(world, &r.realm, list).digest,
                },
                role: "pre-existing".into(),
                oracle: OracleClass::PreExisting,
                author: names::RUNNER.into(),
            };
            (kit, of("tree"))
        }
        KitSelector::Manifest(digest) => {
            let kit = world.kits().all().into_iter().find(|k| k.digest == *digest);
            let kit = kit.unwrap();
            let kit_ref = KitRef {
                manifest_digest: kit.digest.clone(),
                role: kit.role.clone(),
                oracle: kit.oracle,
                author: kit.author.clone(),
            };
            (kit_ref, kit.tree.clone())
        }
    };
    let passed = result == TestResult::Passed;
    let test = |name: &str| format!("test_it.T.{name}");
    let interrupted = |name: &str| format!("{}{}", TestExecution::INTERRUPTED, test(name));
    // No two runs are the same statement.
    static RUNS: AtomicI64 = AtomicI64::new(0);
    let second = 1_700_000_000 + RUNS.fetch_add(1, Ordering::Relaxed);
    let at = chrono::DateTime::from_timestamp(second, 0).unwrap();
    let statement = Statement::test_execution(
        &r.realm,
        subject.as_str(),
        TestExecution {
            result,
            audience: Audience {
                space_id: world.space_id().into(),
            },
            runner: RunnerIdentity {
                identity: names::RUNNER.into(),
                trust_domain: mas_demo::TRUST_DOMAIN.into(),
            },
            phase: r.phase,
            kit: kit.clone(),
            tests: TestsRef {
                tree_digest: tree,
                source_commit: (r.kit == KitSelector::PreExisting)
                    .then(|| r.tests_from.to_string()),
            },
            fixture: r.fixture.clone(),
            lineage: Lineage {
                contract: r.contract.clone(),
                target: r.target.clone(),
            },
            discharges: r.obligation.clone().map(|obligation| Discharges {
                obligation,
                attempt: 1,
            }),
            base: BaseRef {
                commit: r.base.to_string(),
            },
            runs: RunCounts {
                n: r.runs,
                passed: if passed { r.runs } else { 0 },
            },
            non_vacuity: NonVacuityCounts {
                declared: match answer {
                    Answer::Ran(passed, failed) => (passed.len() + failed.len()) as u32,
                    _ => 2,
                },
                executed: match answer {
                    Answer::Ran(passed, failed) => (passed.len() + failed.len()) as u32,
                    Answer::CutShort | Answer::FailedAndCutShort => 3,
                    _ => 2,
                },
                skipped: matches!(answer, Answer::Skipped).into(),
            },
            passed_tests: match answer {
                Answer::Ran(passed, _) => passed.iter().map(|t| t.to_string()).collect(),
                Answer::FailedAndCutShort => vec![],
                _ if passed => vec![test("a"), test("b")],
                _ => vec![test("a")],
            },
            failed_tests: match answer {
                Answer::Ran(_, failed) => failed.iter().map(|t| t.to_string()).collect(),
                Answer::CutShort => vec![interrupted("b"), TestExecution::TIMED_OUT.into()],
                Answer::FailedAndCutShort => {
                    vec![test("a"), interrupted("b"), TestExecution::TIMED_OUT.into()]
                }
                _ if passed => vec![],
                _ => vec![test("b")],
            },
            policy: r.policy.clone().map(|digest| PolicyRef { digest }),
            log: LogRef { rev: 1 },
            started_at: at,
            finished_at: at,
        },
    );
    let envelope = sign_statement(&statement, world.key(key).unwrap()).unwrap();
    Evidence {
        request: r.clone(),
        result,
        statement: envelope.statement_digest().unwrap(),
        kit_manifest: kit.manifest_digest,
        envelope,
        log: Digest::of_bytes("log"),
    }
}

/// Gives a realm's merge actor a new key and distrusts the old one from `rev` on.
pub async fn rotate(b: &Bench, realm: &str, rev: u64) -> KeyPair {
    let new = KeyPair::from_seed([7; 32]);
    let name = names::merge_actor(realm);
    let entry = TrustedKey::new(new.public(), Role::MergeActor, &name, &[realm]);
    b.trust(|t| t.keys.push(entry)).await;
    b.revoke(&name, rev).await;
    new
}

/// Lets the space give up the only patch there is.
pub async fn wear_out(b: &Bench, clock: &ManualClock) {
    let space = b.handle(&names::merge_actor("b"));
    let any = Template::new("dev", "patch");
    for _ in 0..b.kernel.config().default_max_attempts {
        clock.advance(Duration::from_secs(3600));
        b.kernel.tick().await.unwrap();
        // Past the backoff.
        clock.advance(Duration::from_secs(1));
        space
            .claim(&any, Duration::from_secs(1), NOW)
            .await
            .unwrap();
    }
    clock.advance(Duration::from_secs(3600));
    b.kernel.tick().await.unwrap();
    assert!(b.all::<Patch>().await.is_empty());
}

/// Moves a realm's branch by a commit on top of its head.
pub async fn move_on(b: &Bench, realm: &str) -> CommitId {
    let tuple = &b.world.realm(realm).unwrap().tuple;
    let base = b.head(realm).await;
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    let git = Git::new();
    git.clone_at(&tuple.repo_url, &base, &ws).await.unwrap();
    std::fs::write(ws.join("later.txt"), base.as_str()).unwrap();
    let diff = git.diff_workspace(&ws, &base).await.unwrap();
    let at = mas_core::Timestamp(1_800_000_000_000);
    let candidate = git
        .build_candidate(&tuple.repo_url, realm, &base, &diff.diff, at)
        .await
        .unwrap();
    git.publish(&candidate).await.unwrap();
    git.advance_branch(&tuple.repo_url, &tuple.branch, &base, &candidate.commit)
        .await
        .unwrap();
    candidate.commit
}

/// An owner closes a problem.
pub async fn close(b: &Bench, problem: &Typed<Problem>) {
    let closed = Problem {
        state: IssueState::Closed,
        ..problem.item.clone()
    };
    let alice = b.handle(&names::owner("alice"));
    transition(&alice, problem, &closed, NOW)
        .await
        .unwrap()
        .unwrap();
}
