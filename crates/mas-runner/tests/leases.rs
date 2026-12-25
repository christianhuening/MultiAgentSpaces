//! Requests that cannot be carried out, lost leases and cancellation.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::Setup;
use mas_core::*;
use mas_demo::{names, PROVIDER};
use mas_kernel::{Handle, ManualClock};
use mas_runner::{Outcome, Processed, Runner, RunnerConfig, RunnerError};
use mas_trust::{
    Digest, KitManifest, OracleClass, Revocation, Role, TestResult, TrustPolicy, TrustedKey,
    Verifier,
};
use mas_vocab::kinds::{self, Evidence, Realm, TestKit, VerifyRequest};
use mas_vocab::{out_kind, BlobError, BlobStore, Kind, DEFAULT_SPACE};
use tokio_util::sync::CancellationToken;

async fn once(runner: &Runner) -> Option<Processed> {
    runner.run_once(&CancellationToken::new()).await.unwrap()
}

/// A request whose test creates `marker` and then takes its time.
async fn slow(s: &Setup) -> (VerifyRequest, std::path::PathBuf) {
    let marker = s.dir.path().join("running");
    let body = format!(
        "import time, unittest
class T(unittest.TestCase):
    def test_slow(self):
        open({:?}, 'w').close()
        time.sleep(2)
",
        marker.to_str().unwrap()
    );
    (s.with_tests(&[("tests/test_x.py", &body)]).await, marker)
}

/// Waits until a request has its turn again.
async fn once_there_is_one(runner: &Runner) -> Processed {
    loop {
        if let Some(done) = once(runner).await {
            return done;
        }
    }
}

