//! A space, a simulated GitHub, and the flow and the owners played by hand.
#![allow(dead_code)]

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use mas_core::{
    Claimed, Commit, EventBatch, Lease, OutOpts, OutResult, Principal, Result, Snapshot, Space,
    SpaceError, Step, Stored, Template, Tuple,
};
use mas_github::fake::{FakeGithub, FakeIssue, FakeRequest, Role};
use mas_github::{Bridge, BridgeConfig, Pass, Repository};
use mas_kernel::{Config, Handle, Kernel};
use mas_trust::{
    sign_statement, Audience, Digest, KeyPair, OracleClass, Phase, RequireLine, Statement,
    SubjectSelector, TaskRole, TestResult, TrustPolicy, TrustedKey, Verifier,
};
use mas_vocab::kinds::{
    FollowUp, FollowUpState, GoSettings, IssueState, Job, JobResult, JobState, Patch, Policy,
    Problem, Realm, Task, TaskBrief, Ticket, TicketState, VerifyRequest, Wants,
};
use mas_vocab::{
    out_kind, roles, scan_kind, standard_rules, transition, BranchName, CommitId, Kind,
    KitSelector, RepoDir, RepoUrl, StepExt, Typed, DEFAULT_SPACE,
};

pub const NOW: Duration = Duration::ZERO;
pub const SHOP: &str = "acme/shop";
pub const PRICING: &str = "acme/pricing";
/// The bridge's account.
pub const ACCOUNT: &str = "mas-bridge";
pub const LABEL: &str = "mas";
pub const QUESTION: &str = "mas-question";

pub struct Setup {
    pub kernel: Kernel,
    pub github: FakeGithub,
}

/// The owners of the two realms, with the seeds of their keys.
const OWNERS: [(&str, &str, u8); 2] = [("ann", "shop", 2), ("carl", "pricing", 3)];

/// Knows ann as owner of shop and carl as that of pricing.
fn verifier() -> Verifier {
    let root = KeyPair::from_seed([1; 32]);
    let key = |(subject, realm, seed)| {
        let public = KeyPair::from_seed([seed; 32]).public();
        TrustedKey::new(public, mas_trust::Role::Owner, subject, &[realm])
    };
    let policy = TrustPolicy {
        audience: Audience::new("hub"),
        version: 1,
        trust_domain: "test".into(),
        keys: OWNERS.map(key).into(),
        revoked: vec![],
    };
    let envelope = sign_statement(&Statement::new(policy).unwrap(), &root).unwrap();
    Verifier::new(root.public(), "hub", &envelope).unwrap()
}

impl Setup {
    /// Two repositories, in both of which mona may set labels.
    pub async fn new() -> Setup {
        let s = Setup::undeclared().await;
        s.declare().await;
        s
    }

    /// The same before the owners have said anything in the space.
    pub async fn undeclared() -> Setup {
        Setup::with(FakeGithub::start(ACCOUNT).await.unwrap())
    }

    /// The token is that of an App.
    pub async fn app(account: &str) -> Setup {
        let github = FakeGithub::start(account).await.unwrap();
        github.is_app();
        let s = Setup::with(github);
        s.declare().await;
        s
    }

    fn with(github: FakeGithub) -> Setup {
        let config = Config {
            space_id: "hub".into(),
            principals: vec![
                Principal::new("ann", roles::OWNER).owner("ann"),
                Principal::new("carl", roles::OWNER).owner("carl"),
                Principal::new("flow", roles::FLOW),
                Principal::new("bridge", roles::BRIDGE),
                Principal::new("agent", roles::AGENT).owner("bob"),
                Principal::new("merge", roles::MERGE_ACTOR),
                Principal::new("runner", roles::RUNNER),
            ],
            rules: standard_rules(DEFAULT_SPACE),
            ..Config::default()
        };
        for repository in [SHOP, PRICING] {
            github.add_repository(repository);
            github.allow(repository, "mona", Role::Triage);
        }
        Setup {
            kernel: Kernel::in_memory(config).unwrap(),
            github,
        }
    }

