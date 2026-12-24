//! Every operation of the space, through a real connection.

mod common;

use std::time::{Duration, Instant};

use common::*;
use mas_client::Client;
use mas_core::{
    EventKind, LogRecord, OutOpts, Principal, Space, SpaceError, Step, Template, Tuple, TupleExpr,
    Verb,
};
use mas_kernel::{Config, Kernel};
use mas_server::{router, BlobDir, Limits, ServerState, TokenEntry};
use serde_json::json;

const NOW: Duration = Duration::ZERO;

fn task(n: i64) -> Tuple {
    Tuple::new("dev", "task").field("n", n)
}

fn tasks() -> Template {
    Template::new("dev", "task")
}

#[tokio::test]
async fn every_operation_round_trips() {
    let server = server().await;
    let ann = server.client(ANN);

    let tuple = task(1)
        .field("ok", true)
        .payload(json!({"x": [0.1, 1e300, null], "text": "\u{fc}\n"}));
    let out = ann
        .out(tuple.clone(), OutOpts::new().dedup("k").trace("t"))
        .await
        .unwrap();
    assert!(out.created);
    assert_eq!(out.tuple.tuple, tuple);
    assert_eq!(out.tuple.envelope.author, "ann");
    assert_eq!(out.tuple.envelope.owner.as_deref(), Some("Ann"));
    let again = ann.out(task(2), OutOpts::new().dedup("k")).await.unwrap();
    assert_eq!((again.created, again.tuple), (false, out.tuple.clone()));

    assert_eq!(
        ann.rd(&tasks(), NOW).await.unwrap(),
        Some(out.tuple.clone())
    );
    assert_eq!(ann.rd(&tasks().eq("n", 9), NOW).await.unwrap(), None);
    let all = ann.scan(&tasks(), usize::MAX).await.unwrap();
    assert_eq!((all.tuples.len(), all.truncated), (1, false));
    assert!(ann.scan(&tasks(), 0).await.unwrap().truncated);

    let claimed = ann.claim(&tasks(), TTL, NOW).await.unwrap().unwrap();
    let lease = claimed.tuple.envelope.lease.clone().unwrap();
    assert_eq!((lease.fence, lease.holder.as_str()), (claimed.fence, "ann"));
    assert_eq!(ann.claim(&tasks(), TTL, NOW).await.unwrap(), None);
    let renewed = ann
        .renew(claimed.id(), claimed.fence, TTL * 2)
        .await
        .unwrap();
    assert!(renewed.expires_at > lease.expires_at);
    ann.release(claimed.id(), claimed.fence, "tired")
        .await
        .unwrap();

    let claimed = ann.claim(&tasks(), TTL, NOW).await.unwrap().unwrap();
    let done = Step::new()
        .guard(claimed.consume())
        .read(Template::new("dev", "task").var("n", "n").eq("dead", false))
        .out(TupleExpr::new("dev", "done").var("n", "n"));
    assert_eq!(ann.step(&done, NOW).await.unwrap(), None, "no field `dead`");
    let done = Step::new()
        .guard(claimed.consume())
        .read(tasks().var("n", "n"))
        .out(TupleExpr::new("dev", "done").var("n", "n"));
    let commit = ann.step(&done, NOW).await.unwrap().unwrap();
    assert_eq!(commit.taken[0].id(), claimed.id());
    assert_eq!(commit.outs[0].tuple.tuple.get_int("n"), Some(1));

    let batch = ann.events(&tasks(), 0, 100, NOW).await.unwrap();
    use EventKind::*;
    let kinds: Vec<EventKind> = batch.events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [Out, Claimed, Released, Claimed, Taken]);
    assert_eq!(batch.events[2].reason.as_deref(), Some("tired"));
    let rest = ann
        .events(&tasks(), batch.next_rev, 100, NOW)
        .await
        .unwrap();
    assert!(rest.events.is_empty());
}