async fn appears(path: &std::path::Path) {
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn unacceptable_kits_are_refused_without_blocking_others() {
    let s = Setup::new().await;
    let expanded = s.expanded().await;
    let good = s.world.kits().v2.clone();
    let blobs = s.world.blobs();
    let alice = s.world.key(&names::owner("alice")).unwrap();
    let bob = s.world.key(&names::owner("bob")).unwrap();
    let manifest = |name: &str, realm: &str| KitManifest {
        name: name.into(),
        role: "new-shape".into(),
        oracle: OracleClass::Provider,
        realm: Some(realm.into()),
        framework: "python-unittest".into(),
        test_dir: "tests".into(),
        tree_digest: good.tree.clone(),
        declared_tests: Vec::new(),
        network: "none".into(),
    };
    let other = s.world.kits().v1.archive.clone();
    let garbage = blobs.put(b"not an archive").await.unwrap();
    let nowhere = Digest::of_bytes("nowhere");
    let archive = &good.archive;
    let independent = KitManifest {
        oracle: OracleClass::Independent,
        realm: None,
        ..manifest("independent", PROVIDER)
    };
    let kits = [
        (
            manifest("other-tree", PROVIDER),
            "alice",
            alice,
            &other,
            "tree digest",
        ),
        (
            manifest("garbage", PROVIDER),
            "alice",
            alice,
            &garbage,
            "archive",
        ),
        (
            manifest("missing", PROVIDER),
            "alice",
            alice,
            &nowhere,
            "not found",
        ),
        (
            manifest("no-authority", PROVIDER),
            "bob",
            bob,
            archive,
            "signature",
        ),
        (
            manifest("no-provider", "b"),
            "bob",
            bob,
            archive,
            "does not provide",
        ),
        (independent, "bob", bob, archive, "not a provider kit"),
    ];
    let mut config = s.config();
    config.retry_base = Duration::from_secs(60);
    let runner = s.runner_with(Arc::new(s.handle(names::RUNNER)), config);
    let mut waiting = 0;
    for (manifest, author, key, archive, why) in kits {
        let realm = manifest.realm.clone().unwrap_or(PROVIDER.into());
        let kit = TestKit::sign(&manifest, &realm, author, archive.clone(), key).unwrap();
        let owner = s.handle(&names::owner(author));
        out_kind(&owner, DEFAULT_SPACE, &kit).await.unwrap();
        let id = s
            .ask(&s.kit_request(&kit.digest, &expanded, Some(mas_trust::OnOff::On)))
            .await;
        let Some(Processed {
            request,
            outcome: Outcome::Released { reason },
        }) = once(&runner).await
        else {
            panic!("{} was not refused", manifest.name);
        };
        assert_eq!(request, id);
        assert!(reason.contains(why), "{}: {reason}", manifest.name);
        waiting += 1;
        assert_eq!(s.requests().await.len(), waiting);
    }
    s.assert_nothing_signed().await;
    assert!(s.requests().await.iter().all(|r| r.envelope.attempt == 0));

    // All of them wait for their retry; a newer request does not have to.
    assert_eq!(once(&runner).await, None);
    let id = s
        .ask(&s.kit_request(&good.digest, &expanded, Some(mas_trust::OnOff::On)))
        .await;
    let done = once(&runner).await.unwrap();
    assert_eq!(done.request, id);
    assert!(matches!(done.outcome, Outcome::Evidence { .. }));
    // Nor does an older one that somebody else gave back.
    let one = s.requests().await[0].id();
    let fresh = s.runner();
    assert_eq!(once(&fresh).await.unwrap().request, one);
}

/// Every owner can write tuples about every realm and every kit. Those that are wrong neither
/// decide what is run nor keep the right ones from being used.
#[tokio::test]
async fn tuples_of_others_change_nothing() {
    let s = Setup::new().await;
    let bob = s.handle(&names::owner("bob"));
    let own = s.world.realm(PROVIDER).unwrap().tuple.clone();
    let moved = Realm {
        owner: "bob".into(),
        test_dir: "inventory_api".parse().unwrap(),
        ..own.clone()
    };
    // Beside the owner's, which has the key that `out_kind` would use.
    let moved = moved.to_tuple(DEFAULT_SPACE).unwrap();
    bob.out(moved, OutOpts::new()).await.unwrap();
    let nonsense = |kind: &str| Tuple::new(DEFAULT_SPACE, kind);
    let broken = nonsense(Realm::KIND).field("realm", PROVIDER);
    bob.out(broken, OutOpts::new()).await.unwrap();

    // One about a kit before its author's, and one after.
    let kits = s.all::<TestKit>().await;
    let good = kits
        .iter()
        .find(|k| k.digest == s.world.kits().v2.digest)
        .unwrap();
    let manifest = KitManifest {
        name: "again".into(),
        ..good
            .verify(s.world.verifier())
            .unwrap()
            .get::<KitManifest>()
            .unwrap()
            .clone()
    };
    let alice = names::owner("alice");
    let key = s.world.key(&alice).unwrap();
    let kit = TestKit::sign(&manifest, PROVIDER, "alice", good.archive.clone(), key).unwrap();
    let elsewhere = |what: &str| {
        let kit = TestKit {
            archive: Digest::of_bytes(what),
            ..kit.clone()
        };
        kit.to_tuple(DEFAULT_SPACE).unwrap()
    };
    bob.out(elsewhere("1"), OutOpts::new()).await.unwrap();
    let broken = nonsense(TestKit::KIND).field("digest", kit.digest.as_str());
    bob.out(broken, OutOpts::new()).await.unwrap();
    out_kind(&s.handle(&alice), DEFAULT_SPACE, &kit)
        .await
        .unwrap();
    bob.out(elsewhere("2"), OutOpts::new()).await.unwrap();

    let expanded = s.expanded().await;
    let regression = s.request(
        PROVIDER,
        &s.head(PROVIDER),
        mas_trust::Phase::Regression,
        None,
    );
    for request in [
        regression,
        s.kit_request(&kit.digest, &expanded, Some(mas_trust::OnOff::On)),
    ] {
        s.ask(&request).await;
        let done = once(&s.runner()).await.unwrap();
        let Outcome::Evidence { result, .. } = done.outcome else {
            panic!("{done:?}");
        };
        assert_eq!(result, TestResult::Passed);
    }
}

/// The `python3` of version managers finds the interpreter by the user's environment, which
/// tests do not get.
#[tokio::test]
async fn a_wrapper_around_python_is_not_passed_by() {
    use std::os::unix::fs::PermissionsExt;
    let s = Setup::new().await;
    let real = mas_runner::interpreter(std::path::Path::new("python3")).unwrap();
    let wrapper = s.dir.path().join("confined-python");
    let started = s.dir.path().join("started");
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
        started.display(),
        real.display()
    );
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, PermissionsExt::from_mode(0o755)).unwrap();
    let mut config = s.config();
    config.python = wrapper;
    let runner = s.runner_with(Arc::new(s.handle(names::RUNNER)), config);
    let head = s.head(PROVIDER);
    let request = s.request(PROVIDER, &head, mas_trust::Phase::Regression, None);
    assert_eq!(
        s.verify_with(&runner, &request).await.result(),
        TestResult::Passed
    );
    let started = std::fs::read_to_string(started).unwrap();
    assert!(started.contains("python_unittest.py run"), "{started}");
}

