//! What happens between the actor and the space: it is out of reach for longer than a lease
//! lasts, refuses the actor, or changes right before a decision.

mod common;

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use mas_core::{
    Claimed, Commit, EventBatch, EventKind, Lease, Op, OutOpts, OutResult, Result, Snapshot, Space,
    SpaceError, Step, Stored, Template, Tuple,
};
use mas_demo::{names, CONTRACT};
use mas_kernel::Handle;
use mas_merge::{MergeActor, MergeConfig, Outcome};
use mas_trust::TaskRole;
use mas_vocab::kinds::{Dependency, MergeIntent, Obligation, Patch};
use mas_vocab::{Kind, DEFAULT_SPACE as DEV};
use tokio_util::sync::CancellationToken;

/// What becomes of a call while the connection is cut.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Calls {
    Fail,
    /// They go on trying, as the HTTP client does for a while. Only renewals fail.
    TryAgain,
    Hang,
}

/// A connection that can be cut.
#[derive(Clone)]
struct Line {
    inner: Handle,
    cut: Arc<AtomicBool>,
    calls: Calls,
    /// Written by somebody else right before a decision reaches the space.
    intrusion: Arc<Mutex<Option<(Handle, Tuple)>>>,
}

impl Line {
    fn new(inner: Handle, calls: Calls) -> Self {
        Line {
            inner,
            cut: Arc::default(),
            calls,
            intrusion: Arc::default(),
        }
    }

    async fn space(&self) -> Result<&Handle> {
        while self.calls == Calls::TryAgain && self.cut.load(SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        match self.cut.load(SeqCst) {
            true if self.calls == Calls::Hang => std::future::pending().await,
            true => Err(SpaceError::unavailable("nobody answers")),
            false => Ok(&self.inner),
        }
    }
}

#[async_trait]
impl Space for Line {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.space().await?.out(tuple, opts).await
    }
    async fn rd(&self, t: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.space().await?.rd(t, timeout).await
    }
    async fn scan(&self, t: &Template, limit: usize) -> Result<Snapshot> {
        self.space().await?.scan(t, limit).await
    }
    async fn events(&self, t: &Template, from: u64, n: usize, d: Duration) -> Result<EventBatch> {
        self.space().await?.events(t, from, n, d).await
    }
    async fn claim(&self, t: &Template, ttl: Duration, d: Duration) -> Result<Option<Claimed>> {
        self.space().await?.claim(t, ttl, d).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        if self.calls == Calls::TryAgain && self.cut.load(SeqCst) {
            return Err(SpaceError::unavailable("nobody answers"));
        }
        self.space().await?.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.space().await?.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.space().await?.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        let decides = step
            .ops
            .iter()
            .any(|op| matches!(op, Op::Out { tuple, .. } if tuple.kind == MergeIntent::KIND));
        let intrusion = decides.then(|| self.intrusion.lock().unwrap().take());
        if let Some((who, tuple)) = intrusion.flatten() {
            who.out(tuple, OutOpts::new()).await?;
        }
        self.space().await?.step(step, timeout).await
    }
}