#[tokio::test]
async fn a_failure_counts_and_dead_letters_over_http() {
    let server = server().await;
    let ann = server.client(ANN);
    let opts = OutOpts::new().max_attempts(1);
    ann.out(task(1), opts).await.unwrap();
    let c = ann.claim(&tasks(), TTL, NOW).await.unwrap().unwrap();
    ann.fail(c.id(), c.fence, "no diff").await.unwrap();
    let dead = ann.rd(&tasks().dead(true), NOW).await.unwrap().unwrap();
    assert_eq!((dead.envelope.attempt, dead.envelope.lease), (1, None));
    let events = ann.events(&tasks(), 0, 100, NOW).await.unwrap().events;
    use EventKind::*;
    let kinds: Vec<EventKind> = events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [Out, Claimed, Failed, Dead]);
    assert_eq!(events[2].reason.as_deref(), Some("no diff"));
    assert_eq!(server.ops().await, ["out", "claim", "fail"]);
}

/// Like a release: a repetition could not tell success from a lost lease. It counts at
/// most once in any case.
#[tokio::test]
async fn a_lost_answer_to_a_failure_is_reported_and_counts_once() {
    let server = server().await;
    let proxy = LossyProxy::before(&server).await;
    let ann = proxy.client(ANN);
    ann.out(task(1), OutOpts::new()).await.unwrap();
    let c = ann.claim(&tasks(), TTL, NOW).await.unwrap().unwrap();
    proxy.lose(1);
    let e = ann.fail(c.id(), c.fence, "").await.unwrap_err();
    assert!(matches!(e, SpaceError::Unavailable { .. }), "{e}");
    let e = ann.fail(c.id(), c.fence, "").await.unwrap_err();
    let (id, fence) = (c.id(), c.fence);
    assert_eq!(e, SpaceError::LeaseLost { id, fence });
    let task = ann.rd(&tasks(), NOW).await.unwrap().unwrap();
    assert_eq!(task.envelope.attempt, 1);
}

#[tokio::test]
async fn info_and_log() {
    let server = server().await;
    let (ann, root) = (server.client(ANN), server.client(ROOT));
    for n in 0..3 {
        ann.out(task(n), OutOpts::new()).await.unwrap();
    }
    let info = ann.info().await.unwrap();
    assert_eq!((info.space_id.as_str(), info.rev), ("test", 3));
    assert_eq!(info.principal, Principal::new("ann", "worker").owner("Ann"));

    let log = root.log(1, 1).await.unwrap();
    assert_eq!(log, server.handle.kernel().log(1, 1).await.unwrap());
    assert_eq!((log.len(), log[0].rev), (1, 2));
    let denied = ann.log(0, 10).await.unwrap_err();
    assert!(matches!(denied, SpaceError::Denied { .. }), "{denied}");

    let head = format!("GET /v1/log HTTP/1.1\r\nAuthorization: bearer {ROOT}");
    let (status, body) = raw(&server, &head, b"").await;
    assert_eq!(status, 200);
    let log: Vec<LogRecord> = serde_json::from_str(&body).unwrap();
    assert_eq!(log, root.log(0, 100).await.unwrap());
    assert_eq!(log.len(), 3);
    let head = format!("GET /v1/log?max=x HTTP/1.1\r\nAuthorization: Bearer {ROOT}");
    let (status, body) = raw(&server, &head, b"").await;
    assert_eq!((status, code(&body).as_str()), (400, "invalid"));
}

#[tokio::test]
async fn a_blocked_step_is_released_by_another_client_across_long_polls() {
    let server = server().await;
    let (ann, bob) = (server.client(ANN), server.client(BOB));
    let lock = Template::new("dev", "lock");
    ann.out(Tuple::new("dev", "lock"), OutOpts::new())
        .await
        .unwrap();

    let started = Instant::now();
    let waiting = tokio::spawn(async move {
        let step = Step::new()
            .absent(Template::new("dev", "lock"))
            .out(task(7));
        ann.step(&step, LONG).await
    });
    // More than three times what the server is willing to wait.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!waiting.is_finished());
    bob.step(&Step::new().take(lock), NOW)
        .await
        .unwrap()
        .unwrap();
    let commit = waiting.await.unwrap().unwrap().unwrap();
    assert_eq!(commit.outs[0].tuple.tuple, task(7));
    assert!(started.elapsed() < LONG / 2);
    assert_eq!(server.ops().await, ["out", "step", "step"]);
}