#[tokio::test]
async fn infrastructure_errors_release_and_are_retried() {
    let s = Setup::new().await;
    let request = s.request(
        PROVIDER,
        &s.head(PROVIDER),
        mas_trust::Phase::Regression,
        None,
    );
    let id = s.ask(&request).await;
    let runner = s.runner();
    let repo = s.world.work_dir().join("repos/a.git");
    let away = s.world.work_dir().join("away");
    std::fs::rename(&repo, &away).unwrap();
    let done = once(&runner).await.unwrap();
    assert!(matches!(done.outcome, Outcome::Released { .. }), "{done:?}");
    s.assert_nothing_signed().await;
    std::fs::rename(&away, &repo).unwrap();
    // Not at once, but later.
    assert_eq!(once(&runner).await, None);
    let done = once_there_is_one(&runner).await;
    assert_eq!(done.request, id);
    assert!(matches!(
        done.outcome,
        Outcome::Evidence {
            result: TestResult::Passed,
            ..
        }
    ));
}

/// Blobs of which some are not answered for, like a server behind a VPN that is off.
struct Silent {
    blobs: Arc<dyn BlobStore>,
    about: Vec<Digest>,
}

#[async_trait]
impl BlobStore for Silent {
    async fn put(&self, bytes: &[u8]) -> std::result::Result<Digest, BlobError> {
        self.blobs.put(bytes).await
    }
    async fn get(&self, digest: &Digest) -> std::result::Result<Vec<u8>, BlobError> {
        if self.about.contains(digest) {
            std::future::pending::<()>().await;
        }
        self.blobs.get(digest).await
    }
    async fn contains(&self, digest: &Digest) -> std::result::Result<bool, BlobError> {
        self.blobs.contains(digest).await
    }
}

/// Each try of such a request takes as long as there is for preparing a run. Two of them are enough to
/// keep a runner busy all the time.
#[tokio::test]
async fn requests_that_hang_delay_others_by_one_try() {
    let s = Setup::new().await;
    let expanded = s.expanded().await;
    let good = &s.world.kits().v2;
    let alice = s.handle(&names::owner("alice"));
    let key = s.world.key(&names::owner("alice")).unwrap();
    let about = vec![Digest::of_bytes("silence")];
    let mut order = Vec::new();
    for name in ["one", "two"] {
        let manifest = KitManifest {
            name: name.into(),
            role: "new-shape".into(),
            oracle: OracleClass::Provider,
            realm: Some(PROVIDER.into()),
            framework: "python-unittest".into(),
            test_dir: "tests".into(),
            tree_digest: good.tree.clone(),
            declared_tests: Vec::new(),
            network: "none".into(),
        };
        let archive = about[0].clone();
        let kit = TestKit::sign(&manifest, PROVIDER, "alice", archive, key).unwrap();
        out_kind(&alice, DEFAULT_SPACE, &kit).await.unwrap();
        let request = s.kit_request(&kit.digest, &expanded, Some(mas_trust::OnOff::On));
        order.push(s.ask(&request).await);
    }
    for runs in [1, 2, 3] {
        let request = s.kit_request(&good.digest, &expanded, Some(mas_trust::OnOff::On));
        order.push(s.ask(&VerifyRequest { runs, ..request }).await);
    }
    let mut config = s.config();
    config.prepare_timeout = Duration::from_secs(3);
    // Much shorter than a try.
    (config.retry_base, config.retry_max) = (Duration::from_millis(1), Duration::from_millis(1));
    let blobs = Silent {
        blobs: s.world.blobs().clone(),
        about,
    };
    let runner = Runner::new(
        Arc::new(s.handle(names::RUNNER)),
        Arc::new(blobs),
        s.world.key(names::RUNNER).unwrap().clone(),
        s.world.verifier().clone(),
        config,
    )
    .unwrap();
    let mut done = Vec::new();
    for _ in &order {
        done.push(once(&runner).await.unwrap());
    }
    let ids: Vec<u64> = done.iter().map(|d| d.request).collect();
    assert_eq!(ids, order, "{done:?}");
    for done in &done[2..] {
        assert!(matches!(done.outcome, Outcome::Evidence { .. }), "{done:?}");
    }
    // Then it is their turn again, the older one's first.
    let next = once_there_is_one(&runner).await;
    assert_eq!(next.request, order[0]);
    assert!(matches!(next.outcome, Outcome::Released { .. }), "{next:?}");
}

