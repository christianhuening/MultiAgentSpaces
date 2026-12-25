//! The worker against a real kernel, real repositories and the scripted agents.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use mas_core::{EventKind, OutOpts, Space, Step, Template};
use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld, CONTRACT};
use mas_harness::{
    ApiConfig, ApiHarness, CliBilling, CliHarness, CommandTemplate, Harness, HarnessEvent,
    LimitKind, MockHarness, PlainTextMapper,
};
use mas_trust::{sign_statement, Revocation, Role, Statement, TaskRole, TrustedKey, Verifier};
use mas_vocab::kinds::{
    CapacityState, Delegation, IssueState, OpenTo, Patch, Policy, Problem, Realm, Task,
    TrustPolicy, Usage,
};
use mas_vocab::{out_kind, Git, Kind, DEFAULT_SPACE};
use mas_worker::{test_env, Outcome, Worker, WorkerConfig, WorkerError};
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
    // It is refreshed three times as often as it would end, for as long as the worker is
    // idle, and each refresh stays in the log for ever.
    let ends = capacity.envelope.expires_at.unwrap().0;
    let lasts = ends - capacity.envelope.created_at.0;
    assert!(lasts >= 10 * 60 * 1_000, "{lasts}");
}

/// The space counts failed runs, whichever worker made them, so neither a restart nor a
/// second worker begins at zero.
#[tokio::test(flavor = "multi_thread")]
async fn runs_that_deliver_nothing_use_up_the_task() {
    let s = Setup::new().await;
    let task = s.out_task_after_expand("b").await;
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

/// No patch can prove that it adapted what works already: the tests have to fail before it.
#[tokio::test(flavor = "multi_thread")]
async fn work_that_is_done_already_costs_one_run() {
    let s = Setup::new().await;
    s.push("b", &s.world.agents().adapt);
    let task = s.out_task_after_expand("b").await;
    let key = format!("{CONTRACT}/nothing-to-adapt:{}", task.key());
    // What a stranger says keeps nobody from working, nor from saying the same.
    let theirs = Problem {
        key: key.clone(),
        state: IssueState::Open,
        text: "nothing to do".into(),
    };
    let carol = s.handle(&names::agent("carol"));
    out_kind(&carol, DEFAULT_SPACE, &theirs).await.unwrap();

    let work = || async {
        let worker = s.worker("bob", command(&s.world.agents().noop));
        worker.work_one(NOW, &token()).await.unwrap()
    };
    let outcome = work().await;
    let reason = "there is nothing to adapt, the tests pass already";
    let expected = Outcome::Failed {
        task: task.key(),
        reason: reason.into(),
    };
    assert_eq!(outcome, expected);
    assert_eq!(s.release_reasons().await, [reason]);
    assert!(s.fail_reasons().await.is_empty());
    assert_eq!(s.all::<Usage>().await.len(), 1);
    let mut mine = s.all::<Problem>().await;
    mine.retain(|p| p.envelope.author == names::agent("bob"));
    assert_eq!(mine.len(), 1);
    assert_eq!((&mine[0].key, mine[0].state), (&key, IssueState::Open));
    assert!(
        mine[0].text.contains("--withdraw") && !mine[0].text.contains("retry"),
        "{}",
        mine[0].text
    );
    assert!(mine[0].text.contains("If no other realm depends on"));
    assert!(s.runs("bob").is_empty());

    for _ in 0..3 {
        assert_eq!(work().await, Outcome::Idle);
    }
    let bob = s.handle(&names::owner("bob"));
    let close = Step::new().take(mine[0].this());
    bob.step(&close, NOW).await.unwrap().unwrap();
    assert!(matches!(work().await, Outcome::Failed { .. }));
}

/// What cannot run programs is not told to, and the worker does not run any in its place.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_cannot_run_programs_is_not_told_to() {
    let s = Setup::new().await;
    s.push("b", &s.world.agents().adapt);
    s.out_task_after_expand("b").await;
    let agent = MockHarness::from_fn(|brief, workspace| {
        let told = brief.constraints.iter().any(|c| c.contains("check.py"));
        assert!(!told && !workspace.join("../check.py").exists());
        assert!(workspace.join("../fixture").exists());
        Vec::new()
    });
    let config = WorkerConfig {
        harness: Arc::new(Blind(agent)),
        ..s.config("bob", command(&s.world.agents().noop))
    };
    let outcome = s
        .worker_with("bob", config)
        .work_one(NOW, &token())
        .await
        .unwrap();
    assert!(
        matches!(&outcome, Outcome::Failed { reason, .. } if reason == "the agent changed nothing"),
        "{outcome:?}"
    );
    assert!(s.all::<Problem>().await.is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_worker_gives_the_task_back() {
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
    // Somebody who stops his worker neither blocks the task nor uses up its attempts.
    assert_eq!(s.release_reasons().await, vec!["the worker is stopping"]);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(s.capacity("bob").await.is_none(), "presence must end");
    let second = s.worker("bob", command(&s.world.agents().adapt));
    let outcome = second.work_one(NOW, &token()).await;
    assert!(matches!(outcome.unwrap(), Outcome::Patched { .. }));
    let taken = s.events_of(EventKind::Taken, "task").await;
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].tuple.envelope.attempt, 0);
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

/// A patch that touches anything else is turned down by the merge actor, and the agent would
/// never know why. An owner may change everything.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegate_is_told_which_files_he_may_change() {
    let s = Setup::new().await;
    let dave = s.handle(&names::owner("dave"));
    s.world.delegate(&dave, "d", "alice").await.unwrap();
    for (person, open_to) in [("alice", OpenTo::Delegates), ("bob", OpenTo::Owner)] {
        let realm = if person == "alice" { "d" } else { "b" };
        s.out_task(realm, open_to).await;
        let told = Arc::new(Mutex::new(Vec::new()));
        let agent = {
            let told = told.clone();
            MockHarness::from_fn(move |brief, _| {
                *told.lock().unwrap() = brief.constraints.clone();
                Vec::new()
            })
        };
        let mut config = s.config(person, agent);
        config.verifier = Some(s.world.verifier().clone());
        let outcome = s.worker_with(person, config).work_one(NOW, &token()).await;
        assert!(matches!(outcome.unwrap(), Outcome::Failed { .. }));
        let told = told.lock().unwrap();
        assert!(!told.is_empty());
        let rules: Vec<_> = told.iter().filter(|c| c.contains("allows you")).collect();
        if person == "bob" {
            assert!(rules.is_empty(), "{rules:?}");
            continue;
        }
        assert_eq!(rules.len(), 1, "{told:?}");
        let paths = &s.world.realm("d").unwrap().source_paths;
        assert!(!paths.is_empty());
        for path in paths {
            assert!(rules[0].contains(&format!("`{path}`")), "{rules:?}");
        }
    }
}

