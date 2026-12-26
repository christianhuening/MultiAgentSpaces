#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::stream::{self, StreamExt};
use mas_core::{Result, *};
use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld, CONTRACT, PERSONS};
use mas_harness::{
    BillingPath, BoxStream, Brief, Caps, Harness, HarnessError, HarnessEvent, MockHarness,
};
use mas_kernel::{Handle, Kernel};
use mas_trust::{Digest, FixtureRef, TaskRole};
use mas_vocab::kinds::{Capacity, Job, JobState, OpenTo, Patch, Realm, Task, TaskBrief, Wants};
use mas_vocab::{
    obligation_key, out_kind, scan_kind, BlobError, BlobStore, CommitId, Git, Kind, TicketWork,
    Typed, DEFAULT_SPACE,
};
use mas_worker::{test_env, Worker, WorkerConfig};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

pub struct Setup {
    pub dir: TempDir,
    file: Option<TempDir>,
    pub world: DemoWorld,
    pub kernel: Kernel,
}

impl Setup {
    pub async fn new() -> Self {
        Self::with_kernel(Kernel::in_memory).await
    }

    /// With a kernel that can be shut down and opened again: see [`Self::reopen`].
    pub async fn on_disk() -> Self {
        let file = tempfile::tempdir().unwrap();
        let path = file.path().join("space.db");
        let mut setup = Self::with_kernel(|config| Kernel::open(&path, config)).await;
        setup.file = Some(file);
        setup
    }

    pub fn reopen(&mut self) {
        let path = self.file.as_ref().unwrap().path().join("space.db");
        self.kernel = Kernel::open(path, self.kernel.config().clone()).unwrap();
    }

    async fn with_kernel(open: impl FnOnce(mas_kernel::Config) -> Result<Kernel>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let world = DemoWorld::create(
            &repo_fixtures_dir(),
            &dir.path().join("world"),
            DemoOptions::default(),
        )
        .await
        .unwrap();
        let config = mas_kernel::Config {
            backoff_base_ms: 20,
            ..world.kernel_config()
        };
        let kernel = open(config).unwrap();
        world.seed(|p| kernel.handle(p)).await.unwrap();
        Setup {
            dir,
            file: None,
            world,
            kernel,
        }
    }

    pub fn handle(&self, name: &str) -> Handle {
        self.kernel.handle(name).unwrap()
    }

    pub fn blobs(&self) -> Arc<dyn BlobStore> {
        self.world.blobs().clone()
    }