#[tokio::test]
async fn tests_that_cannot_be_listed_and_missing_interpreters_are_no_evidence() {
    let s = Setup::new().await;
    let id = s
        .ask(
            &s.with_tests(&[("tests/test_x.py", "import os\nos._exit(0)\n")])
                .await,
        )
        .await;
    let done = once(&s.runner()).await.unwrap();
    assert_eq!(done.request, id);
    let Outcome::Released { reason } = done.outcome else {
        panic!("{done:?}");
    };
    assert!(reason.contains("cannot be listed"), "{reason}");

    let broken = |python: &str| {
        let mut config = s.config();
        config.python = python.into();
        config
    };
    let done = once(&s.runner_with(Arc::new(s.handle(names::RUNNER)), broken("/bin/false")))
        .await
        .unwrap();
    let Outcome::Released { reason } = done.outcome else {
        panic!("{done:?}");
    };
    assert!(reason.contains("did not start"), "{reason}");
    s.assert_nothing_signed().await;

    let new = |key: &str, config: RunnerConfig| {
        Runner::new(
            Arc::new(s.handle(names::RUNNER)),
            s.world.blobs().clone(),
            s.world.key(key).unwrap().clone(),
            s.world.verifier().clone(),
            config,
        )
        .err()
    };
    assert!(matches!(
        new(names::RUNNER, broken("no-such-python")),
        Some(RunnerError::NoPython(_))
    ));
    assert!(matches!(
        new(&names::owner("alice"), s.config()),
        Some(RunnerError::NotARunnerKey(_))
    ));
}

/// A connection with faults.
struct Faulty {
    inner: Handle,
    /// Says that every renewal worked without doing any.
    deaf: bool,
    /// Steps still to be carried out without an answer.
    swallow: AtomicUsize,
    /// Nothing gets through.
    cut: AtomicBool,
    /// Whether to cut the connection after the next claim.
    cut_after_claim: AtomicBool,
}

impl Faulty {
    fn new(inner: Handle, deaf: bool, swallow: usize) -> Arc<Self> {
        Arc::new(Faulty {
            inner,
            deaf,
            swallow: swallow.into(),
            cut: false.into(),
            cut_after_claim: false.into(),
        })
    }

    fn check(&self) -> Result<()> {
        match self.cut.load(SeqCst) {
            true => Err(SpaceError::unavailable("nobody answers")),
            false => Ok(()),
        }
    }
}

