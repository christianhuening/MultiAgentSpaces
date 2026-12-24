//! Waiting, waking and fairness, through the async handle.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mas_core::*;
use mas_kernel::{check_database, Config, Handle, Kernel, Limits, Location, ManualClock};

const NOW: Duration = Duration::ZERO;
const LONG: Duration = Duration::from_secs(20);
const LEASE: Duration = Duration::from_secs(60);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn t(kind: &str) -> Template {
    Template::new("s", kind)
}

fn tuple(kind: &str) -> Tuple {
    Tuple::new("s", kind)
}

fn kernel() -> Kernel {
    Kernel::in_memory(Config::open("test")).unwrap()
}

/// A kernel whose time moves by hand.
fn manual() -> (Kernel, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(0));
    let config = Config {
        auto_tick: false,
        backoff_base_ms: 100,
        ..Config::open("test")
    };
    let k = Kernel::open_with_clock(&Location::Memory, config, clock.clone()).unwrap();
    (k, clock)
}

async fn out(h: &Handle, tuple: Tuple) -> u64 {
    h.out(tuple, OutOpts::new()).await.unwrap().tuple.id()
}

/// Starts an operation and gives it time to reach the kernel and wait there.
async fn waiting<T: Send + 'static>(
    f: impl std::future::Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let task = tokio::spawn(f);
    tokio::time::sleep(ms(30)).await;
    assert!(!task.is_finished(), "should be waiting");
    task
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contending_claimers_complete_each_tuple_once() {
    const CLAIMERS: usize = 16;
    const TUPLES: i64 = 200;
    let k = kernel();
    let mut tasks = vec![];
    for n in 0..CLAIMERS {
        let h = k.handle(&format!("w{n}")).unwrap();
        tasks.push(tokio::spawn(async move {
            let mut done = vec![];
            while let Some(c) = h.claim(&t("task"), LEASE, ms(500)).await.unwrap() {
                if done.len() % 7 == 3 && c.tuple.envelope.parents.is_empty() {
                    // Give some back once; somebody finishes them later.
                    let again = Step::new()
                        .guard(c.consume())
                        .out(TupleExpr::from(c.tuple.tuple.clone()));
                    h.step(&again, NOW).await.unwrap().unwrap();
                    done.push(None);
                    continue;
                }
                tokio::task::yield_now().await;
                let n = c.tuple.tuple.get_int("n").unwrap();
                let step = Step::new()
                    .guard(c.consume())
                    .out(tuple("done").field("n", n));
                h.step(&step, NOW).await.unwrap().unwrap();
                done.push(Some(n));
            }
            done
        }));
    }
    let h = k.handle("producer").unwrap();
    for n in 0..TUPLES {
        out(&h, tuple("task").field("n", n)).await;
    }
    let mut all = vec![];
    for task in tasks {
        all.extend(task.await.unwrap().into_iter().flatten());
    }
    assert_eq!(all.len(), TUPLES as usize);
    assert_eq!(all.iter().collect::<HashSet<_>>().len(), TUPLES as usize);
    let done = h.scan(&t("done"), usize::MAX).await.unwrap();
    assert_eq!(done.tuples.len(), TUPLES as usize);
    assert!(h.rd(&t("task"), NOW).await.unwrap().is_none());
    assert!(k.verify_replay().await.unwrap().is_ok());
}

/// The same with leases that run out while others compete: some workers are too slow,
/// and what they then try to commit must not count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contending_claimers_with_expiring_leases_complete_each_tuple_once() {
    const TUPLES: i64 = 80;
    let k = Kernel::in_memory(Config {
        backoff_base_ms: 1,
        backoff_max_ms: 2,
        default_max_attempts: u32::MAX,
        ..Config::open("test")
    })
    .unwrap();
    let h = k.handle("producer").unwrap();
    for n in 0..TUPLES {
        out(&h, tuple("task").field("n", n)).await;
    }
    let mut tasks = vec![];
    for n in 0..8 {
        let h = k.handle(&format!("w{n}")).unwrap();
        tasks.push(tokio::spawn(async move {
            let (mut done, mut lost) = (vec![], 0);
            while h.rd(&t("task"), NOW).await.unwrap().is_some() {
                let Some(c) = h.claim(&t("task"), ms(20), ms(20)).await.unwrap() else {
                    continue;
                };
                let n = c.tuple.tuple.get_int("n").unwrap();
                let too_slow = n % 3 == 0 && c.tuple.envelope.attempt < 2;
                if too_slow {
                    tokio::time::sleep(ms(25)).await;
                }
                let step = Step::new()
                    .guard(c.consume())
                    .out(tuple("done").field("n", n));
                match h.step(&step, NOW).await {
                    Ok(commit) => {
                        assert!(commit.is_some() && !too_slow);
                        done.push(n);
                    }
                    Err(e) => {
                        assert!(matches!(e, SpaceError::LeaseLost { .. }), "{e}");
                        lost += 1;
                    }
                }
            }
            (done, lost)
        }));
    }
    let (mut all, mut lost) = (vec![], 0);
    for task in tasks {
        let (done, l) = task.await.unwrap();
        all.extend(done);
        lost += l;
    }
    all.sort_unstable();
    assert_eq!(all, (0..TUPLES).collect::<Vec<_>>());
    let events = h.events(&t("task"), 0, usize::MAX, NOW).await.unwrap();
    let count = |kind| events.events.iter().filter(|e| e.kind == kind).count();
    assert_eq!(count(EventKind::Taken), TUPLES as usize);
    assert_eq!(count(EventKind::Expired), lost);
    assert!(lost >= 2 * 27, "every slow attempt was lost");
    let done = h.scan(&t("done"), usize::MAX).await.unwrap();
    assert_eq!(done.tuples.len(), TUPLES as usize);
    assert!(k.verify_replay().await.unwrap().is_ok());
}