#[tokio::test]
async fn blocked_reads_claims_and_watches_outlast_the_servers_cap() {
    let server = server().await;
    let (ann, bob) = (server.client(ANN), server.client(BOB));
    let (rd, claim, events) = (ann.clone(), ann.clone(), ann.clone());
    let rd = tokio::spawn(async move { rd.rd(&tasks(), LONG).await });
    let claim = tokio::spawn(async move { claim.claim(&tasks(), TTL, LONG).await });
    let events = tokio::spawn(async move { events.events(&tasks(), 0, 10, LONG).await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Moves the revision on without being an event for the watcher.
    bob.out(Tuple::new("dev", "x"), OutOpts::new())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let id = bob.out(task(1), OutOpts::new()).await.unwrap().tuple.id();
    assert_eq!(rd.await.unwrap().unwrap().unwrap().id(), id);
    assert_eq!(claim.await.unwrap().unwrap().unwrap().id(), id);
    let batch = events.await.unwrap().unwrap();
    assert_eq!(batch.events[0].tuple.id(), id);
    // The claim may have come before the watcher's next request.
    assert!((2..=3).contains(&batch.next_rev));
}

#[tokio::test]
async fn timeouts_are_the_callers_not_the_servers() {
    let server = server().await;
    let ann = server.client(ANN);
    let ask = Duration::from_millis(500);
    let started = Instant::now();
    assert_eq!(ann.rd(&tasks(), ask).await.unwrap(), None);
    let waited = started.elapsed();
    assert!(
        waited >= ask && waited < Duration::from_secs(5),
        "{waited:?}"
    );
    ann.out(Tuple::new("dev", "x"), OutOpts::new())
        .await
        .unwrap();
    let batch = ann.events(&tasks(), 0, 10, ask).await.unwrap();
    assert_eq!((batch.events.len(), batch.next_rev), (0, 1));
}

/// The kernel admits one waiter per principal here, so a waiter left behind would make
/// the next one fail with `Limit`.
#[tokio::test]
async fn a_dropped_request_leaves_no_waiter() {
    let mut config = kernel_config();
    config.limits.max_waiters_per_principal = 1;
    // The server itself would hold the request for as long as the test may take.
    let server = start(config, Limits::default()).await;
    let (ann, bob) = (server.client(ANN), server.client(BOB));

    let waiting = ann.clone();
    let claim = tokio::spawn(async move {
        // The probe below may have taken the only place just then.
        while let Err(SpaceError::Limit { .. }) = waiting.claim(&tasks(), TTL, LONG).await {}
    });
    let limit = loop {
        // Fails once the claim above has arrived.
        match ann.rd(&tasks(), Duration::from_millis(10)).await {
            Ok(None) => tokio::time::sleep(Duration::from_millis(20)).await,
            other => break other.unwrap_err(),
        }
    };
    assert!(matches!(limit, SpaceError::Limit { .. }), "{limit}");

    claim.abort();
    assert!(claim.await.unwrap_err().is_cancelled());
    let started = Instant::now();
    while ann.rd(&tasks(), Duration::from_millis(10)).await.is_err() {
        assert!(started.elapsed() < Duration::from_secs(5), "still waiting");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    bob.out(task(1), OutOpts::new()).await.unwrap();
    let claimed = bob.claim(&tasks(), TTL, NOW).await.unwrap().unwrap();
    assert_eq!(claimed.tuple.envelope.attempt, 0);
    assert_eq!(server.ops().await, ["out", "claim"]);
}

#[tokio::test]
async fn a_lost_answer_to_out_or_step_does_not_duplicate_the_effect() {
    let server = server().await;
    let proxy = LossyProxy::before(&server).await;
    let ann = proxy.client(ANN);

    proxy.lose(2);
    let out = ann.out(task(1), OutOpts::new()).await.unwrap();
    assert_eq!(proxy.left(), 0);
    assert!(out.created);
    assert_eq!(server.ops().await, ["out"]);

    // Consumes a lease: without the key, the repetition would fail with LeaseLost.
    let claimed = ann.claim(&tasks(), TTL, NOW).await.unwrap().unwrap();
    proxy.lose(2);
    let step = Step::new().guard(claimed.consume()).out(task(2));
    let commit = ann.step(&step, NOW).await.unwrap().unwrap();
    assert_eq!(proxy.left(), 0);
    assert_eq!(commit.taken[0].id(), out.tuple.id());
    assert_eq!(server.ops().await, ["out", "claim", "step"]);

    // Two calls are two calls, though.
    ann.out(task(3), OutOpts::new()).await.unwrap();
    ann.out(task(3), OutOpts::new()).await.unwrap();
    assert_eq!(ann.scan(&tasks(), 10).await.unwrap().tuples.len(), 3);

    // The caller's own key is passed on.
    let keyed = OutOpts::new().idem("mine");
    let first = ann.out(task(4), keyed.clone()).await.unwrap();
    assert_eq!(ann.out(task(4), keyed).await.unwrap(), first);
}

/// The claimer goes away after the kernel has granted the claim and before the answer
/// is written. Calls the service without a connection, to choose that moment.
#[tokio::test]
async fn a_claim_granted_to_nobody_is_given_back() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    use tower::ServiceExt;

    for the_grant_is_seen in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let kernel = Kernel::in_memory(kernel_config()).unwrap();
        let state = ServerState::new(
            BlobDir::open(dir.path()).unwrap(),
            &[TokenEntry::new("ann", ANN)],
            Limits::default(),
        )
        .unwrap();
        let service = router(kernel.clone(), state);
        let body = json!({"template": tasks(), "ttl_ms": 60_000, "timeout_ms": 20_000});
        let request = axum::http::Request::post("/v1/space/claim")
            .header("Authorization", format!("Bearer {ANN}"))
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let mut claim = Box::pin(service.oneshot(request));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(claim.as_mut().poll(&mut cx), Poll::Pending));

        let bob = kernel.handle("bob").unwrap();
        if the_grant_is_seen {
            // Lets the server's own tasks run, before the match and after it.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        bob.out(task(1), OutOpts::new()).await.unwrap();
        if the_grant_is_seen {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        kernel.rev().await.unwrap();
        drop(claim);

        let claimed = bob
            .claim(&tasks(), TTL, Duration::from_secs(5))
            .await
            .unwrap()
            .expect("the tuple is still leased to a claimer that is gone");
        assert_eq!(claimed.tuple.envelope.attempt, 0);
    }
}

/// What the documentation of the client says about `claim`.
#[tokio::test]
async fn a_lost_answer_to_a_claim_costs_a_lease() {
    let server = server().await;
    let proxy = LossyProxy::before(&server).await;
    let ann = proxy.client(ANN);
    for n in 1..=2 {
        ann.out(task(n), OutOpts::new()).await.unwrap();
    }
    proxy.lose(1);
    let ttl = Duration::from_millis(400);
    let claimed = ann.claim(&tasks(), ttl, NOW).await.unwrap().unwrap();
    assert_eq!(claimed.tuple.tuple, task(2));
    let orphan = ann.rd(&tasks().eq("n", 1), NOW).await.unwrap().unwrap();
    assert_eq!(orphan.envelope.lease.unwrap().holder, "ann");
    // It comes back by itself, with an attempt counted.
    let again = ann.claim(&tasks().eq("n", 1), TTL, LONG).await.unwrap();
    assert_eq!(again.unwrap().tuple.envelope.attempt, 1);
}

#[tokio::test]
async fn a_lost_answer_to_a_release_is_reported_and_to_a_renewal_repaired() {
    let server = server().await;
    let proxy = LossyProxy::before(&server).await;
    let ann = proxy.client(ANN);
    ann.out(task(1), OutOpts::new()).await.unwrap();
    let c = ann.claim(&tasks(), TTL, NOW).await.unwrap().unwrap();
    proxy.lose(1);
    ann.renew(c.id(), c.fence, TTL).await.unwrap();
    proxy.lose(1);
    let e = ann.release(c.id(), c.fence, "").await.unwrap_err();
    assert!(matches!(e, SpaceError::Unavailable { .. }), "{e}");
    let e = ann.release(c.id(), c.fence, "").await.unwrap_err();
    let (id, fence) = (c.id(), c.fence);
    assert_eq!(e, SpaceError::LeaseLost { id, fence });
}

#[tokio::test]
async fn a_step_that_only_reads_leaves_no_trace() {
    let server = server().await;
    let ann = server.client(ANN);
    ann.out(task(1), OutOpts::new()).await.unwrap();
    let look = Step::new().read(tasks());
    assert_eq!(ann.step(&look, NOW).await.unwrap().unwrap().rev, 1);
    assert_eq!(server.ops().await, ["out"]);
}

#[tokio::test]
async fn permission_and_kernel_errors_keep_their_variant() {
    let mut config = kernel_config();
    config.limits.max_tuple_bytes = 1000;
    let server = start(config, Limits::default()).await;
    let ann = server.client(ANN);

    let secret = Template::new("secret", "plan");
    let denied = |verb| SpaceError::Denied {
        principal: "ann".into(),
        verb,
        space: "secret".into(),
        kind: "plan".into(),
    };
    let e = ann.out(Tuple::new("secret", "plan"), OutOpts::new()).await;
    assert_eq!(e.unwrap_err(), denied(Verb::Out));
    let e = ann.rd(&secret, LONG).await;
    assert_eq!(e.unwrap_err(), denied(Verb::Read));
    let e = ann.claim(&secret, TTL, LONG).await;
    assert_eq!(e.unwrap_err(), denied(Verb::Claim));
    let e = ann.step(&Step::new().take(secret), LONG).await;
    assert_eq!(e.unwrap_err(), denied(Verb::Take));

    let e = ann.release(4, 2, "").await.unwrap_err();
    assert_eq!(e, SpaceError::LeaseLost { id: 4, fence: 2 });
    let e = ann.fail(4, 2, "").await.unwrap_err();
    assert_eq!(e, SpaceError::LeaseLost { id: 4, fence: 2 });
    let e = ann.step(&Step::new(), NOW).await.unwrap_err();
    assert!(matches!(e, SpaceError::Invalid { .. }), "{e}");
    let big = task(1).payload("x".repeat(2000));
    let e = ann.out(big, OutOpts::new()).await.unwrap_err();
    assert!(matches!(e, SpaceError::Limit { .. }), "{e}");
    let key = || OutOpts::new().idem("k");
    ann.out(task(1), key()).await.unwrap();
    let e = ann.step(&Step::new().out(task(1)).idem("k"), NOW).await;
    let conflict = SpaceError::IdemConflict { key: "k".into() };
    assert_eq!(e.unwrap_err(), conflict);
}

#[tokio::test]
async fn shutting_down_ends_waiting_requests_and_closes_the_space() {
    let server = start(kernel_config(), Limits::default()).await;
    let ann = server.client(ANN).with_config(impatient());
    let waiting = ann.clone();
    let waiting = tokio::spawn(async move { waiting.rd(&tasks(), LONG).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    server.handle.shutdown().await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let e = waiting.await.unwrap().unwrap_err();
    assert!(matches!(e, SpaceError::Unavailable { .. }), "{e}");
    let e = ann.release(1, 1, "").await.unwrap_err();
    assert!(matches!(e, SpaceError::Unavailable { .. }), "{e}");
}

#[tokio::test]
async fn open_mode_takes_the_principal_from_a_header() {
    let server = start(Config::open("open"), Limits::default()).await;
    let eve = Client::open_mode(&server.handle.url(), "eve").unwrap();
    let info = eve.info().await.unwrap();
    assert_eq!(info.principal, Principal::new("eve", "anon"));
    let out = eve.out(task(1), OutOpts::new()).await.unwrap();
    assert_eq!(out.tuple.envelope.author, "eve");
    // The kernel accepts any name but the empty one.
    let nobody = Client::open_mode(&server.handle.url(), "").unwrap();
    let e = nobody.info().await.unwrap_err();
    assert_eq!(e, SpaceError::UnknownPrincipal { name: "".into() });
    // A token that is given must be right, header or not.
    let head = "GET /v1/info HTTP/1.1\r\nX-MAS-Principal: eve\r\nAuthorization: Bearer no";
    assert_eq!(raw(&server, head, b"").await.0, 401);
    assert_eq!(raw(&server, "GET /v1/info HTTP/1.1", b"").await.0, 401);
}