#[async_trait]
impl Space for Faulty {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.check()?;
        self.inner.out(tuple, opts).await
    }
    async fn rd(&self, t: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.check()?;
        self.inner.rd(t, timeout).await
    }
    async fn scan(&self, t: &Template, limit: usize) -> Result<Snapshot> {
        self.check()?;
        self.inner.scan(t, limit).await
    }
    async fn events(&self, t: &Template, from: u64, n: usize, d: Duration) -> Result<EventBatch> {
        self.check()?;
        self.inner.events(t, from, n, d).await
    }
    async fn claim(&self, t: &Template, ttl: Duration, d: Duration) -> Result<Option<Claimed>> {
        self.check()?;
        let claimed = self.inner.claim(t, ttl, d).await?;
        if claimed.is_some() && self.cut_after_claim.swap(false, SeqCst) {
            self.cut.store(true, SeqCst);
        }
        Ok(claimed)
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.check()?;
        if !self.deaf {
            return self.inner.renew(id, fence, ttl).await;
        }
        Ok(Lease {
            holder: names::RUNNER.into(),
            expires_at: Timestamp(0),
            fence,
        })
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.check()?;
        self.inner.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.check()?;
        self.inner.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        self.check()?;
        let answer = self.inner.step(step, timeout).await;
        let less = |n: usize| n.checked_sub(1);
        match self.swallow.fetch_update(SeqCst, SeqCst, less) {
            Ok(_) => Err(SpaceError::unavailable("the answer was lost")),
            Err(_) => answer,
        }
    }
}

#[tokio::test]
async fn a_result_under_an_expired_lease_is_discarded() {
    let s = Setup::new().await;
    let (request, _) = slow(&s).await;
    s.ask(&request).await;
    let mut config = s.config();
    config.lease = Duration::from_millis(900);
    let runner = s.runner_with(
        Faulty::new(s.handle(names::RUNNER), true, 0),
        config.clone(),
    );
    let done = once(&runner).await.unwrap();
    assert_eq!(done.outcome, Outcome::LeaseLost);
    s.assert_nothing_signed().await;
    assert_eq!(s.requests().await[0].envelope.attempt, 1);

    // With renewals, the same lease time is enough.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let runner = s.runner_with(Arc::new(s.handle(names::RUNNER)), config);
    let done = once(&runner).await.unwrap();
    assert!(matches!(done.outcome, Outcome::Evidence { .. }), "{done:?}");
    // The evidence says it was the second attempt.
    let evidence = s.all::<Evidence>().await;
    let verified = evidence[0].verify(s.world.verifier()).unwrap();
    let run = verified.get::<mas_trust::TestExecution>().unwrap();
    assert_eq!(run.discharges.as_ref().unwrap().attempt, 2);
}

#[tokio::test]
async fn losing_the_lease_stops_the_tests() {
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let s = Setup::with_clock(clock.clone()).await;
    let (request, marker) = slow(&s).await;
    s.ask(&request).await;
    let mut config = s.config();
    config.lease = Duration::from_millis(600);
    let runner = s.runner_with(Arc::new(s.handle(names::RUNNER)), config);
    let lose = async {
        appears(&marker).await;
        clock.advance(Duration::from_secs(5));
        s.kernel.tick().await.unwrap();
    };
    let (done, ()) = tokio::join!(once(&runner), lose);
    assert_eq!(done.unwrap().outcome, Outcome::LeaseLost);
    s.assert_nothing_signed().await;
    let left = std::fs::read_dir(s.dir.path().join("work")).unwrap();
    assert_eq!(left.count(), 0);
}