    pub fn blob_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut dirs = vec![self.world.work_dir().join("blobs")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push(path);
                }
            }
        }
        files
    }

    fn root(&self, person: &str) -> PathBuf {
        self.dir.path().join("runs").join(person)
    }

    /// The run directories a person's workers have at present.
    pub fn runs(&self, person: &str) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(self.root(person)).unwrap();
        entries.map(|e| e.unwrap().path()).collect()
    }

    /// Processes working in one of those directories.
    #[cfg(target_os = "linux")]
    pub fn processes(&self, person: &str) -> Vec<u32> {
        let Ok(root) = std::fs::canonicalize(self.root(person)) else {
            return Vec::new();
        };
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let pid = e.file_name().to_str()?.parse().ok()?;
                let cwd = std::fs::read_link(e.path().join("cwd")).ok()?;
                cwd.starts_with(&root).then_some(pid)
            })
            .collect()
    }

    /// A configuration with the person's realm and short intervals.
    pub fn config(&self, person: &str, harness: MockHarness) -> WorkerConfig {
        let agent = names::agent(person);
        let realm = ["a", "b", "c", "d"][PERSONS.iter().position(|p| *p == person).unwrap()];
        WorkerConfig {
            poll_interval: Duration::from_millis(20),
            limit_default: Duration::from_secs(60),
            ..WorkerConfig::new(
                person,
                &agent,
                self.world.key(&agent).unwrap().clone(),
                [realm],
                self.root(person),
                Arc::new(harness),
            )
        }
    }

    pub fn worker(&self, person: &str, harness: MockHarness) -> Worker {
        self.worker_with(person, self.config(person, harness))
    }

    pub fn worker_with(&self, person: &str, config: WorkerConfig) -> Worker {
        self.worker_on(config, self.handle(&names::agent(person)))
    }

    pub fn worker_on(&self, config: WorkerConfig, space: impl Space + 'static) -> Worker {
        Worker::new(config, Arc::new(space), self.blobs()).unwrap()
    }

    pub async fn out(&self, item: &impl Kind) {
        let flow = self.handle(names::FLOW);
        let out = out_kind(&flow, DEFAULT_SPACE, item).await.unwrap();
        assert!(out.created);
    }

    pub async fn out_task(&self, realm: &str, open_to: OpenTo) -> Task {
        let task = self.task(realm, open_to);
        self.out(&task).await;
        task
    }

    /// The adapt task for a consumer, as the flow would write it.
    pub fn task(&self, realm: &str, open_to: OpenTo) -> Task {
        let provider = self.world.provider();
        Task {
            realm: realm.into(),
            contract: CONTRACT.into(),
            target: self.world.d1().into(),
            role: TaskRole::Adapt,
            round: 1,
            open_to,
            obligation: Some(obligation_key(CONTRACT, realm)),
            brief: TaskBrief {
                objective: "Read \"quantity\" instead of \"qty\".".into(),
                ..TaskBrief::default()
            },
            base_hint: None,
            fixture: Some(FixtureRef {
                realm: provider.tuple.realm.clone(),
                commit: provider.head.to_string(),
            }),
        }
    }

    /// Publishes the commit with the tests that are in a patch, as the merge actor does.
    pub async fn publish_tests(&self, tests: &Patch) -> CommitId {
        let mut realms = self.all::<Realm>().await;
        realms.retain(|r| r.realm == tests.realm);
        let url = &realms[0].repo_url;
        let diff = self.blobs().get(&tests.diff).await.unwrap();
        let what = TicketWork {
            ticket: &tests.contract,
            job: &tests.target,
            role: tests.role,
        };
        let git = Git::new();
        let built = git.build_for_ticket(url, &tests.realm, &tests.base, &diff, Timestamp(0), what);
        let built = built.await.unwrap();
        git.publish(&built).await.unwrap();
        built.commit
    }

    /// Lets a program edit a realm's repository, whoever may do that, and returns the commit.
    pub fn push(&self, realm: &str, program: &Path) -> String {
        let url = self.world.realm(realm).unwrap().tuple.repo_url.to_string();
        let copy = tempfile::tempdir_in(self.dir.path()).unwrap();
        let copy = copy.path().join("copy");
        git_ok(
            self.dir.path(),
            &["clone", "-q", &url, copy.to_str().unwrap()],
        );
        let edited = Command::new(program).current_dir(&copy).status().unwrap();
        assert!(edited.success());
        git_ok(&copy, &["add", "-A"]);
        let who = ["-c", "user.name=t", "-c", "user.email=t@t.invalid"];
        git_ok(
            &copy,
            &[&who[..], &["commit", "-q", "-m", "edited"]].concat(),
        );
        git_ok(&copy, &["push", "-q", "origin", "HEAD"]);
        git_ok(&copy, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    /// Like [`Self::push`], with a shell script.
    pub fn push_script(&self, realm: &str, script: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("edit");
        std::fs::write(&program, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&program, mode).unwrap();
        self.push(realm, &program)
    }

    /// The adapt task for a consumer whose provider serves the new version as well.
    pub async fn out_task_after_expand(&self, realm: &str) -> Task {
        let expanded = self.push("a", &self.world.agents().expand);
        let mut task = self.task(realm, OpenTo::Owner);
        if let Some(fixture) = &mut task.fixture {
            fixture.commit = expanded;
        }
        self.out(&task).await;
        task
    }

    pub async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let flow = self.handle(names::FLOW);
        let snapshot = scan_kind(&flow, &T::template(), 100).await.unwrap();
        assert!(snapshot.malformed.is_empty());
        snapshot.items
    }

    pub async fn capacity(&self, person: &str) -> Option<Typed<Capacity>> {
        let mut all = self.all::<Capacity>().await;
        all.retain(|c| c.person == person);
        assert!(all.len() <= 1);
        all.pop()
    }

    pub async fn events_of(&self, kind: EventKind, tuple_kind: &str) -> Vec<Event> {
        let log = self.kernel.log(0, 10_000).await.unwrap();
        log.iter()
            .flat_map(|record| record.events())
            .filter(|e| e.kind == kind && e.tuple.tuple.kind == tuple_kind)
            .collect()
    }

    /// The reasons given with tasks that were returned without counting an attempt.
    pub async fn release_reasons(&self) -> Vec<String> {
        self.reasons(EventKind::Released).await
    }

    /// The reasons given with attempts that count.
    pub async fn fail_reasons(&self) -> Vec<String> {
        self.reasons(EventKind::Failed).await
    }

    async fn reasons(&self, kind: EventKind) -> Vec<String> {
        let events = self.events_of(kind, "task").await;
        events.into_iter().map(|e| e.reason.unwrap()).collect()
    }

    /// Everything the realm's repository points at.
    pub async fn refs(&self, realm: &str) -> String {
        let url = self.world.realm(realm).unwrap().tuple.repo_url.to_string();
        git_ok(self.dir.path(), &["ls-remote", &url])
    }
}