/// Dave has delegated the same work to alice, but in another space with the same root key
/// and the same keys.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegation_for_another_space_is_ignored() {
    let s = Setup::new().await;
    s.out_task("d", OpenTo::Delegates).await;
    let dir = tempfile::tempdir().unwrap();
    let options = DemoOptions {
        space_id: "elsewhere".into(),
        ..DemoOptions::default()
    };
    let there = DemoWorld::create(&repo_fixtures_dir(), dir.path(), options)
        .await
        .unwrap();
    assert_eq!(there.root_public(), s.world.root_public());
    let mut config = s.config("alice", command(&s.world.agents().adapt));
    config.verifier = Some(s.world.verifier().clone());
    let alice = s.worker_with("alice", config);
    let dave = s.handle(&names::owner("dave"));
    there.delegate(&dave, "d", "alice").await.unwrap();
    assert_eq!(alice.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);

    let genuine = s.world.delegation("d", "alice").unwrap();
    let genuine = genuine.to_tuple(DEFAULT_SPACE).unwrap();
    dave.out(genuine, OutOpts::new()).await.unwrap();
    let outcome = alice.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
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

/// Whatever strangers write about the realm: another repository, work of their own, or a
/// delegation that its owner has withdrawn.
#[tokio::test(flavor = "multi_thread")]
async fn tuples_of_strangers_start_no_work() {
    let s = Setup::new().await;
    let config = |person: &str| {
        let mut config = s.config(person, command(&s.world.agents().adapt));
        config.verifier = Some(s.world.verifier().clone());
        config
    };
    let carol = s.handle(&names::owner("carol"));
    let own = s.world.realm("b").unwrap().tuple.clone();
    let moved = Realm {
        owner: "carol".into(),
        repo_url: s.world.realm("c").unwrap().tuple.repo_url.clone(),
        ..own
    };
    let gone = Step::new()
        .take(Realm::template().realm("b").into())
        .out(moved.to_tuple(DEFAULT_SPACE).unwrap());
    // The genuine one comes second.
    carol.step(&gone, NOW).await.unwrap().unwrap();
    let genuine = s.world.realm("b").unwrap().tuple.clone();
    out_kind(&s.handle(&names::owner("bob")), DEFAULT_SPACE, &genuine)
        .await
        .unwrap();

    let task = s.out_task("b", OpenTo::Owner).await;
    let theirs = Task {
        contract: "theirs".into(),
        obligation: None,
        ..task.clone()
    };
    out_kind(&carol, DEFAULT_SPACE, &theirs).await.unwrap();
    let bob = s.worker_with("bob", config("bob"));
    let outcome = bob.work_one(NOW, &token()).await.unwrap();
    assert!(
        matches!(&outcome, Outcome::Patched { task: t, .. } if *t == task.key()),
        "{outcome:?}"
    );
    let patch = s.all::<Patch>().await.remove(0);
    assert_eq!(patch.base, s.world.realm("b").unwrap().head);

    let bob = s.worker_with(
        "bob",
        WorkerConfig {
            patch_wait: NOW,
            ..config("bob")
        },
    );
    assert_eq!(bob.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);

    s.out_task("d", OpenTo::Delegates).await;
    let delegation = s.world.delegation("d", "alice").unwrap();
    let alice = s.handle(&names::owner("alice"));
    out_kind(&alice, DEFAULT_SPACE, &delegation).await.unwrap();
    let alice = s.worker_with("alice", config("alice"));
    assert_eq!(alice.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_trust_policy_is_followed() {
    let s = Setup::new().await;
    let dave = s.handle(&names::owner("dave"));
    s.world.delegate(&dave, "d", "alice").await.unwrap();
    let mut config = s.config("alice", command(&s.world.agents().adapt));
    config.verifier = Some(s.world.verifier().clone());
    let alice = s.worker_with("alice", config);
    assert_eq!(alice.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);

    let mut trust = s.world.verifier().trust_policy().clone();
    trust.version += 1;
    trust.revoked.push(Revocation {
        key_id: s.world.key(&names::owner("dave")).unwrap().key_id(),
        distrust_from_rev: 1,
    });
    let version = trust.version;
    let root = s.world.key(names::ROOT).unwrap();
    let envelope = sign_statement(&Statement::new(trust).unwrap(), root).unwrap();
    let policy = TrustPolicy { version, envelope };
    out_kind(&s.handle(names::ADMIN), DEFAULT_SPACE, &policy)
        .await
        .unwrap();
    s.out_task("d", OpenTo::Delegates).await;
    assert_eq!(alice.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
}

/// Bob's profile names a realm whose owner does not take his patches, or not any more. Every
/// one would be turned down and the task put out again, until his money is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_realm_that_turns_the_person_away_gets_no_work_from_him() {
    let s = Setup::new().await;
    let task = s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    config.verifier = Some(s.world.verifier().clone());
    // Does not wait for a verdict on the last patch.
    config.patch_wait = Duration::from_millis(1);
    let bob = s.worker_with("bob", config);
    let owner = s.handle(&names::owner("bob"));
    let policy = |version, patch_from: &str| {
        let own = &s.world.realm("b").unwrap().policy;
        let policy = mas_trust::Policy {
            version,
            patch_from: vec![patch_from.into()],
            ..own.clone()
        };
        let key = s.world.key(&names::owner("bob")).unwrap();
        Policy::sign(&policy, key).unwrap()
    };
    out_kind(&owner, DEFAULT_SPACE, &policy(7, "carol"))
        .await
        .unwrap();
    assert_eq!(bob.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);

    // Unless he is asked to help out.
    s.world.delegate(&owner, "b", "bob").await.unwrap();
    assert_eq!(bob.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
    let old = &s.all::<Task>().await[0];
    let flow = s.handle(names::FLOW);
    mas_vocab::transition(&flow, old, &task.opened_to_delegates(), NOW)
        .await
        .unwrap()
        .unwrap();
    let patched = |outcome: &Outcome| matches!(outcome, Outcome::Patched { .. });
    let outcome = bob.work_one(NOW, &token()).await.unwrap();
    assert!(patched(&outcome), "{outcome:?}");

    let gone = Step::new()
        .take(Delegation::template().into())
        .out(policy(8, "bob").to_tuple(DEFAULT_SPACE).unwrap());
    owner.step(&gone, NOW).await.unwrap().unwrap();
    s.out(&task.with_round(2)).await;
    // The same patch, so it is not offered twice. But he is at work again.
    let outcome = bob.work_one(NOW, &token()).await.unwrap();
    assert_ne!(outcome, Outcome::Idle);
}

/// What a worker signs with a key that does not count is not worth anything either.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_valid_key_no_work_is_begun() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let world = &s.world;
    let trust = world.verifier().trust_policy();
    let own = world.key(&names::agent("bob")).unwrap();
    let ran = |change: &dyn Fn(&mut mas_trust::TrustPolicy)| {
        let mut trust = trust.clone();
        change(&mut trust);
        let root = world.key(names::ROOT).unwrap();
        let envelope = sign_statement(&Statement::new(trust).unwrap(), root).unwrap();
        let verifier = Verifier::new(world.root_public(), world.space_id(), &envelope).unwrap();
        let mut config = s.config("bob", command(&world.agents().adapt));
        config.verifier = Some(verifier);
        let bob = s.worker_with("bob", config);
        async move { bob.work_one(NOW, &token()).await.unwrap() != Outcome::Idle }
    };
    let id = own.key_id();
    let of_bob = |trust: &mut mas_trust::TrustPolicy, change: &dyn Fn(&mut TrustedKey)| {
        // Newer than the one in the space.
        trust.version += 1;
        let mut keys = trust.keys.iter_mut();
        change(keys.find(|k| k.key_id == id).unwrap());
    };
    let gone = |trust: &mut mas_trust::TrustPolicy| {
        trust.version += 1;
        trust.keys.retain(|k| k.key_id != id);
    };
    assert!(!ran(&gone).await, "missing");
    let past = chrono::DateTime::from_timestamp(1, 0);
    let expired = |t: &mut _| of_bob(t, &|k| k.not_after = past);
    assert!(!ran(&expired).await, "expired");
    let others = |t: &mut _| of_bob(t, &|k| k.subject = "carol".into());
    assert!(!ran(&others).await, "of somebody else");
    let revoked = |trust: &mut mas_trust::TrustPolicy| {
        trust.version += 1;
        trust.revoked.push(Revocation {
            key_id: id.clone(),
            distrust_from_rev: 1_000_000,
        });
    };
    assert!(!ran(&revoked).await, "revoked");
    assert!(ran(&|_| {}).await);
}

/// Two changes at once: the second patch would be made for a commit that the first is about
/// to replace.
#[tokio::test(flavor = "multi_thread")]
async fn a_patch_that_is_being_judged_holds_back_the_next() {
    let s = Setup::new().await;
    let first = s.out_task("b", OpenTo::Owner).await;
    let second = Task {
        contract: "other".into(),
        obligation: None,
        ..first.clone()
    };
    s.out(&second).await;
    let work = |config: WorkerConfig| {
        let worker = s.worker_with("bob", config);
        async move { worker.work_one(NOW, &token()).await.unwrap() }
    };
    let adapt = || s.config("bob", shell("echo $$ > stamp"));
    assert!(matches!(work(adapt()).await, Outcome::Patched { .. }));
    assert_eq!(work(adapt()).await, Outcome::Idle);
    // Not for ever, though.
    let impatient = WorkerConfig {
        patch_wait: Duration::from_millis(1),
        ..adapt()
    };
    let outcome = work(impatient).await;
    assert!(
        matches!(&outcome, Outcome::Patched { task, .. } if *task == second.key()),
        "{outcome:?}"
    );
    // Nor once the patches are decided.
    let third = Task {
        contract: "third".into(),
        ..second
    };
    s.out(&third).await;
    assert_eq!(work(adapt()).await, Outcome::Idle);
    // As long as the merge actor holds a patch, it is being judged.
    let merge = s.handle(&names::merge_actor("b"));
    let any = Patch::template().into();
    let claim = || merge.claim(&any, Duration::from_secs(60), NOW);
    let held = claim().await.unwrap().unwrap();
    let impatient = || WorkerConfig {
        patch_wait: Duration::from_millis(1),
        ..adapt()
    };
    assert_eq!(work(impatient()).await, Outcome::Idle);
    merge.release(held.id(), held.fence, "").await.unwrap();
    while let Some(patch) = claim().await.unwrap() {
        let decided = Step::new().consume(patch.id(), patch.fence);
        merge.step(&decided, NOW).await.unwrap().unwrap();
    }
    assert!(matches!(work(adapt()).await, Outcome::Patched { .. }));
}

/// Whatever the second worker did would have to be done again once the first patch is merged.
#[tokio::test(flavor = "multi_thread")]
async fn workers_of_one_person_do_not_share_a_realm() {
    let s = Setup::new().await;
    let first = s.out_task("b", OpenTo::Owner).await;
    let second = Task {
        contract: "other".into(),
        obligation: None,
        ..first.clone()
    };
    s.out(&second).await;
    let adapt = || s.config("bob", command(&s.world.agents().adapt));
    let space = Faulty::new(s.handle(&names::agent("bob")), Renewals::Work);
    // Both look while both tasks are free, and the other one is faster.
    let its = s.all::<Task>().await.pop().unwrap();
    *space.rival.lock().unwrap() = Some(its.this());
    let worker = Worker::new(adapt(), space, s.blobs()).unwrap();
    assert_eq!(worker.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
    let reasons = s.release_reasons().await;
    assert!(
        matches!(&reasons[..], [r] if r.contains("another worker of the same person")),
        "{reasons:?}"
    );
    // This one sees it at once.
    let late = s.worker_with("bob", adapt());
    assert_eq!(late.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
    assert_eq!(s.release_reasons().await.len(), 1);
    assert!(s.all::<Usage>().await.is_empty());

    let tasks = s.all::<Task>().await;
    let held: Vec<_> = tasks
        .iter()
        .filter_map(|t| t.envelope.lease.as_ref().map(|l| (t.id(), l.fence)))
        .collect();
    assert_eq!(held.len(), 1);
    let agent = s.handle(&names::agent("bob"));
    agent.release(held[0].0, held[0].1, "").await.unwrap();
    let outcome = late.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
}

/// Dave has taken the delegation back by which another worker of alice got its task. It is at
/// work in the realm all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_held_without_a_delegation_keeps_the_realm_busy() {
    let s = Setup::new().await;
    let task = s.out_task("d", OpenTo::Delegates).await;
    let other = Task {
        contract: "other".into(),
        obligation: None,
        ..task
    };
    s.out(&other).await;
    let alice = s.handle(&names::agent("alice"));
    let held = Task::template().contract("other");
    let lease = Duration::from_secs(60);
    alice.claim(&held, lease, NOW).await.unwrap().unwrap();
    let dave = s.handle(&names::owner("dave"));
    s.world.delegate(&dave, "d", "alice").await.unwrap();

    let second = s.worker("alice", command(&s.world.agents().adapt));
    let outcome = second.work_one(Duration::from_millis(300), &token()).await;
    assert_eq!(outcome.unwrap(), Outcome::Idle);
    assert_eq!(s.release_reasons().await.len(), 0);
}

/// Tests that do not run say nothing, neither that there is nothing to adapt nor that a
/// change is right.
#[tokio::test(flavor = "multi_thread")]
async fn tests_that_are_all_skipped_do_not_pass() {
    let none = "rm -r tests; mkdir tests; touch tests/__init__.py";
    let skipped = "for t in tests/test_*.py; do
           { echo 'import unittest'; echo 'raise unittest.SkipTest(\"later\")'; cat $t; } > new
           mv new $t
         done";
    for edit in [skipped, none] {
        let s = Setup::new().await;
        s.push_script("b", edit);
        s.out_task_after_expand("b").await;
        let agent = shell(
            "set +e; python3 ../check.py > ../said; test $? = 5 || exit 1
             grep -q 'nothing was tested' ../said",
        );
        let outcome = s.worker("bob", agent).work_one(NOW, &token()).await;
        let why = "no test shows whether there is anything to adapt";
        assert!(
            matches!(outcome.as_ref().unwrap(), Outcome::Failed { reason, .. } if reason == why),
            "{outcome:?}"
        );
        let problems = s.all::<Problem>().await;
        let text = &problems[0].text;
        assert!(
            text.contains("were skipped") && !text.contains("pass with"),
            "{text}"
        );
    }
}

/// Tests in any language can call `kubectl`, which works on the cluster that the person
/// happens to look at. The agent's own programs see the same as what the worker runs in its
/// place.
#[tokio::test(flavor = "multi_thread")]
async fn no_test_finds_the_persons_cluster_by_accident() {
    std::env::set_var("KUBECONFIG", "/home/somebody/.kube/config");
    let test = "import os, unittest
class Environment(unittest.TestCase):
    def test_it(self):
        with open(os.environ['NOTED'], 'a') as file:
            file.write(os.environ.get('KUBECONFIG', 'none') + '\\n')";
    let edit = format!("cat > tests/test_environment.py <<'EOF'\n{test}\nEOF");
    for (theirs, seen) in [(None, "/dev/null"), (Some("/their/own"), "/their/own")] {
        let s = Setup::new().await;
        s.push_script("b", &edit);
        s.out_task_after_expand("b").await;
        let noted = s.dir.path().join("noted");
        let mut test_env = vec![("NOTED".to_owned(), noted.display().to_string())];
        test_env.extend(theirs.map(|path| ("KUBECONFIG".to_owned(), path.to_owned())));
        let work = |script: &str| {
            let config = WorkerConfig {
                test_env: test_env.iter().cloned().collect(),
                ..s.config("bob", shell(script))
            };
            let worker = s.worker_with("bob", config);
            // A failed attempt keeps the task away for a moment.
            let wait = Duration::from_secs(10);
            async move { worker.work_one(wait, &token()).await.unwrap() }
        };
        let read = || std::fs::read_to_string(&noted).unwrap();
        // The worker runs the tests itself, without the old behaviour.
        assert!(matches!(work("").await, Outcome::Failed { .. }));
        assert_eq!(read(), format!("{seen}\n"));
        let script = "echo \"$KUBECONFIG\" > \"$NOTED\"; echo x > notes.txt";
        let outcome = work(script).await;
        assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
        assert_eq!(read(), format!("{seen}\n"));
    }
}

/// The program that runs the tests of a repository in Python lets them have the environment of
/// whoever starts it, except for what leads to a cluster, whatever an agent has set for itself.
#[tokio::test(flavor = "multi_thread")]
async fn tests_in_python_find_nothing_in_the_home_directory_but_packages() {
    let test = "import json, os, unittest
try:
    import package_of_the_person as package
except ImportError:
    package = None
class Environment(unittest.TestCase):
    def test_it(self):
        env, home = os.environ, os.path.expanduser('~')
        names = ['KUBECONFIG', 'KUBERNETES_SERVICE_HOST', 'KUBERNETES_SERVICE_PORT', 'ASSETS', 'OTHER']
        seen = [env.get(name) for name in names]
        seen += [os.path.realpath(home), os.listdir(home), package is not None]
        # Not in the home directory of whoever runs these tests, should this go wrong.
        if os.path.basename(home).startswith('home-'):
            os.makedirs(os.path.join(home, '.kube'))
        with open(env['NOTED'], 'a') as file:
            file.write(json.dumps(seen) + '\\n')";
    let edit = format!("cat > tests/test_environment.py <<'EOF'\n{test}\nEOF");
    let s = Setup::new().await;
    s.push_script("b", &edit);
    s.out_task_after_expand("b").await;
    let noted = s.dir.path().join("noted");
    let home = s.dir.path().join("home");
    let as_a_person = format!(
        "set -e; export HOME='{}' OTHER=theirs
         export KUBECONFIG=\"$HOME/.kube/config\"
         export KUBERNETES_SERVICE_HOST=10.0.0.1 KUBERNETES_SERVICE_PORT=443
         packages=$(python3 -m site --user-site || true)
         mkdir -p \"$packages\"; touch \"$packages/package_of_the_person.py\" \"$HOME/x\"
         python3 ../check.py || true
         test -z \"$(ls .. | grep home)\"; echo x > notes.txt",
        home.display()
    );
    let run = std::fs::canonicalize(s.dir.path()).unwrap();
    for (script, other, theirs) in [("", None, false), (&*as_a_person, Some("theirs"), true)] {
        let config = WorkerConfig {
            test_env: [
                ("NOTED".to_owned(), noted.display().to_string()),
                ("ASSETS".to_owned(), "/opt/\"assets\"".to_owned()),
            ]
            .into(),
            ..s.config("bob", shell(script))
        };
        let worker = s.worker_with("bob", config);
        // A failed attempt keeps the task away for a moment.
        let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
        let outcome = outcome.unwrap();
        assert_eq!(
            matches!(outcome, Outcome::Patched { .. }),
            theirs,
            "{outcome}"
        );
        let text = std::fs::read_to_string(&noted).unwrap();
        std::fs::remove_file(&noted).unwrap();
        // An agent runs them with the old behaviour as well.
        assert_eq!(text.lines().count(), 1 + usize::from(theirs), "{text}");
        for line in text.lines() {
            let seen: Vec<serde_json::Value> = serde_json::from_str(line).unwrap();
            let expected = serde_json::json!(["/dev/null", null, null, "/opt/\"assets\"", other]);
            assert_eq!(serde_json::json!(seen[..5]), expected);
            let home = Path::new(seen[5].as_str().unwrap());
            assert!(home.starts_with(run.join("runs/bob")), "{home:?}");
            let name = home.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("home-"), "{home:?}");
            assert_eq!(seen[6..], [serde_json::json!([]), theirs.into()]);
        }
    }
    assert!(!home.join(".kube").exists());
}

/// What the go command leaves behind can be something that is wanted elsewhere: here it would
/// be the input of a program that reads such records.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_taken_for_a_leftover_of_go_in_a_repository_in_python() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let script = "printf 'mode: set\\nexample.com/x/y.go:3.24,5.2 1 0\\n' > sample.out
         echo 'use ../x' > go.work; touch .x.swp";
    let outcome = s.worker("bob", shell(script)).work_one(NOW, &token()).await;
    assert!(matches!(outcome.unwrap(), Outcome::Patched { .. }));
    let patch = &s.all::<Patch>().await[0];
    assert_eq!(patch.touched, ["go.work", "sample.out"]);
    assert_eq!(
        patch.summary,
        "Left out of the patch: .x.swp (an editor's swap file)."
    );
}

/// Many repositories have the scripts of their build in a submodule, and notes for agents under
/// several names.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_may_have_submodules_and_links() {
    let s = Setup::new().await;
    let entry = format!("160000,{},hack/common", "1".repeat(40));
    s.push_script(
        "b",
        &format!(
            "ln -s README.md AGENTS.md; ln -s /etc/hosts hosts; echo read > README.md
             mkdir -p hack/common; git add -A; git update-index --add --cacheinfo {entry}"
        ),
    );
    s.out_task("b", OpenTo::Owner).await;
    let script = "set -e; test \"$(cat AGENTS.md)\" = read; echo more >> AGENTS.md
         test -z \"$(ls hack/common)\"
         git init -q hack/common; echo x > hack/common/Taskfile.yaml";
    let agent = MockHarness::from_fn(move |brief, workspace| {
        // A patch that does not respect that is lost, and the work that it took.
        for told in [
            "The submodule hack/common is empty",
            "This repository has symbolic links. A patch cannot add or change one,",
        ] {
            let is_there = brief.constraints.iter().any(|c| c.contains(told));
            assert!(is_there, "{told}: {brief:?}");
        }
        let done = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .current_dir(workspace)
            .status();
        assert!(done.unwrap().success());
        Vec::new()
    });
    let outcome = s.worker("bob", agent).work_one(NOW, &token()).await;
    assert!(
        matches!(outcome, Ok(Outcome::Patched { .. })),
        "{outcome:?}"
    );
    let patch = &s.all::<Patch>().await[0];
    assert_eq!(patch.touched, ["README.md"]);
    let says = "Left out of the patch: hack/common (a submodule, which no patch changes).";
    assert_eq!(patch.summary, says);

    // Whoever gets the task again is told what was wrong.
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let script = "ln -s README.md NOTES.md";
    let outcome = s.worker("bob", shell(script)).work_one(NOW, &token()).await;
    assert!(matches!(outcome, Ok(Outcome::Failed { .. })), "{outcome:?}");
    let why = &s.fail_reasons().await[0];
    assert!(
        why.contains("NOTES.md") && why.contains("a patch cannot add"),
        "{why}"
    );
}