/// Leases stand still while the hub is down, as they do here with a clock that is moved by
/// hand. So the runner still holds the request afterwards, and the outage must not cost an
/// attempt: after a few of them the space would give the request up.
#[tokio::test]
async fn an_outage_longer_than_the_lease_costs_no_attempt() {
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    let s = Setup::with_clock(clock).await;
    let (request, marker) = slow(&s).await;
    let mut config = s.config();
    config.lease = Duration::from_millis(300);
    // The tests take two seconds per run. The first outage is over before that, the second
    // is not.
    for (runs, seconds) in [(1, 1), (2, 5)] {
        let _ = std::fs::remove_file(&marker);
        let request = VerifyRequest {
            runs,
            ..request.clone()
        };
        s.ask(&request).await;
        let space = Faulty::new(s.handle(names::RUNNER), false, 0);
        let runner = s.runner_with(space.clone(), config.clone());
        let cut = async {
            appears(&marker).await;
            space.cut.store(true, SeqCst);
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            space.cut.store(false, SeqCst);
        };
        let (done, ()) = tokio::join!(once(&runner), cut);
        let done = done.unwrap();
        assert!(matches!(done.outcome, Outcome::Evidence { .. }), "{done:?}");
    }

    // Before they begin, so that the request is given back.
    s.ask(&VerifyRequest { runs: 3, ..request }).await;
    let space = Faulty::new(s.handle(names::RUNNER), false, 0);
    space.cut_after_claim.store(true, SeqCst);
    let runner = s.runner_with(space.clone(), config);
    let repair = async {
        tokio::time::sleep(Duration::from_millis(900)).await;
        space.cut.store(false, SeqCst);
    };
    let (done, ()) = tokio::join!(once(&runner), repair);
    let done = done.unwrap();
    assert!(matches!(done.outcome, Outcome::Released { .. }), "{done:?}");
    let request = &s.requests().await[0];
    assert!(request.envelope.lease.is_none());
    assert_eq!(request.envelope.attempt, 0);
}

#[tokio::test]
async fn cancelling_releases_the_request_at_once() {
    let s = Setup::new().await;
    let (request, marker) = slow(&s).await;
    s.ask(&request).await;
    let runner = s.runner();
    let cancel = CancellationToken::new();
    let stop = async {
        appears(&marker).await;
        cancel.cancel();
        std::time::Instant::now()
    };
    let (done, at) = tokio::join!(runner.run(&cancel), stop);
    done.unwrap();
    assert!(at.elapsed() < Duration::from_millis(1500));
    s.assert_nothing_signed().await;
    let request = &s.requests().await[0];
    assert!(request.envelope.lease.is_none());
    assert_eq!(request.envelope.attempt, 0);
}

#[tokio::test]
async fn the_loop_serves_every_realm_and_stops_while_waiting() {
    let s = Setup::new().await;
    for realm in ["a", "b", "c", "d"] {
        let provider = s.head(PROVIDER);
        let fixture = (realm != PROVIDER).then_some((&provider, mas_trust::OnOff::On));
        let request = s.request(realm, &s.head(realm), mas_trust::Phase::Regression, fixture);
        s.ask(&request).await;
    }
    let mut config = s.config();
    config.claim_wait = Duration::from_secs(60);
    let runner = Arc::new(s.runner_with(Arc::new(s.handle(names::RUNNER)), config));
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let (runner, cancel) = (runner.clone(), cancel.clone());
        async move { runner.run(&cancel).await }
    });
    let mut evidence = Vec::new();
    while evidence.len() < 4 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        evidence = s.all::<Evidence>().await;
    }
    assert!(evidence.iter().all(|e| e.result == TestResult::Passed));
    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(1), task).await;
    stopped.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn a_runner_without_permission_gives_up() {
    let s = Setup::new().await;
    let runner = s.runner_with(Arc::new(s.handle(names::FLOW)), s.config());
    let error = runner.run(&CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, SpaceError::Denied { .. }));
}

#[tokio::test]
async fn a_completion_without_an_answer_is_repeated_and_counts_once() {
    let s = Setup::new().await;
    let request = s.request(
        PROVIDER,
        &s.head(PROVIDER),
        mas_trust::Phase::Regression,
        None,
    );
    s.ask(&request).await;
    let mut config = s.config();
    config.lease = Duration::from_secs(3);
    let space = Faulty::new(s.handle(names::RUNNER), false, 2);
    let done = once(&s.runner_with(space.clone(), config.clone())).await;
    let evidence = s.all::<Evidence>().await;
    assert_eq!(evidence.len(), 1);
    let Some(Outcome::Evidence { statement, .. }) = done.map(|d| d.outcome) else {
        panic!("no evidence reported");
    };
    assert_eq!(statement, evidence[0].statement);
    assert!(s.requests().await.is_empty());
    assert_eq!(space.swallow.load(SeqCst), 0);

    // Stopped while no answer comes: it was published, and the runner cannot know.
    s.ask(&VerifyRequest { runs: 2, ..request }).await;
    let space = Faulty::new(s.handle(names::RUNNER), false, usize::MAX);
    let runner = s.runner_with(space, config);
    let cancel = CancellationToken::new();
    let stop = async {
        while s.all::<Evidence>().await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
    };
    let (done, ()) = tokio::join!(runner.run_once(&cancel), stop);
    assert_eq!(done.unwrap().unwrap().outcome, Outcome::LeaseLost);
    assert_eq!(s.all::<Evidence>().await.len(), 2);
    assert!(s.requests().await.is_empty());
}