#[tokio::test]
async fn concurrent_steps_with_one_key_commit_once() {
    let k = kernel();
    let step = Step::new().take(t("go")).out(tuple("done")).idem("k");
    let mut tasks = vec![];
    for _ in 0..3 {
        let (h, step) = (k.handle("a").unwrap(), step.clone());
        tasks.push(waiting(async move { h.step(&step, LONG).await }).await);
    }
    let h = k.handle("b").unwrap();
    out(&h, tuple("go")).await;
    // One of them for each, if the key did not hold them back.
    out(&h, tuple("go")).await;
    out(&h, tuple("go")).await;
    let mut commits = vec![];
    for task in tasks {
        commits.push(task.await.unwrap().unwrap().unwrap());
    }
    assert!(commits.iter().all(|c| *c == commits[0]));
    assert_eq!(h.scan(&t("done"), 10).await.unwrap().tuples.len(), 1);
    assert_eq!(h.scan(&t("go"), 10).await.unwrap().tuples.len(), 2);
}

#[tokio::test]
async fn a_waiting_step_that_becomes_too_expensive_fails() {
    let k = Kernel::in_memory(Config {
        limits: Limits {
            max_step_work: 200,
            ..Limits::default()
        },
        ..Config::open("test")
    })
    .unwrap();
    let h = k.handle("a").unwrap();
    out(&h, tuple("left").field("v", 1)).await;
    out(&h, tuple("right").field("v", 2)).await;
    let mut step = Step::new();
    for _ in 0..4 {
        step = step.take(t("m"));
    }
    let step = step
        .read(t("left").var("v", "x"))
        .read(t("right").var("v", "x"));
    let waiter = h.clone();
    let task = waiting(async move { waiter.step(&step, LONG).await }).await;
    for _ in 0..8 {
        out(&h, tuple("m")).await;
    }
    let result = task.await.unwrap();
    assert!(
        matches!(result, Err(SpaceError::Limit { .. })),
        "{result:?}"
    );
    assert_eq!(h.scan(&t("m"), 10).await.unwrap().tuples.len(), 8);
}

#[tokio::test]
async fn waiters_are_limited_per_principal() {
    let k = Kernel::in_memory(Config {
        limits: Limits {
            max_waiters_per_principal: 2,
            ..Limits::default()
        },
        ..Config::open("test")
    })
    .unwrap();
    let (a, b) = (k.handle("a").unwrap(), k.handle("b").unwrap());
    let wait = |h: &Handle| {
        let h = h.clone();
        waiting(async move { h.rd(&t("x"), LONG).await })
    };
    let first = wait(&a).await;
    let second = wait(&a).await;
    let refused = a.rd(&t("x"), LONG).await;
    assert!(matches!(refused, Err(SpaceError::Limit { .. })));
    assert_eq!(a.rd(&t("x"), NOW).await, Ok(None), "polling is not waiting");
    let other = wait(&b).await;

    // Callers that went away make room.
    first.abort();
    let _ = first.await;
    let third = wait(&a).await;
    out(&a, tuple("x")).await;
    for task in [second, third, other] {
        assert!(task.await.unwrap().unwrap().is_some());
    }
    // Those served no longer count.
    let take = Step::new().take(t("x"));
    a.step(&take, NOW).await.unwrap().unwrap();
    let (_fourth, _fifth) = (wait(&a).await, wait(&a).await);
}