/// Leases stand still while the hub is down, as they do here with a clock that is moved by
/// hand. So the actor still holds the patch afterwards, and the outage must not cost an
/// attempt: after a few of them the space would give the patch up.
#[tokio::test]
async fn an_outage_longer_than_the_lease_costs_no_attempt() {
    let merged = |calls: Calls| async move {
        let (b, _clock) = Bench::manual().await;
        b.offer("bob", "b", "stock_report/x.py").await;
        let line = Line::new(b.handle("merge-b"), calls);
        let lease = Duration::from_millis(300);
        let actor = MergeActor::new(
            line.clone(),
            b.world.blobs().clone(),
            b.world.key("merge-b").unwrap().clone(),
            b.world.root_public(),
            MergeConfig {
                lease,
                poll: Duration::from_millis(50),
                retry_after: Duration::from_millis(50),
                ..b.config("b")
            },
        );
        let cancel = CancellationToken::new();
        let job = tokio::spawn({
            let cancel = cancel.clone();
            async move { actor.run(&cancel).await }
        });
        b.requested().await;
        line.cut.store(true, SeqCst);
        tokio::time::sleep(lease * 3).await;
        line.cut.store(false, SeqCst);

        let _runner = b.runner(truth);
        let recorded = async {
            while b.records("b").await.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let limit = Duration::from_secs(60);
        tokio::time::timeout(limit, recorded)
            .await
            .expect("a merge");
        let patches = Template::new(DEV, Patch::KIND).eq("realm", "b");
        let events = b.handle(names::ADMIN).events(&patches, 0, 100, NOW).await;
        let mut events = events.unwrap().events.into_iter();
        let taken = events.find(|e| e.kind == EventKind::Taken).unwrap();
        assert_eq!(taken.tuple.envelope.attempt, 0);
        cancel.cancel();
        job.await.unwrap().unwrap();
    };
    tokio::join!(merged(Calls::Fail), merged(Calls::TryAgain));
}

/// Whatever it is doing, and also if the space hangs instead of failing.
#[tokio::test]
async fn an_actor_can_be_stopped_during_an_outage() {
    let stopped = |calls: Calls, busy: bool| async move {
        let (b, _clock) = Bench::manual().await;
        let line = Line::new(b.handle("merge-b"), calls);
        let actor = MergeActor::new(
            line.clone(),
            b.world.blobs().clone(),
            b.world.key("merge-b").unwrap().clone(),
            b.world.root_public(),
            MergeConfig {
                reconcile_every: Duration::from_millis(100),
                ..b.config("b")
            },
        );
        if busy {
            b.offer("bob", "b", "stock_report/x.py").await;
        }
        let cancel = CancellationToken::new();
        let job = tokio::spawn({
            let cancel = cancel.clone();
            async move { actor.run(&cancel).await }
        });
        if busy {
            b.requested().await;
        }
        line.cut.store(true, SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
        let end = tokio::time::timeout(Duration::from_secs(8), job).await;
        end.unwrap().unwrap().unwrap();
    };
    tokio::join!(
        stopped(Calls::Fail, false),
        stopped(Calls::Fail, true),
        stopped(Calls::Hang, false),
        stopped(Calls::Hang, true),
    );
}

/// A consumer that turns up after the consumers were looked at and before the verdict.
#[tokio::test]
async fn a_dependency_declared_right_before_the_verdict_stops_it() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    for (person, realm) in [("bob", "b"), ("carol", "c"), ("dave", "d")] {
        b.offer(person, realm, "stock_report/x.py").await;
        b.expect_merge(realm).await;
    }
    // Realm d is nobody's consumer for the moment.
    let dave = b.handle(&names::owner("dave"));
    let gone = Step::new().take(Dependency::template().realm("d").into());
    dave.step(&gone, NOW).await.unwrap().unwrap();
    let flow = b.handle(names::FLOW);
    let gone = Step::new().take(Obligation::template().realm("d").into());
    flow.step(&gone, NOW).await.unwrap().unwrap();
    b.task("a", TaskRole::Contract, None).await;
    b.offer("alice", "a", "inventory_api/x.py").await;

    let line = Line::new(b.handle("merge-a"), Calls::Fail);
    let dependency = Dependency {
        realm: "d".into(),
        contract: CONTRACT.into(),
    };
    let tuple = dependency.to_tuple(DEV).unwrap();
    *line.intrusion.lock().unwrap() = Some((dave, tuple));
    let actor = MergeActor::new(
        line,
        b.world.blobs().clone(),
        b.world.key("merge-a").unwrap().clone(),
        b.world.root_public(),
        b.config("a"),
    );
    let before = b.head("a").await;
    let report = actor.process_one(NOW, &CancellationToken::new()).await;
    let Outcome::Deferred { why } = report.unwrap().unwrap().outcome else {
        panic!("not deferred");
    };
    assert!(why.contains("another realm has declared"), "{why}");
    assert_eq!(b.head("a").await, before);
    b.expect_merge("a").await;
}

/// Trying again does not help against a refusal, and people have to learn of it.
#[tokio::test]
async fn an_actor_the_space_refuses_ends() {
    let b = Bench::expanded().await;
    let actor = MergeActor::new(
        b.handle(names::RUNNER),
        b.world.blobs().clone(),
        b.world.key("merge-b").unwrap().clone(),
        b.world.root_public(),
        b.config("b"),
    );
    b.offer("bob", "b", "stock_report/x.py").await;
    let cancel = CancellationToken::new();
    let end = tokio::time::timeout(Duration::from_secs(10), actor.run(&cancel)).await;
    let error = end.expect("it ends by itself").unwrap_err();
    assert!(error.is_refused(), "{error}");
}
