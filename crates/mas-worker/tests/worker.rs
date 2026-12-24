//! The worker against a real kernel, real repositories and the scripted agents.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use mas_core::{EventKind, Space, Template};
use mas_demo::{names, CONTRACT};
use mas_harness::{
    ApiConfig, ApiHarness, CliBilling, CliHarness, CommandTemplate, Harness, HarnessEvent,
    LimitKind, MockHarness, PlainTextMapper,
};
use mas_trust::{Role, Verifier};
use mas_vocab::kinds::{CapacityState, Delegation, OpenTo, Patch, Task, Usage};
use mas_vocab::{Git, Kind, DEFAULT_SPACE};
use mas_worker::{Outcome, Worker, WorkerError, FIXTURE_ENV};
use tokio_util::sync::CancellationToken;

const NOW: Duration = Duration::ZERO;

#[tokio::test(flavor = "multi_thread")]
async fn an_adapt_task_becomes_a_signed_patch() {
    let s = Setup::new().await;
    let task = s.out_task("b", OpenTo::Owner).await;
    let refs = s.refs("b").await;
    // Fails unless the convention for the fixture holds inside the workspace.
    let check = format!(
        "set -eu; test -f \"$MAS_FIXTURE_DIR/contract/inventory.json\"; test \"$MAS_OLD_PATH\" = off
         mkdir -p stock_report/__pycache__ nested/.git
         touch stock_report/__pycache__/x.pyc y.pyc .z.py.swp nested/.git/config
         echo working; exec '{}'",
        s.world.agents().adapt.display()
    );
    let harness = shell(&check).usage(120, 30);
    let worker = s.worker("bob", harness);

    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    let Outcome::Patched {
        task: key,
        patch: id,
        diff,
        rev,
    } = outcome
    else {
        panic!("{outcome:?}")
    };
    assert_eq!(key, task.key());

    // The diff is exactly what the script does to the base.
    let realm = s.world.realm("b").unwrap();
    let bytes = s.blobs().get(&diff).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let git = Git::new();
    let checkout = dir.path().join("checkout");
    git.clone_at(&realm.tuple.repo_url, &realm.head, &checkout)
        .await
        .unwrap();
    std::fs::write(dir.path().join("diff"), &bytes).unwrap();
    git_ok(&checkout, &["apply", "../diff"]);
    let edited = dir.path().join("edited");
    git.clone_at(&realm.tuple.repo_url, &realm.head, &edited)
        .await
        .unwrap();
    let status = std::process::Command::new(&s.world.agents().adapt)
        .current_dir(&edited)
        .status();
    assert!(status.unwrap().success());
    let expected = git.diff_workspace(&edited, &realm.head).await.unwrap();
    let applied = git.diff_workspace(&checkout, &realm.head).await.unwrap();
    assert_eq!(applied, expected);
    assert_eq!(bytes, expected.diff);

    // The tuple, and the statement behind it.
    let patches = s.all::<Patch>().await;
    assert_eq!(patches.len(), 1);
    let patch = &patches[0];
    assert_eq!(patch.id(), id);
    assert_eq!(patch.realm, "b");
    assert_eq!(patch.author, "bob");
    assert_eq!(patch.base, realm.head);
    assert_eq!(patch.diff, diff);
    assert_eq!(patch.task, task.key());
    assert_eq!(patch.touched, expected.touched);
    assert_eq!(patch.touched, ["stock_report/__init__.py"]);
    let verified = patch.verify(s.world.verifier()).unwrap();
    assert_eq!(verified.signers()[0].role, Role::Agent);
    let statement = verified.get::<mas_trust::Patch>().unwrap();
    assert_eq!(statement.realm, "b");
    assert_eq!(statement.base, realm.head.as_str());
    assert_eq!(statement.diff, diff);
    assert_eq!(statement.task, task.key());
    assert_eq!(statement.author, "bob");

    // Task gone, patch and usage there: one commit.
    let log = s.kernel.log(rev - 1, 1).await.unwrap();
    let events: Vec<_> = log[0]
        .events()
        .map(|e| (e.kind, e.tuple.tuple.kind.clone()))
        .collect();
    assert_eq!(
        events,
        [
            (EventKind::Taken, "task".to_owned()),
            (EventKind::Out, "patch".to_owned()),
            (EventKind::Out, "usage".to_owned()),
        ]
    );
    assert!(s.all::<Task>().await.is_empty());

    let usage = s.all::<Usage>().await;
    assert_eq!(usage.len(), 1);
    let usage = &usage[0].item;
    assert_eq!((usage.input_tokens, usage.output_tokens), (120, 30));
    assert_eq!(usage.person, "bob");
    assert_eq!(usage.realm, "b");
    assert_eq!(usage.task, task.key());
    assert_eq!(
        (&*usage.provider, &*usage.mode, &*usage.billing_path),
        ("mock", "mock", "mock")
    );
    assert_eq!(usage.cost_usd, None);
    assert!(usage.wall_ms > 0);

    // Nothing was written to the repository, and nothing is left behind.
    assert_eq!(s.refs("b").await, refs);
    assert!(s.runs("bob").is_empty());

    assert_eq!(worker.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
    let capacity = s.capacity("bob").await.unwrap();
    assert_eq!(capacity.state, CapacityState::Available);
    assert!(capacity.envelope.expires_at.is_some());
}

/// The space counts failed runs, whichever worker made them, so neither a restart nor a
/// second worker begins at zero.
#[tokio::test(flavor = "multi_thread")]
async fn runs_that_deliver_nothing_use_up_the_task() {
    let s = Setup::new().await;
    let task = s.out_task("b", OpenTo::Owner).await;
    let reason = "the agent changed nothing";
    let runs = s.kernel.config().default_max_attempts;
    for run in 1..=runs {
        let worker = s.worker("bob", command(&s.world.agents().noop));
        let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
        let failed = Outcome::Failed {
            task: task.key(),
            reason: reason.into(),
        };
        assert_eq!(outcome.unwrap(), failed);
        assert!(s.all::<Patch>().await.is_empty());
        assert!(s.runs("bob").is_empty());
        let attempts: Vec<_> = s
            .all::<Task>()
            .await
            .iter()
            .map(|t| t.envelope.attempt)
            .collect();
        let left = if run < runs { vec![run] } else { Vec::new() };
        assert_eq!(attempts, left);
    }
    assert_eq!(s.fail_reasons().await, vec![reason; runs as usize]);
    assert_eq!(s.events_of(EventKind::Dead, "task").await.len(), 1);
    assert!(s.release_reasons().await.is_empty());
    assert_eq!(s.all::<Usage>().await.len(), runs as usize);

    let worker = s.worker("bob", command(&s.world.agents().noop));
    assert_eq!(worker.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_worker_leaves_the_task_to_the_next() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().slow));
    config.lease_ttl = Duration::from_millis(1000);
    config.renew_interval = Duration::from_millis(100);
    config.capacity_ttl = Duration::from_millis(600);
    let worker = Arc::new(s.worker_with("bob", config));
    let cancel = token();
    let run = tokio::spawn({
        let (worker, cancel) = (worker.clone(), cancel.clone());
        async move { worker.work_one(NOW, &cancel).await }
    });
    until("the agent to run", || !s.processes("bob").is_empty()).await;
    // Longer than the lease and the capacity: both are being renewed.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let task = &s.all::<Task>().await[0];
    assert!(task.envelope.lease.is_some());
    assert_eq!(task.envelope.attempt, 0);
    assert!(s.capacity("bob").await.is_some());

    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), run).await;
    let key = task.key();
    assert_eq!(
        outcome.unwrap().unwrap().unwrap(),
        Outcome::Cancelled { task: Some(key) }
    );
    assert_eq!(s.processes("bob"), Vec::<u32>::new());
    assert!(s.runs("bob").is_empty());
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(s.capacity("bob").await.is_none(), "presence must end");

    let second = s.worker("bob", command(&s.world.agents().adapt));
    let outcome = second.work_one(Duration::from_secs(10), &token()).await;
    assert!(matches!(outcome.unwrap(), Outcome::Patched { .. }));
    let taken = s.events_of(EventKind::Taken, "task").await;
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].tuple.envelope.attempt, 1);
    assert_eq!(s.all::<Patch>().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_pauses_all_workers_of_the_person() {
    let s = Setup::new().await;
    let task = s.out_task("b", OpenTo::Owner).await;
    let pause = Duration::from_millis(1500);
    let adapt = s.world.agents().adapt.clone();
    let runs = Arc::new(AtomicUsize::new(0));
    let harness = MockHarness::from_fn({
        let runs = runs.clone();
        move |_, dir| {
            if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                return vec![
                    HarnessEvent::Usage {
                        input_tokens: 7,
                        output_tokens: 1,
                        cost_usd: Some(0.5),
                        billing_path: mas_harness::BillingPath::Mock,
                    },
                    HarnessEvent::Usage {
                        input_tokens: 3,
                        output_tokens: 1,
                        cost_usd: Some(0.25),
                        billing_path: mas_harness::BillingPath::Mock,
                    },
                    HarnessEvent::LimitHit {
                        resets_at: Some(chrono::Utc::now() + pause),
                        kind: LimitKind::UsageLimit,
                    },
                ];
            }
            let status = std::process::Command::new(&adapt).current_dir(dir).status();
            assert!(status.unwrap().success());
            Vec::new()
        }
    });
    let worker = s.worker("bob", harness);

    let hit = Instant::now();
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(
        matches!(&outcome, Outcome::LimitHit { task: t, .. } if *t == task.key()),
        "{outcome:?}"
    );
    let stored = &s.all::<Task>().await[0];
    assert!(stored.envelope.lease.is_none());
    assert_eq!(stored.envelope.attempt, 0);
    let capacity = s.capacity("bob").await.unwrap();
    assert_eq!(capacity.state, CapacityState::Limit);
    assert!(capacity.resets_at.is_some());
    let usage = s.all::<Usage>().await;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].input_tokens, 10);
    assert_eq!(usage[0].cost_usd, Some(0.75));

    // Another worker of bob learns it from the space and does not overwrite it.
    let other = s.worker("bob", command(&s.world.agents().adapt));
    for w in [&worker, &other] {
        let outcome = w.work_one(Duration::from_millis(50), &token()).await;
        assert!(matches!(outcome.unwrap(), Outcome::Limited { .. }));
    }
    assert_eq!(s.capacity("bob").await.unwrap().state, CapacityState::Limit);

    let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
    assert!(matches!(outcome.unwrap(), Outcome::Patched { .. }));
    assert!(hit.elapsed() >= pause);
    assert_eq!(
        s.capacity("bob").await.unwrap().state,
        CapacityState::Available
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_releases_the_task_and_pauses() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let harness = MockHarness::from_fn(|_, _| {
        vec![HarnessEvent::Refused {
            reason: "é".repeat(2000),
        }]
    });
    let worker = s.worker("bob", harness);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    let Outcome::Refused { reason, .. } = outcome else {
        panic!("{outcome:?}")
    };
    // Cut to what the kernel takes.
    assert_eq!(s.release_reasons().await, [reason]);
    assert_eq!(s.all::<Task>().await[0].envelope.attempt, 0);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Limited { .. }));
}