#[tokio::test]
async fn rd_waits_and_times_out() {
    let k = kernel();
    let h = k.handle("a").unwrap();
    let started = Instant::now();
    assert_eq!(h.rd(&t("x"), ms(50)).await.unwrap(), None);
    assert!(started.elapsed() >= ms(50));

    let reader = h.clone();
    let task = waiting(async move { reader.rd(&t("x"), LONG).await }).await;
    let id = out(&h, tuple("x")).await;
    assert_eq!(task.await.unwrap().unwrap().unwrap().id(), id);
}

#[tokio::test]
async fn absent_step_proceeds_when_the_blocker_is_consumed() {
    let k = kernel();
    let h = k.handle("a").unwrap();
    out(&h, tuple("obligation").field("state", "open")).await;
    let step = Step::new()
        .absent(t("obligation").eq("state", "open"))
        .out(tuple("removal"));
    assert_eq!(h.step(&step, ms(20)).await.unwrap(), None);
    let waiter = h.clone();
    let task = waiting(async move { waiter.step(&step, LONG).await }).await;

    let c = h
        .claim(&t("obligation"), LEASE, NOW)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(ms(20)).await;
    assert!(!task.is_finished(), "a leased obligation is still open");
    let prove = Step::new()
        .guard(c.consume())
        .out(tuple("obligation").field("state", "proven"));
    let proven = h.step(&prove, NOW).await.unwrap().unwrap();
    let removal = task.await.unwrap().unwrap().unwrap();
    assert_eq!(removal.rev, proven.rev + 1);
}

#[tokio::test]
async fn claimers_are_served_in_order_of_arrival() {
    let k = kernel();
    let mut tasks = vec![];
    for n in 0..5 {
        let h = k.handle(&format!("w{n}")).unwrap();
        tasks.push(waiting(async move { h.claim(&t("x"), LEASE, LONG).await }).await);
    }
    let h = k.handle("a").unwrap();
    // All at once, so that they are not merely served one per wake-up.
    let mut step = Step::new();
    for _ in 0..5 {
        step = step.out(tuple("x"));
    }
    let first = h.step(&step, NOW).await.unwrap().unwrap().outs[0]
        .tuple
        .id();
    for (n, task) in tasks.into_iter().enumerate() {
        let c = task.await.unwrap().unwrap().unwrap();
        assert_eq!(c.id(), first + n as u64);
    }
}

#[tokio::test]
async fn a_waiter_can_satisfy_an_older_waiter() {
    let k = kernel();
    let (a, b, c) = (
        k.handle("a").unwrap(),
        k.handle("b").unwrap(),
        k.handle("c").unwrap(),
    );
    let last = waiting(async move { a.rd(&t("three"), LONG).await }).await;
    let relay = |h: Handle, from: &str, to: &str| {
        let step = Step::new().take(t(from)).out(tuple(to));
        async move { h.step(&step, LONG).await }
    };
    let second = waiting(relay(b, "two", "three")).await;
    let first = waiting(relay(c.clone(), "one", "two")).await;
    out(&c, tuple("one")).await;
    assert!(first.await.unwrap().unwrap().is_some());
    assert!(second.await.unwrap().unwrap().is_some());
    assert!(last.await.unwrap().unwrap().is_some());
}

#[tokio::test]
async fn timers_wake_waiters_under_virtual_time() {
    let (k, clock) = manual();
    let (a, b) = (k.handle("a").unwrap(), k.handle("b").unwrap());
    out(&a, tuple("x")).await;
    a.claim(&t("x"), ms(1_000), NOW).await.unwrap().unwrap();
    let task = waiting(async move { b.claim(&t("x"), LEASE, LONG).await }).await;
    clock.advance(ms(1_000));
    k.tick().await.unwrap();
    tokio::time::sleep(ms(20)).await;
    assert!(!task.is_finished(), "backing off");
    clock.advance(ms(100));
    // An operation arriving at this moment must not overtake the waiter.
    let late = a.claim(&t("x"), LEASE, NOW).await.unwrap();
    assert!(late.is_none());
    let c = task.await.unwrap().unwrap().unwrap();
    assert_eq!(c.tuple.envelope.attempt, 1);

    // TTL satisfies an absence.
    a.out(tuple("cap"), OutOpts::new().ttl(ms(500)))
        .await
        .unwrap();
    let step = Step::new().absent(t("cap"));
    let task = waiting(async move { a.step(&step, LONG).await }).await;
    clock.advance(ms(500));
    k.tick().await.unwrap();
    assert!(task.await.unwrap().unwrap().is_some());
}