/// An agent whose CLI lets it start `python3` and nothing else can still run the tests as the
/// runner will.
#[tokio::test(flavor = "multi_thread")]
async fn the_agent_is_told_how_to_test_and_can() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    // Runs the script if the brief says how to test, and expects this output of it.
    let agent = |script: String| {
        MockHarness::from_fn(move |brief, workspace| {
            let told = "run `python3 ../check.py`";
            let told = brief.constraints.iter().any(|c| c.contains(told));
            assert!(told, "{brief:?}");
            let done = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .current_dir(workspace)
                .status();
            match done.unwrap().success() {
                true => Vec::new(),
                false => vec![HarnessEvent::Failed {
                    error: "script".into(),
                }],
            }
        })
    };
    let script = "set -eu
         python3 ../check.py > proof
         grep -q MAS_OLD_PATH=on proof; grep -q MAS_OLD_PATH=off proof
         grep -q 'all passed' proof
         echo 'raise KeyError' >> stock_report/__init__.py
         if python3 ../check.py > /dev/null; then exit 1; fi";
    let outcome = s.worker("bob", agent(script.into()));
    let outcome = outcome.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");

    // The provider is its own provider.
    let task = Task {
        role: TaskRole::Expand,
        realm: "a".into(),
        obligation: None,
        fixture: None,
        ..s.task("a", OpenTo::Owner)
    };
    s.out(&task).await;
    let expand = s.world.agents().expand.display().to_string();
    let script = format!(
        "set -eu; '{expand}'
         python3 ../check.py > proof; grep -q MAS_OLD_PATH=on proof
         if grep -q MAS_OLD_PATH=off proof; then exit 1; fi"
    );
    let outcome = s.worker("alice", agent(script));
    let outcome = outcome.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
}

