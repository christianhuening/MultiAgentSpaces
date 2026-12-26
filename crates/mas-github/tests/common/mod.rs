//! A space, a simulated GitHub, and the flow and the owners played by hand.
#![allow(dead_code)]

use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use mas_core::{
    Claimed, Commit, EventBatch, Lease, OutOpts, OutResult, Principal, Result, Snapshot, Space,
    SpaceError, Step, Stored, Template, Tuple,
};
use mas_github::fake::{FakeGithub, FakeIssue, Role};
use mas_github::{Bridge, BridgeConfig, Pass, Repository};
use mas_kernel::{Config, Handle, Kernel};
use mas_trust::{
    sign_statement, Audience, KeyPair, Statement, TaskRole, TrustPolicy, TrustedKey, Verifier,
};
use mas_vocab::kinds::{
    FollowUp, FollowUpState, Job, JobResult, JobState, Ticket, TicketState, Wants,
};
use mas_vocab::{
    out_kind, roles, scan_kind, standard_rules, transition, CommitId, Kind, Typed, DEFAULT_SPACE,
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

/// Knows ann as owner of shop and carl as that of pricing.
fn verifier() -> Verifier {
    let root = KeyPair::from_seed([1; 32]);
    let key = |n, subject, realm: &str| {
        let public = KeyPair::from_seed([n; 32]).public();
        TrustedKey::new(public, mas_trust::Role::Owner, subject, &[realm])
    };
    let policy = TrustPolicy {
        audience: Audience::new("hub"),
        version: 1,
        trust_domain: "test".into(),
        keys: vec![key(2, "ann", "shop"), key(3, "carl", "pricing")],
        revoked: vec![],
    };
    let envelope = sign_statement(&Statement::new(policy).unwrap(), &root).unwrap();
    Verifier::new(root.public(), "hub", &envelope).unwrap()
}

impl Setup {
    /// Two repositories, in both of which mona may set labels.
    pub async fn new() -> Setup {
        Setup::with(FakeGithub::start(ACCOUNT).await.unwrap())
    }

    /// The token is that of an App.
    pub async fn app(account: &str) -> Setup {
        let github = FakeGithub::start(account).await.unwrap();
        github.is_app();
        Setup::with(github)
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

    // --- the space ---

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