#[tokio::test]
async fn the_reaper_runs_by_itself() {
    let k = Kernel::in_memory(Config {
        backoff_base_ms: 20,
        ..Config::open("test")
    })
    .unwrap();
    let h = k.handle("a").unwrap();
    out(&h, tuple("x")).await;
    h.claim(&t("x"), ms(30), NOW).await.unwrap().unwrap();
    let started = Instant::now();
    let c = h.claim(&t("x"), LEASE, LONG).await.unwrap().unwrap();
    assert_eq!(c.tuple.envelope.attempt, 1);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_waiting_step_fails_when_its_lease_is_lost() {
    let (k, clock) = manual();
    let h = k.handle("a").unwrap();
    out(&h, tuple("x")).await;
    let c = h.claim(&t("x"), ms(100), NOW).await.unwrap().unwrap();
    let step = Step::new().guard(c.consume()).read(t("go"));
    let task = waiting(async move { h.step(&step, LONG).await }).await;
    clock.advance(ms(100));
    k.tick().await.unwrap();
    assert_eq!(
        task.await.unwrap(),
        Err(SpaceError::LeaseLost {
            id: c.id(),
            fence: c.fence
        })
    );
}

#[tokio::test]
async fn events_wait_and_resume() {
    let k = kernel();
    let h = k.handle("a").unwrap();
    let empty = h.events(&t("x"), 0, 10, ms(20)).await.unwrap();
    assert!(empty.events.is_empty());
    out(&h, tuple("noise")).await;
    let watcher = h.clone();
    let task = waiting(async move { watcher.events(&t("x"), 0, 10, LONG).await }).await;
    out(&h, tuple("noise")).await;
    let id = out(&h, tuple("x")).await;
    let batch = task.await.unwrap().unwrap();
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.events[0].tuple.id(), id);
    assert_eq!(batch.next_rev, 3);
    out(&h, tuple("noise")).await;
    let idle = h.events(&t("x"), batch.next_rev, 10, ms(20)).await.unwrap();
    assert!(idle.events.is_empty());
    assert_eq!(idle.next_rev, 4, "progress even without events");
}

#[tokio::test]
async fn an_abandoned_claim_takes_nothing() {
    let k = kernel();
    let (a, b) = (k.handle("a").unwrap(), k.handle("b").unwrap());
    let task = waiting(async move { a.claim(&t("x"), LEASE, LONG).await }).await;
    task.abort();
    let _ = task.await;
    out(&b, tuple("x")).await;
    assert!(b.claim(&t("x"), LEASE, NOW).await.unwrap().is_some());
}

#[tokio::test]
async fn shutdown_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("space.db");
    let k = Kernel::open(&path, Config::open("test")).unwrap();
    assert_eq!(k.space_id(), "test");
    let h = k.handle("a").unwrap();
    out(&h, tuple("x")).await;
    let c = h.claim(&t("x"), LEASE, NOW).await.unwrap().unwrap();
    let waiter = h.clone();
    let task = waiting(async move { waiter.rd(&t("y"), LONG).await }).await;
    k.shutdown().await.unwrap();
    let gone = |r: Result<()>| assert!(matches!(r, Err(SpaceError::Unavailable { .. })));
    gone(task.await.unwrap().map(drop));
    gone(h.out(tuple("x"), OutOpts::new()).await.map(drop));

    let k = Kernel::open(&path, Config::open("test")).unwrap();
    let h: Arc<dyn Space> = Arc::new(k.handle("a").unwrap());
    let step = Step::new().guard(c.consume());
    assert!(h.step(&step, NOW).await.unwrap().is_some());
    let log = k.log(0, 100).await.unwrap();
    assert_eq!(log.len() as u64, k.rev().await.unwrap());
    assert_eq!(log[0].op, "out");
    assert!(k.verify_replay().await.unwrap().is_ok());
}

#[tokio::test]
async fn a_database_is_checked_without_a_trace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("space.db");
    assert!(check_database(&path).is_err(), "there is none yet");
    assert!(!path.exists());
    let k = Kernel::open(&path, Config::open("test")).unwrap();
    let h = k.handle("anne").unwrap();
    out(&h, tuple("a")).await;
    // Something with a clock, which reopening would shift and thereby write to the log.
    h.claim(&t("a"), ms(60_000), ms(0)).await.unwrap().unwrap();
    let rev = k.rev().await.unwrap();
    let error = check_database(&path).unwrap_err();
    assert!(
        error.to_string().contains("in use by another process"),
        "{error}"
    );
    k.shutdown().await.unwrap();

    for _ in 0..2 {
        let (space_id, report) = check_database(&path).unwrap();
        assert_eq!(space_id, "test");
        assert!(report.is_ok(), "{report:?}");
        assert_eq!((report.rev, report.live), (rev, 1));
    }
}