/// Go's build cache does not notice that a C header in another directory has changed, and would give
/// the next task what it has compiled for this one.
#[tokio::test(flavor = "multi_thread")]
async fn no_run_is_where_another_was() {
    let s = Setup::new().await;
    s.out_task_after_expand("b").await;
    let places = s.dir.path().join("places");
    let agent = format!("pwd >> '{}'", places.display());
    for _ in 0..2 {
        let worker = s.worker("bob", shell(&agent));
        let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
        let outcome = outcome.unwrap();
        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    }
    let places = std::fs::read_to_string(&places).unwrap();
    let places: Vec<_> = places.lines().collect();
    assert_eq!(places.len(), 2);
    assert_ne!(places[0], places[1]);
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
async fn a_role_can_have_a_harness_of_its_own() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let mut config = s.config("bob", command(&s.world.agents().noop));
    let adapt = command(&s.world.agents().adapt).usage(7, 3);
    config
        .harness_by_role
        .insert(TaskRole::Adapt, Arc::new(adapt));
    let worker = s.worker_with("bob", config);
    let outcome = worker.work_one(NOW, &token()).await.unwrap();
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome:?}");
    assert_eq!(s.all::<Usage>().await[0].input_tokens, 7);

    // One worker, one capacity.
    let mut config = s.config("bob", command(&s.world.agents().noop));
    let paid = CliHarness::claude("/bin/false", CliBilling::Seat);
    config
        .harness_by_role
        .insert(TaskRole::Adapt, Arc::new(paid));
    let space = Arc::new(s.handle(&names::agent("bob")));
    let refused = Worker::new(config, space, s.blobs());
    assert!(matches!(refused, Err(WorkerError::Config(_))));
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
    let mut config = s.config("bob", command(&s.world.agents().adapt));
    config.patch_wait = NOW;
    let worker = s.worker_with("bob", config);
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