    pub fn handle(&self, name: &str) -> Handle {
        self.kernel.handle(name).unwrap()
    }

    pub fn config(&self) -> BridgeConfig {
        BridgeConfig {
            repositories: vec![
                Repository::new(SHOP, "shop").unwrap(),
                Repository::new(PRICING, "pricing").unwrap(),
            ],
            api: self.github.url().into(),
            poll: Duration::from_millis(50),
            ..BridgeConfig::default()
        }
    }

    pub fn bridge(&self) -> Bridge<Handle> {
        self.bridge_with(self.handle("bridge"), self.config())
    }

    pub fn bridge_with<S: Space>(&self, space: S, config: BridgeConfig) -> Bridge<S> {
        Bridge::new(space, verifier(), self.github.token(), config).unwrap()
    }

    /// One pass of a bridge that has just started, in which nothing goes wrong.
    pub async fn pass(&self) -> Pass {
        let pass = self.bridge().once().await.unwrap();
        assert_eq!(pass.failures, Vec::<String>::new());
        pass
    }

    // --- GitHub ---

    /// An issue by mona, labelled by her.
    pub fn labelled(&self, label: &str) -> u64 {
        let n = self
            .github
            .open_issue(SHOP, "mona", "Discounts", "Members pay less.");
        self.github.label(SHOP, n, "mona", label);
        n
    }

    pub fn relabel(&self, n: u64, label: &str) {
        self.github.unlabel(SHOP, n, "mona", label);
        self.github.label(SHOP, n, "mona", label);
    }

    pub fn issue(&self, n: u64) -> FakeIssue {
        self.github.issue(SHOP, n)
    }

    /// The comments of the bridge that begin with this mark.
    pub fn comments(&self, n: u64, mark: &str) -> Vec<String> {
        let start = format!("<!-- mas:{mark} ");
        let comments = self.issue(n).comments.into_iter();
        let own = comments.filter(|c| c.author == ACCOUNT && c.body.starts_with(&start));
        own.map(|c| c.body).collect()
    }

    /// How often the bridge has written a comment, and how often it has changed one.
    pub fn writes(&self) -> (usize, usize) {
        let requests = self.github.requests();
        let count = |method: &str| {
            let of = |r: &&FakeRequest| r.method == method && r.path.contains("/comments");
            requests.iter().filter(of).count()
        };
        (count("POST"), count("PATCH"))
    }

    // --- the space ---

    /// Everything is there that tickets need to be started.
    pub async fn declare(&self) {
        self.declare_realms().await;
        self.publish_policies().await;
    }

    pub async fn declare_realms(&self) {
        for (owner, realm, _) in OWNERS {
            let realm = Realm {
                realm: realm.into(),
                owner: owner.into(),
                repo_url: RepoUrl::new(format!("/srv/{realm}.git")).unwrap(),
                branch: BranchName::new("main").unwrap(),
                test_dir: RepoDir::new("tests").unwrap(),
                framework: "python-unittest".into(),
                provides: vec![],
                go: GoSettings::default(),
            };
            self.put_as(owner, &realm).await;
        }
    }

    pub async fn publish_policies(&self) {
        for (owner, realm, seed) in OWNERS {
            let line = RequireLine {
                phase: Phase::Green,
                oracle: vec![OracleClass::PreExisting],
                subject: SubjectSelector::Candidate,
                fixture_old_path: None,
                expect: TestResult::Passed,
                min_runs: 1,
                applies_to: Some(vec![TaskRole::Code]),
                kit: None,
            };
            let policy = mas_trust::Policy {
                audience: Audience::new("hub"),
                realm: realm.into(),
                version: 1,
                signers: Default::default(),
                require: vec![line],
                non_vacuity: Default::default(),
                independence: Default::default(),
                patch_from: vec![owner.into()],
                forbid_paths: vec![],
                human_approval: Default::default(),
            };
            let policy = Policy::sign(&policy, &KeyPair::from_seed([seed; 32]));
            self.put_as(owner, &policy.unwrap()).await;
        }
    }