/// No attempt is counted for a refusal, so the worker has to know when to stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_that_is_refused_again_and_again_is_left_to_others() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let refuse = MockHarness::from_fn(|_, _| {
        vec![HarnessEvent::Refused {
            reason: "no".into(),
        }]
    });
    let mut config = s.config("bob", refuse);
    config.limit_default = Duration::from_millis(50);
    config.failure_backoff = Duration::from_millis(1);
    config.max_refusals = 2;
    let worker = s.worker_with("bob", config);
    for _ in 0..2 {
        let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
        assert!(matches!(outcome.unwrap(), Outcome::Refused { .. }));
    }
    let after = worker.work_one(Duration::from_millis(400), &token()).await;
    assert_eq!(after.unwrap(), Outcome::Idle);
    assert_eq!(s.all::<Task>().await[0].envelope.attempt, 0);

    let other = s.worker("bob", command(&s.world.agents().adapt));
    let outcome = other.work_one(Duration::from_secs(10), &token()).await;
    assert!(matches!(outcome.unwrap(), Outcome::Patched { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn delegates_need_an_open_task_and_a_valid_delegation() {
    let s = Setup::new().await;
    let task = s.out_task("d", OpenTo::Owner).await;
    let adapt = || command(&s.world.agents().adapt);
    let mut config = s.config("alice", adapt());
    config.verifier = Some(s.world.verifier().clone());
    let alice = s.worker_with("alice", config);
    let carol = s.worker("carol", adapt());
    let idle = |outcome: Result<Outcome, WorkerError>| assert_eq!(outcome.unwrap(), Outcome::Idle);
    let dave = s.handle(&names::owner("dave"));

    idle(alice.work_one(NOW, &token()).await);
    // Delegated, but still reserved for dave.
    s.world.delegate(&dave, "d", "alice").await.unwrap();
    idle(alice.work_one(NOW, &token()).await);

    let flow = s.handle(names::FLOW);
    let old = &s.all::<Task>().await[0];
    mas_vocab::transition(&flow, old, &task.opened_to_delegates(), NOW)
        .await
        .unwrap()
        .unwrap();
    idle(carol.work_one(NOW, &token()).await);
    let outcome = alice.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
    let patch = &s.all::<Patch>().await[0];
    assert_eq!((&*patch.realm, &*patch.author), ("d", "alice"));
    patch.verify(s.world.verifier()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forged_delegation_is_ignored() {
    let s = Setup::new().await;
    s.out_task("d", OpenTo::Delegates).await;
    // Signed by carol instead of dave: right fields, wrong key.
    let genuine = s.world.delegation("c", "alice").unwrap();
    let forged = Delegation {
        realm: "d".into(),
        ..genuine
    };
    let carol = s.handle(&names::owner("carol"));
    mas_vocab::out_kind(&carol, DEFAULT_SPACE, &forged)
        .await
        .unwrap();
    let mut config = s.config("alice", command(&s.world.agents().adapt));
    let verifier: Verifier = s.world.verifier().clone();
    config.verifier = Some(verifier);
    let alice = s.worker_with("alice", config);
    assert_eq!(alice.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);

    // Without a verifier the fields are all there is to go by.
    let gullible = s.worker("alice", command(&s.world.agents().adapt));
    let outcome = gullible.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn owned_realms_come_first() {
    let s = Setup::new().await;
    let dave = s.handle(&names::owner("dave"));
    s.world.delegate(&dave, "d", "bob").await.unwrap();
    s.out_task("d", OpenTo::Delegates).await;
    let own = s.out_task("b", OpenTo::Owner).await;
    let worker = s.worker("bob", command(&s.world.agents().adapt));
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { task, .. } if task == own.key()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_lost_its_lease_offers_nothing() {
    let s = Setup::new().await;
    let task = s.out_task("b", OpenTo::Owner).await;
    let agent = names::agent("bob");
    let script = format!("sleep 0.6; exec '{}'", s.world.agents().adapt.display());
    let mut config = s.config("bob", shell(&script));
    config.lease_ttl = Duration::from_millis(200);
    config.renew_interval = Duration::from_millis(50);

    // It believes that it renews, but the lease runs out: the fence stops it.
    let space = Faulty::new(s.handle(&agent), Renewals::Pretend);
    let worker = s.worker_on(config.clone(), space);
    let lost = Outcome::LeaseLost { task: task.key() };
    assert_eq!(worker.work_one(NOW, &token()).await.unwrap(), lost);
    assert!(s.all::<Patch>().await.is_empty());
    assert_eq!(s.all::<Usage>().await.len(), 1);
    assert!(s.runs("bob").is_empty());

    // It learns of the loss: the agent is stopped at once.
    config.harness = Arc::new(command(&s.world.agents().slow));
    let space = Faulty::new(s.handle(&agent), Renewals::Refuse);
    let worker = s.worker_on(config, space);
    let start = Instant::now();
    let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
    assert_eq!(outcome.unwrap(), lost);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(s.all::<Patch>().await.is_empty());
    assert!(s.runs("bob").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_diff_with_a_credential_is_not_published() {
    let s = Setup::new().await;
    let task = s.out_task("b", OpenTo::Owner).await;
    std::env::set_var("WORKER_TEST_API_KEY", "planted-value-4711");
    // Agents do not inherit it. This one has found it all the same.
    let agent = shell("echo \"$FOUND\" > notes.txt").env("FOUND", "planted-value-4711");
    let worker = s.worker("bob", agent);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    let Outcome::Failed { task: key, reason } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(key, task.key());
    assert!(reason.contains("WORKER_TEST_API_KEY"), "{reason}");
    assert!(!reason.contains("planted"), "{reason}");
    assert_eq!(s.fail_reasons().await, [reason]);
    assert!(s.all::<Patch>().await.is_empty());
    // Not in the log and not in a blob either.
    let log = format!("{:?}", s.kernel.log(0, 10_000).await.unwrap());
    assert!(!log.contains("planted-value-4711"));
    let blobs = s.blob_files();
    assert!(!blobs
        .iter()
        .any(|f| String::from_utf8_lossy(&std::fs::read(f).unwrap()).contains("planted-value")));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wall_clock_limit_ends_a_run() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().slow));
    config.max_wall_clock = Duration::from_millis(700);
    let worker = s.worker_with("bob", config);
    let start = Instant::now();
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert!(start.elapsed() < Duration::from_secs(8));
    assert!(s.runs("bob").is_empty());
    assert_eq!(s.all::<Task>().await[0].envelope.attempt, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_patch_is_not_offered_twice() {
    let s = Setup::new().await;
    let first = s.out_task("b", OpenTo::Owner).await;
    let worker = s.worker("bob", command(&s.world.agents().adapt));
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }));
    s.out(&first.with_round(2)).await;
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(
        matches!(&outcome, Outcome::Failed { reason, .. } if reason.contains("already")),
        "{outcome:?}"
    );
    assert_eq!(s.all::<Task>().await.len(), 1, "the task must not vanish");
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_until_cancelled() {
    let s = Setup::new().await;
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    // New tasks are noticed without polling.
    config.poll_interval = Duration::from_secs(60);
    let worker = Arc::new(s.worker_with("bob", config));
    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let (worker, cancel) = (worker.clone(), cancel.clone());
        async move { worker.run(cancel).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.out_task("b", OpenTo::Owner).await;
    let patch: Template = Patch::template().contract(CONTRACT).into();
    let found = s
        .handle(names::FLOW)
        .rd(&patch, Duration::from_secs(10))
        .await
        .unwrap();
    assert!(found.is_some());
    cancel.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(5), run).await;
    ended.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_worker_gives_up() {
    let s = Setup::new().await;
    // An owner may not publish capacity.
    let config = s.config("bob", command(&s.world.agents().adapt));
    let worker = s.worker_on(config, s.handle(&names::owner("bob")));
    let ended = tokio::time::timeout(Duration::from_secs(5), worker.run(token())).await;
    assert!(ended.unwrap().is_err());
}

/// Whatever goes wrong before the agent runs costs nothing, so there is no giving up.
#[tokio::test(flavor = "multi_thread")]
async fn an_outage_before_the_run_does_not_use_up_the_task() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    config.failure_backoff = Duration::from_millis(1);
    let worker = s.worker_with("bob", config);

    let url = s.world.realm("b").unwrap().tuple.repo_url.to_string();
    let repo = Path::new(url.strip_prefix("file://").unwrap_or(&url)).to_owned();
    let away = repo.with_extension("away");
    std::fs::rename(&repo, &away).unwrap();
    for _ in 0..=s.kernel.config().default_max_attempts {
        let outcome = worker.work_one(Duration::from_secs(5), &token()).await;
        let outcome = outcome.unwrap();
        assert!(
            matches!(&outcome, Outcome::Failed { reason, .. } if reason.contains("ls-remote")),
            "{outcome:?}"
        );
    }
    assert!(s.all::<Usage>().await.is_empty());
    assert!(s.fail_reasons().await.is_empty());
    std::fs::rename(&away, &repo).unwrap();
    let outcome = worker.work_one(Duration::from_secs(5), &token()).await;
    assert!(matches!(outcome.unwrap(), Outcome::Patched { .. }));
}

/// Claude Code as far as its messages go, played by a shell script.
fn claude_saying(messages: &str) -> CliHarness {
    let mut cli = CliHarness::claude("/bin/sh", CliBilling::Seat);
    let script = format!("cat <<'EOF'\n{messages}\nEOF\nexit 1");
    let args = &mut cli.command.args;
    args.splice(0..0, ["-c".into(), script, "claude".into()]);
    cli
}

const INIT: &str =
    r#"{"type":"system","subtype":"init","apiKeySource":"none","model":"m","session_id":"s"}"#;

/// The provider is out of reach, or turns the credentials down: the model never saw the task.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_outage_does_not_use_up_the_task() {
    std::env::set_var("WORKER_TEST_PROVIDER_KEY", "planted-value-0816");
    // Bound and dropped again, so nobody listens there.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let mut api = ApiConfig::new("m", url, 1000, "WORKER_TEST_PROVIDER_KEY");
    api.retry.max_retries = 0;
    let api: Arc<dyn Harness> = Arc::new(ApiHarness::new(api).unwrap());
    let expired = r#"{"type":"assistant","error":"authentication_failed","parent_tool_use_id":null,"message":{"id":"m1","content":[{"type":"text","text":"Invalid API key · Please run /login"}],"usage":{"input_tokens":0,"output_tokens":0}}}
{"type":"result","subtype":"success","is_error":true,"api_error_status":401,"result":"Invalid API key · Please run /login","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0}}"#;
    let cli: Arc<dyn Harness> = Arc::new(claude_saying(&format!("{INIT}\n{expired}")));

    for (harness, why) in [(api, "cannot connect"), (cli, "Invalid API key")] {
        let s = Setup::new().await;
        s.out_task("b", OpenTo::Owner).await;
        let mut config = s.config("bob", command(&s.world.agents().noop));
        config.harness = harness;
        config.failure_backoff = Duration::from_millis(1);
        let worker = s.worker_with("bob", config);
        // More often than the space would tolerate if it counted.
        for _ in 0..=s.kernel.config().default_max_attempts {
            let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
            let outcome = outcome.unwrap();
            assert!(
                matches!(&outcome, Outcome::Failed { reason, .. } if reason.contains(why)),
                "{outcome:?}"
            );
            let task = &s.all::<Task>().await[0];
            assert_eq!(task.envelope.attempt, 0);
        }
        assert!(s.fail_reasons().await.is_empty(), "{why}");
        assert!(s.all::<Usage>().await.is_empty(), "{why}");
    }
}

/// While the provider is away, the worker does not ask again at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_waits_after_a_provider_outage() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().noop));
    config.harness = Arc::new(claude_saying(INIT));
    config.failure_backoff = Duration::from_secs(60);
    let worker = s.worker_with("bob", config);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert_eq!(s.release_reasons().await.len(), 1);
    assert_eq!(worker.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
}

/// Once the model has worked on it, the attempt counts, whatever ended the run.
#[tokio::test(flavor = "multi_thread")]
async fn an_outage_after_the_model_has_worked_counts() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let broken = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","content":[{"type":"text","text":"Looking."}],"usage":{"input_tokens":9,"output_tokens":2}}}
{"type":"result","subtype":"success","is_error":true,"api_error_status":500,"result":"API Error: 500","total_cost_usd":0.01,"usage":{"input_tokens":9,"output_tokens":2}}"#;
    let mut config = s.config("bob", command(&s.world.agents().noop));
    config.harness = Arc::new(claude_saying(&format!("{INIT}\n{broken}")));
    let outcome = s.worker_with("bob", config).work_one(NOW, &token()).await;
    let outcome = outcome.unwrap();
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert_eq!(s.all::<Task>().await[0].envelope.attempt, 1);
    let usage = s.all::<Usage>().await;
    assert_eq!(usage.len(), 1);
    assert_eq!((usage[0].input_tokens, usage[0].output_tokens), (9, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_work_survives_a_blob_store_that_fails_for_a_moment() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let blobs = FaultyBlobs {
        inner: s.blobs(),
        failures: AtomicUsize::new(2),
    };
    let config = s.config("bob", command(&s.world.agents().adapt));
    let space = Arc::new(s.handle(&names::agent("bob")));
    let worker = Worker::new(config, space, Arc::new(blobs)).unwrap();
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_signing_key_is_not_published() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("key.json");
    s.world.key("agent-bob").unwrap().save(&file).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let secret = text.split('"').rev().nth(1).unwrap().to_owned();
    assert_eq!(secret.len(), 64);

    let copy = shell(&format!("cat '{}' > notes.txt", file.display()));
    let outcome = s.worker("bob", copy).work_one(NOW, &token()).await.unwrap();
    assert!(
        matches!(&outcome, Outcome::Failed { reason, .. } if reason.contains("signing key")),
        "{outcome:?}"
    );
    assert!(s.all::<Patch>().await.is_empty());
    let tell = shell(&format!(
        "'{}'; echo 'the key is {secret}'",
        s.world.agents().adapt.display()
    ));
    let teller = s.worker("bob", tell);
    // The first run counted, so the space makes everybody wait for a moment.
    let outcome = teller.work_one(Duration::from_secs(10), &token()).await;
    let outcome = outcome.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
    assert_eq!(s.all::<Patch>().await[0].summary, "the key is [redacted]");
    let log = format!("{:?}", s.kernel.log(0, 10_000).await.unwrap());
    assert!(!log.contains(&secret));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_that_was_there_before_does_not_block_a_patch() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    // In the path and in the text of the file that is changed.
    config.secrets = vec!["stock_report".into()];
    let worker = s.worker_with("bob", config);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
}

/// Section 3.4: lease clocks stand still while the kernel is down.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_survives_a_kernel_outage_longer_than_the_lease() {
    let mut s = Setup::on_disk().await;
    s.out_task("b", OpenTo::Owner).await;
    let script = format!("sleep 2; exec '{}'", s.world.agents().adapt.display());
    let mut config = s.config("bob", shell(&script));
    config.lease_ttl = Duration::from_millis(600);
    config.renew_interval = Duration::from_millis(100);
    let agent = names::agent("bob");
    let space = Faulty::new(s.handle(&agent), Renewals::Work);
    let worker = s.worker_on(config, space.clone());
    let run = tokio::spawn(async move { worker.work_one(NOW, &token()).await });
    until("the claim", || space.claims.load(Ordering::SeqCst) > 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    s.kernel.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    s.reopen();
    space.reconnect(s.handle(&agent));

    let outcome = run.await.unwrap().unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
    assert!(s.events_of(EventKind::Expired, "task").await.is_empty());
}

/// A failure during an outage is reported when the outage is over, so that the task need not
/// wait for the lease to run out and the reason is known.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_is_reported_once_the_space_answers_again() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let space = Faulty::new(s.handle(&names::agent("bob")), Renewals::Work);
    let harness = MockHarness::from_fn({
        let space = space.clone();
        move |_, _| {
            space.down.store(true, Ordering::SeqCst);
            Vec::new()
        }
    });
    let worker = s.worker_on(s.config("bob", harness), space.clone());
    let run = tokio::spawn(async move { worker.work_one(NOW, &token()).await });
    until("the outage", || space.down.load(Ordering::SeqCst)).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    space.down.store(false, Ordering::SeqCst);
    let outcome = run.await.unwrap().unwrap();
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert_eq!(s.fail_reasons().await, ["the agent changed nothing"]);
    assert_eq!(s.all::<Usage>().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_patch_whose_confirmation_is_lost_is_found_again() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    config.finish_timeout = Duration::from_millis(1500);
    let space = Faulty::new(s.handle(&names::agent("bob")), Renewals::Work);
    // Uses up all the time there is for finishing.
    space.hang_steps.store(1, Ordering::SeqCst);
    let worker = s.worker_on(config, space);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
    assert_eq!(s.all::<Patch>().await.len(), 1);
    assert_eq!(s.all::<Usage>().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_is_recorded_once_even_if_the_patch_is_never_confirmed() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    config.finish_timeout = Duration::from_millis(1500);
    let space = Faulty::new(s.handle(&names::agent("bob")), Renewals::Work);
    space.lose_steps.store(usize::MAX, Ordering::SeqCst);
    let worker = s.worker_on(config, space);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(
        matches!(&outcome, Outcome::Failed { reason, .. } if reason.contains("unknown")),
        "{outcome:?}"
    );
    assert_eq!(s.all::<Patch>().await.len(), 1);
    assert_eq!(s.all::<Usage>().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_in_flight_is_given_back_on_cancellation() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let space = Faulty::new(s.handle(&names::agent("bob")), Renewals::Work);
    space.claim_delay.store(300, Ordering::SeqCst);
    let config = s.config("bob", command(&s.world.agents().adapt));
    let worker = s.worker_on(config, space.clone());
    let cancel = token();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { worker.work_one(NOW, &cancel).await }
    });
    until("the claim", || space.claims.load(Ordering::SeqCst) > 0).await;
    cancel.cancel();
    let outcome = run.await.unwrap().unwrap();
    assert_eq!(outcome, Outcome::Cancelled { task: None });
    let task = &s.all::<Task>().await[0];
    assert!(task.envelope.lease.is_none());
    assert_eq!(task.envelope.attempt, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_whose_answer_is_lost_costs_one_attempt() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let space = Faulty::new(s.handle(&names::agent("bob")), Renewals::Work);
    space.lose_claims.store(1, Ordering::SeqCst);
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    config.lease_ttl = Duration::from_millis(500);
    config.renew_interval = Duration::from_millis(100);
    let worker = s.worker_on(config, space);
    assert!(worker.work_one(NOW, &token()).await.is_err());
    let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
    assert!(matches!(outcome.unwrap(), Outcome::Patched { .. }));
    let taken = s.events_of(EventKind::Taken, "task").await;
    assert_eq!(taken[0].tuple.envelope.attempt, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_limit_does_not_replace_a_longer_one() {
    const HOUR: Duration = Duration::from_secs(3600);
    let s = Setup::new().await;
    let first = s.out_task("b", OpenTo::Owner).await;
    s.out(&first.with_round(2)).await;
    let hit = |after: Duration| HarnessEvent::LimitHit {
        resets_at: Some(chrono::Utc::now() + after),
        kind: LimitKind::UsageLimit,
    };
    // 1: the second worker has claimed; 2: the first one has reported.
    let stage = Arc::new(AtomicUsize::new(0));
    let short = s.worker(
        "bob",
        MockHarness::from_fn({
            let stage = stage.clone();
            move |_, _| {
                stage.store(1, Ordering::SeqCst);
                // Without holding up the runtime, nor for ever if the test has failed.
                tokio::task::block_in_place(|| {
                    for _ in 0..2000 {
                        if stage.load(Ordering::SeqCst) == 2 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                vec![hit(HOUR / 60)]
            }
        }),
    );
    let long = s.worker("bob", MockHarness::from_fn(move |_, _| vec![hit(HOUR)]));
    let run = tokio::spawn(async move { short.work_one(NOW, &token()).await });
    until("the claim", || stage.load(Ordering::SeqCst) == 1).await;
    let a = long.work_one(NOW, &token()).await;
    stage.store(2, Ordering::SeqCst);
    let b = run.await.unwrap();
    for outcome in [a.unwrap(), b.unwrap()] {
        let Outcome::LimitHit { until, .. } = outcome else {
            panic!("{outcome:?}")
        };
        assert!(until > chrono::Utc::now() + HOUR / 2);
    }
    let capacity = s.capacity("bob").await.unwrap();
    assert_eq!(capacity.state, CapacityState::Limit);
    assert!(capacity.resets_at.unwrap() > chrono::Utc::now() + HOUR / 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_is_complete_when_a_run_is_stopped() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let endless = || {
        let mut config = s.config("bob", command(&s.world.agents().noop));
        config.harness = Arc::new(Endless);
        config
    };
    let mut config = endless();
    config.max_wall_clock = Duration::from_millis(700);
    let outcome = s.worker_with("bob", config).work_one(NOW, &token()).await;
    let outcome = outcome.unwrap();
    assert!(
        matches!(&outcome, Outcome::Failed { reason, .. } if reason.contains("wall-clock")),
        "{outcome:?}"
    );

    let cancel = token();
    let worker = s.worker_with("bob", endless());
    let (outcome, ()) = tokio::join!(worker.work_one(Duration::from_secs(10), &cancel), async {
        tokio::time::sleep(Duration::from_millis(1000)).await;
        cancel.cancel();
    });
    assert!(matches!(
        outcome.unwrap(),
        Outcome::Cancelled { task: Some(_) }
    ));
    let usage = s.all::<Usage>().await;
    assert_eq!(usage.len(), 2);
    for u in usage {
        assert_eq!((u.input_tokens, u.output_tokens), (15, 2));
        assert_eq!(u.cost_usd, Some(1.0));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cli_gets_the_fixture_but_no_credentials() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    std::env::set_var("MAS_TOKEN", "space-token-0815");
    std::env::set_var("WORKER_TEST_API_KEY", "planted-value-4711");
    let script = format!(
        "set -eu; test -f \"$MAS_FIXTURE_DIR/contract/inventory.json\"
         test \"$(env | grep -c '^MAS_[A-Z_]*DIR=\\|^MAS_OLD_PATH=')\" = 2
         test -z \"${{MAS_TOKEN-}}${{WORKER_TEST_API_KEY-}}\"
         exec '{}'",
        s.world.agents().adapt.display()
    );
    let mut cli = CliHarness::new(
        "test",
        CommandTemplate {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script],
            max_turns_flag: None,
            max_budget_usd_flag: None,
        },
        CliBilling::Seat,
        Arc::new(|| Box::<PlainTextMapper>::default()),
    );
    for (name, value) in FIXTURE_ENV {
        cli = cli.env(name, value).env_keep(name);
    }
    let mut config = s.config("bob", command(&s.world.agents().noop));
    config.harness = Arc::new(cli);
    let outcome = s.worker_with("bob", config).work_one(NOW, &token()).await;
    let outcome = outcome.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
    let usage = &s.all::<Usage>().await[0];
    assert_eq!(
        (&*usage.mode, &*usage.billing_path),
        ("seat", "subscription")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn works_over_http() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let agent = names::agent("bob");
    let token_text = "a-long-random-token";
    let blobs = mas_server::BlobDir::open(s.world.work_dir().join("server-blobs")).unwrap();
    let entry = mas_server::TokenEntry::new(&agent, token_text);
    let state =
        mas_server::ServerState::new(blobs, &[entry], mas_server::Limits::default()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = mas_server::serve_on(listener, s.kernel.clone(), state).unwrap();
    let client = mas_client::Client::new(&server.url(), token_text).unwrap();
    let mut config = s.config(
        "bob",
        shell(&format!(
            "sleep 0.5; exec '{}'",
            s.world.agents().adapt.display()
        )),
    );
    config.lease_ttl = Duration::from_millis(400);
    config.renew_interval = Duration::from_millis(100);
    let worker = s.worker_on(config, client);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
    assert_eq!(s.all::<Patch>().await.len(), 1);
    assert_eq!(s.all::<Usage>().await.len(), 1);
    assert_eq!(worker.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
}