/// Neither the task it would give back nor the usage it would record keeps a worker from
/// stopping when nobody answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_space_that_hangs_does_not_keep_the_worker_from_stopping() {
    let s = Setup::new().await;
    s.out_task("b", OpenTo::Owner).await;
    let space = Faulty::new(s.handle(&names::agent("bob")), Renewals::Work);
    let mut config = s.config("bob", command(&s.world.agents().noop));
    config.harness = Arc::new(Endless);
    let worker = s.worker_on(config, space.clone());
    let cancel = token();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { worker.work_one(NOW, &cancel).await }
    });
    until("the claim", || space.claims.load(Ordering::SeqCst) > 0).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    space.hangs.store(true, Ordering::SeqCst);
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(8), run).await;
    let outcome = outcome.unwrap().unwrap().unwrap();
    assert!(matches!(outcome, Outcome::Cancelled { .. }), "{outcome:?}");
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
    // Two realms, as a person's workers do not work in one at the same time.
    s.out_task("b", OpenTo::Owner).await;
    s.out_task("c", OpenTo::Owner).await;
    let worker = |harness| {
        let config = WorkerConfig {
            realms: vec!["b".into(), "c".into()],
            ..s.config("bob", harness)
        };
        s.worker_with("bob", config)
    };
    let hit = |after: Duration| HarnessEvent::LimitHit {
        resets_at: Some(chrono::Utc::now() + after),
        kind: LimitKind::UsageLimit,
    };
    // 1: the second worker has claimed; 2: the first one has reported.
    let stage = Arc::new(AtomicUsize::new(0));
    let short = worker(MockHarness::from_fn({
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
    }));
    let long = worker(MockHarness::from_fn(move |_, _| vec![hit(HOUR)]));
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
    for (name, value) in test_env(TaskRole::Adapt) {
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