pub const TICKET: &str = "acme.shop.12";

/// Asks for a function that the repository does not have.
pub const NEW_TEST: &str = "cat > tests/test_count.py <<'END'
import unittest

import _bootstrap  # noqa: F401
import inventory_api


class CountTest(unittest.TestCase):
    def test_counts_the_items(self):
        self.assertEqual(inventory_api.count(), len(inventory_api.list_items()))
END
";
/// And that function.
pub const NEW_CODE: &str = "cat >> inventory_api/__init__.py <<'END'


def count():
    return len(list_items())
END
";

/// A job of [`TICKET`].
pub fn ticket_job(realm: &str, job: &str, role: TaskRole) -> Job {
    let wants = match role {
        TaskRole::Answer => Wants::Answer,
        _ => Wants::Code,
    };
    Job {
        ticket: TICKET.into(),
        job: job.into(),
        realm: realm.into(),
        state: JobState::Open,
        wants,
        role,
        depth: 0,
        title: "Count the items".into(),
        description: String::new(),
        found_by: None,
        needs: Vec::new(),
        result: None,
        why: None,
    }
}

/// The task that the flow rules put out for it.
pub fn ticket_task(realm: &str, job: &str, role: TaskRole, base_hint: Option<CommitId>) -> Task {
    let brief = TaskBrief {
        objective: "Count the items.".into(),
        ..TaskBrief::default()
    };
    ticket_job(realm, job, role).task(1, brief, base_hint)
}

pub fn token() -> CancellationToken {
    CancellationToken::new()
}

fn with_fixture(mut harness: MockHarness) -> MockHarness {
    for (name, value) in test_env(TaskRole::Adapt) {
        harness = harness.env(name, value);
    }
    harness
}

pub fn command(program: &Path) -> MockHarness {
    with_fixture(MockHarness::command(program, [""; 0]))
}

pub fn shell(script: &str) -> MockHarness {
    with_fixture(MockHarness::command("/bin/sh", ["-c", script]))
}

pub fn git_ok(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?}: {stderr}");
    String::from_utf8(output.stdout).unwrap()
}

pub async fn until(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// What a [`Faulty`] space does with renewals.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Renewals {
    Work,
    /// They are lost, but the caller is told that all is well.
    Pretend,
    Refuse,
}

/// A space behind a bad connection. Lost answers belong to operations that took effect.
pub struct Faulty {
    inner: RwLock<Handle>,
    renewals: Renewals,
    /// Nothing arrives.
    pub down: AtomicBool,
    /// Nothing is answered.
    pub hangs: AtomicBool,
    /// Answers to this many steps with an idempotency key are lost.
    pub lose_steps: AtomicUsize,
    /// This many such steps are never answered.
    pub hang_steps: AtomicUsize,
    /// Answers to this many claims are lost.
    pub lose_claims: AtomicUsize,
    /// How long the answer to a claim takes, in milliseconds.
    pub claim_delay: AtomicU64,
    /// Successful claims, answered or not.
    pub claims: AtomicUsize,
    /// What another process with the same handle claims just before the next claim.
    pub rival: Mutex<Option<Template>>,
}

fn count_down(n: &AtomicUsize) -> bool {
    n.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

impl Faulty {
    pub fn new(inner: Handle, renewals: Renewals) -> Arc<Self> {
        Arc::new(Faulty {
            inner: RwLock::new(inner),
            renewals,
            down: AtomicBool::new(false),
            hangs: AtomicBool::new(false),
            lose_steps: AtomicUsize::new(0),
            hang_steps: AtomicUsize::new(0),
            lose_claims: AtomicUsize::new(0),
            claim_delay: AtomicU64::new(0),
            claims: AtomicUsize::new(0),
            rival: Mutex::new(None),
        })
    }

    /// Connects to a kernel that was opened again.
    pub fn reconnect(&self, inner: Handle) {
        *self.inner.write().unwrap() = inner;
    }

    async fn inner(&self) -> Result<Handle> {
        if self.hangs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(lost());
        }
        Ok(self.inner.read().unwrap().clone())
    }
}