fn own_key<'a>(s: &Setup, policy: &'a mut TrustPolicy) -> &'a mut TrustedKey {
    let id = s.world.key(names::RUNNER).unwrap().key_id();
    policy.keys.iter_mut().find(|k| k.key_id == id).unwrap()
}

fn revoke(s: &Setup, policy: &mut TrustPolicy, distrust_from_rev: u64) {
    policy.revoked.push(Revocation {
        key_id: s.world.key(names::RUNNER).unwrap().key_id(),
        distrust_from_rev,
    });
}

/// A runner that starts with this trust policy.
fn trusting(
    s: &Setup,
    edit: impl FnOnce(&mut TrustPolicy),
) -> std::result::Result<Runner, RunnerError> {
    Runner::new(
        Arc::new(s.handle(names::RUNNER)),
        s.world.blobs().clone(),
        s.world.key(names::RUNNER).unwrap().clone(),
        Verifier::new(
            s.world.root_public(),
            s.world.space_id(),
            &s.trust_policy(edit),
        )
        .unwrap(),
        s.config(),
    )
}

#[tokio::test]
async fn a_key_that_is_no_longer_accepted_signs_nothing() {
    let s = Setup::new().await;
    let now = chrono::Utc::now;
    let past = now() - Duration::from_secs(60);
    for refused in [
        trusting(&s, |p| own_key(&s, p).not_after = Some(past)),
        trusting(&s, |p| revoke(&s, p, 1)),
    ] {
        assert!(matches!(refused, Err(RunnerError::KeyNotAccepted { .. })));
    }

    // It expires during the run.
    let (request, _) = slow(&s).await;
    let id = s.ask(&request).await;
    let soon = now() + Duration::from_millis(1500);
    let runner = trusting(&s, |p| own_key(&s, p).not_after = Some(soon)).unwrap();
    let done = once(&runner).await.unwrap();
    let Outcome::Released { reason } = done.outcome else {
        panic!("{done:?}");
    };
    assert!(reason.contains("expired"), "{reason}");
    s.assert_nothing_signed().await;
    // From then on it leaves requests to others.
    let error = runner.run(&CancellationToken::new()).await.unwrap_err();
    assert!(error.to_string().contains("expired"), "{error}");
    let request = &s.requests().await[0];
    assert_eq!((request.id(), &request.envelope.lease), (id, &None));

    // Replaced or revoked by a newer trust policy, which the runner finds in the space.
    let runner = s.runner();
    let admin = s.handle(names::ADMIN);
    let publish = |envelope: mas_trust::DsseEnvelope, version| {
        let policy = kinds::TrustPolicy { version, envelope };
        let admin = &admin;
        async move { out_kind(admin, DEFAULT_SPACE, &policy).await.unwrap() }
    };
    publish(s.trust_policy(|p| revoke(&s, p, 1)), 2).await;
    let error = runner.run(&CancellationToken::new()).await.unwrap_err();
    assert!(error.to_string().contains("revoked"), "{error}");
    let other = s.trust_policy(|p| {
        p.version = 3;
        own_key(&s, p).role = Role::Agent;
    });
    publish(other, 3).await;
    let error = runner.run(&CancellationToken::new()).await.unwrap_err();
    assert!(error.to_string().contains("not listed"), "{error}");
    s.assert_nothing_signed().await;
    assert_eq!(s.requests().await[0].id(), id);
}