    /// Puts out the task for the present role of a job.
    pub async fn task_for(&self, job: &Job) -> Typed<Task> {
        self.put(&job.task(1, TaskBrief::default(), None)).await
    }

    /// Somebody begins with a task, or with a patch, and has it from then on.
    pub async fn claim<T: Kind>(&self, who: &str, tuple: &Typed<T>) -> Claimed {
        let (this, lease) = (tuple.this(), Duration::from_secs(60));
        let claimed = self.handle(who).claim(&this, lease, NOW).await;
        claimed.unwrap().expect("nobody has it")
    }

    /// The patch for a task takes the place of the task.
    pub async fn hand_in(&self, claimed: &Claimed) -> Typed<Patch> {
        let task = Typed::<Task>::try_from(claimed.tuple.clone()).unwrap().item;
        let diff = Digest::of_bytes(task.key());
        let statement = Statement::new(mas_trust::Patch {
            realm: task.realm.clone(),
            base: commit('b').to_string(),
            diff: diff.clone(),
            task: task.key(),
            author: "bob".into(),
        });
        let patch = Patch {
            task: task.key(),
            realm: task.realm,
            contract: task.contract,
            target: task.target,
            author: "bob".into(),
            role: task.role,
            round: task.round,
            base: commit('b'),
            diff,
            envelope: sign_statement(&statement.unwrap(), &KeyPair::from_seed([9; 32])).unwrap(),
            summary: String::new(),
            touched: vec![],
        };
        let step = Step::new().consume(claimed.id(), claimed.fence);
        let step = step.out_kind(DEFAULT_SPACE, &patch).unwrap();
        let done = self.handle("agent").step(&step, NOW).await.unwrap();
        done.unwrap().outs.remove(0).tuple.try_into().unwrap()
    }

    /// The merge actor has a patch tested.
    pub async fn ask(&self, patch: &Patch) -> Typed<VerifyRequest> {
        let request = VerifyRequest {
            contract: patch.contract.clone(),
            target: patch.target.clone(),
            realm: patch.realm.clone(),
            role: patch.role,
            phase: Phase::Regression,
            base: patch.base.clone(),
            subject: commit('c'),
            tests_from: patch.base.clone(),
            kit: KitSelector::PreExisting,
            fixture: None,
            obligation: None,
            runs: 1,
            policy: None,
        };
        self.put_as("merge", &request).await
    }

    /// Gives a lease back.
    pub async fn release(&self, who: &str, claimed: &Claimed) {
        let given_back = self.handle(who);
        let given_back = given_back.release(claimed.id(), claimed.fence, "later");
        given_back.await.unwrap();
    }

    /// Raises a problem without the key that keeps others from doing so, as merge actors do.
    pub async fn raise(&self, who: &str, problem: &Problem) {
        let step = Step::new().out(problem.to_tuple(DEFAULT_SPACE).unwrap());
        let done = self.handle(who).step(&step, NOW).await.unwrap();
        assert!(done.is_some());
    }

    /// An owner closes a problem.
    pub async fn close(&self, problem: &Typed<Problem>) {
        let closed = Problem {
            state: IssueState::Closed,
            ..problem.item.clone()
        };
        let done = transition(&self.handle("ann"), problem, &closed, NOW).await;
        assert!(done.unwrap().is_some());
    }