fn lost() -> SpaceError {
    SpaceError::unavailable("the connection broke")
}

#[async_trait]
impl Space for Faulty {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.inner().await?.out(tuple, opts).await
    }
    async fn rd(&self, template: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.inner().await?.rd(template, timeout).await
    }
    async fn scan(&self, template: &Template, limit: usize) -> Result<Snapshot> {
        self.inner().await?.scan(template, limit).await
    }
    async fn events(
        &self,
        template: &Template,
        from_rev: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        self.inner()
            .await?
            .events(template, from_rev, max, timeout)
            .await
    }
    async fn claim(
        &self,
        template: &Template,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<Option<Claimed>> {
        let rival = self.rival.lock().unwrap().take();
        if let Some(rival) = rival {
            let first = self.inner().await?.claim(&rival, ttl, timeout).await?;
            assert!(first.is_some());
        }
        let claimed = self.inner().await?.claim(template, ttl, timeout).await?;
        if claimed.is_some() {
            self.claims.fetch_add(1, Ordering::SeqCst);
            if count_down(&self.lose_claims) {
                return Err(lost());
            }
            let delay = Duration::from_millis(self.claim_delay.load(Ordering::SeqCst));
            tokio::time::sleep(delay).await;
        }
        Ok(claimed)
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        match self.renewals {
            Renewals::Work => self.inner().await?.renew(id, fence, ttl).await,
            Renewals::Pretend => Ok(Lease {
                holder: String::new(),
                expires_at: Timestamp(i64::MAX),
                fence,
            }),
            Renewals::Refuse => Err(SpaceError::LeaseLost { id, fence }),
        }
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner().await?.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner().await?.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        let commit = self.inner().await?.step(step, timeout).await?;
        if step.idem.is_some() {
            if count_down(&self.hang_steps) {
                std::future::pending::<()>().await;
            }
            if count_down(&self.lose_steps) {
                return Err(lost());
            }
        }
        Ok(commit)
    }
}

/// A blob store that fails a number of times first.
pub struct FaultyBlobs {
    pub inner: Arc<dyn BlobStore>,
    pub failures: AtomicUsize,
}

#[async_trait]
impl BlobStore for FaultyBlobs {
    async fn put(&self, bytes: &[u8]) -> Result<Digest, BlobError> {
        if count_down(&self.failures) {
            return Err(BlobError::Remote("the connection broke".into()));
        }
        self.inner.put(bytes).await
    }
    async fn get(&self, digest: &Digest) -> Result<Vec<u8>, BlobError> {
        self.inner.get(digest).await
    }
    async fn contains(&self, digest: &Digest) -> Result<bool, BlobError> {
        self.inner.contains(digest).await
    }
}

/// An agent that cannot run programs.
pub struct Blind(pub MockHarness);

#[async_trait]
impl Harness for Blind {
    fn caps(&self) -> Caps {
        Caps {
            runs_programs: false,
            ..self.0.caps()
        }
    }
    async fn run(
        &self,
        brief: Brief,
        workspace: &Path,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, HarnessEvent>, HarnessError> {
        self.0.run(brief, workspace, cancel).await
    }
}

/// Reports usage, then works until it is cancelled, then reports the rest.
pub struct Endless;

#[async_trait]
impl Harness for Endless {
    fn caps(&self) -> Caps {
        MockHarness::from_fn(|_, _| Vec::new()).caps()
    }
    async fn run(
        &self,
        _: Brief,
        _: &Path,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, HarnessEvent>, HarnessError> {
        let usage = |input_tokens| HarnessEvent::Usage {
            input_tokens,
            output_tokens: 1,
            cost_usd: Some(0.5),
            billing_path: BillingPath::Mock,
        };
        let start = stream::iter([usage(10)]);
        let end = stream::once(async move { cancel.cancelled().await }).flat_map(move |()| {
            stream::iter([
                usage(5),
                HarnessEvent::Failed {
                    error: "cancelled".into(),
                },
            ])
        });
        Ok(start.chain(end).boxed())
    }
}