    pub async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let flow = self.handle("flow");
        let found = scan_kind(&flow, &T::template(), 100).await;
        found.unwrap().items
    }

    pub async fn ticket(&self, id: &str) -> Typed<Ticket> {
        let mut all = self.all::<Ticket>().await;
        all.retain(|t| t.ticket == id);
        assert_eq!(all.len(), 1, "{id}");
        all.remove(0)
    }

    /// Ids and states of all tickets.
    pub async fn tickets(&self) -> Vec<(String, TicketState)> {
        let all = self.all::<Ticket>().await.into_iter();
        let mut all: Vec<_> = all.map(|t| (t.ticket.clone(), t.state)).collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    /// Puts something out as the flow.
    pub async fn put<T: Kind>(&self, item: &T) -> Typed<T> {
        self.put_as("flow", item).await
    }

    pub async fn put_as<T: Kind>(&self, who: &str, item: &T) -> Typed<T> {
        let out = out_kind(&self.handle(who), DEFAULT_SPACE, item).await;
        let out = out.unwrap();
        assert!(out.created);
        out.tuple.try_into().unwrap()
    }

    pub async fn replace<T: Kind>(&self, old: &Typed<T>, new: &T) -> Typed<T> {
        let commit = transition(&self.handle("flow"), old, new, NOW).await;
        let mut commit = commit.unwrap().expect("nobody else has changed it");
        commit.outs.remove(0).tuple.try_into().unwrap()
    }

    pub async fn set(&self, ticket: &str, state: TicketState) {
        let old = self.ticket(ticket).await;
        self.replace(&old, &old.with_state(state)).await;
    }

    pub async fn take<T: Kind>(&self, who: &str, tuple: &Typed<T>) {
        let step = Step::new().take(tuple.this());
        let taken = self.handle(who).step(&step, NOW).await.unwrap();
        assert!(taken.is_some());
    }
}

pub fn commit(c: char) -> CommitId {
    CommitId::new(c.to_string().repeat(40)).unwrap()
}

pub fn job(ticket: &str, number: &str, title: &str, state: JobState) -> Job {
    let is_done = state == JobState::Done;
    Job {
        ticket: ticket.into(),
        job: number.into(),
        realm: "shop".into(),
        state,
        wants: Wants::Code,
        role: TaskRole::Test,
        depth: 0,
        title: title.into(),
        description: String::new(),
        found_by: None,
        needs: vec![],
        result: is_done.then(|| JobResult {
            summary: "All is well.".into(),
            commit: Some(commit('a')),
        }),
        why: (state == JobState::Failed).then(|| "The unit is not known.".into()),
    }
}

pub fn problem(key: &str, text: &str) -> Problem {
    Problem {
        key: key.into(),
        state: IssueState::Open,
        text: text.into(),
    }
}

pub fn follow_up(ticket: &str, number: u32, title: &str) -> FollowUp {
    FollowUp {
        ticket: ticket.into(),
        realm: "pricing".into(),
        number,
        state: FollowUpState::Wanted,
        title: title.into(),
        body: "Prices are rounded twice.".into(),
        url: None,
    }
}

/// What a [`Meddler`] does at a step, once.
pub enum Trouble {
    /// The space cannot be reached, and nothing happens.
    Lost,
    /// Somebody else is faster.
    After(Box<dyn FnOnce() -> futures_util::future::BoxFuture<'static, ()> + Send>),
}

/// A space in which something happens right before the next step.
pub struct Meddler {
    pub space: Handle,
    pub trouble: Mutex<Option<Trouble>>,
}

impl Meddler {
    pub fn new(space: Handle, trouble: Trouble) -> Meddler {
        Meddler {
            space,
            trouble: Mutex::new(Some(trouble)),
        }
    }
}

#[async_trait]
impl Space for Meddler {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.space.out(tuple, opts).await
    }
    async fn rd(&self, template: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.space.rd(template, timeout).await
    }
    async fn scan(&self, template: &Template, limit: usize) -> Result<Snapshot> {
        self.space.scan(template, limit).await
    }
    async fn events(
        &self,
        template: &Template,
        from_rev: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        self.space.events(template, from_rev, max, timeout).await
    }
    async fn claim(
        &self,
        template: &Template,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<Option<Claimed>> {
        self.space.claim(template, ttl, timeout).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.space.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.space.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.space.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        let trouble = self.trouble.lock().unwrap().take();
        match trouble {
            None => {}
            Some(Trouble::Lost) => return Err(SpaceError::unavailable("simulated")),
            Some(Trouble::After(act)) => act().await,
        }
        self.space.step(step, timeout).await
    }
}
