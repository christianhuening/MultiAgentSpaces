//! Which patches get to the point where evidence is asked for, and what a rejection does.

mod common;

use std::time::Duration;

use common::*;
use mas_core::{OutOpts, Space, Step, Template, Tuple};
use mas_demo::{names, CONTRACT};
use mas_merge::{reason, MergeConfig, Next, Outcome};
use mas_trust::{sign_statement, Statement};
use mas_vocab::kinds::{
    Change, IssueState, Obligation, ObligationState, Patch, Problem, Rejection, Task, Verdict,
    VerifyRequest,
};
use mas_vocab::{out_kind, Kind, StepExt, DEFAULT_SPACE as DEV};

#[tokio::test]
async fn touching_the_tests_is_rejected_and_the_task_reopened() {
    let b = Bench::expanded().await;
    let original = b.tasks("b").await.remove(0);
    let base = b.head("b").await;
    let id = b.offer("bob", "b", "tests/test_stock_report.py").await;
    let outcome = one(&b.actor("b")).await;
    let next = Next::Reopened { round: 2 };
    assert!(matches!(&outcome, Outcome::Rejected { next: n, .. } if *n == next));
    let detail = rejected(outcome, reason::FORBIDDEN_PATH);
    assert!(detail.contains("tests/test_stock_report.py"), "{detail}");

    assert!(b.all::<Patch>().await.is_empty());
    assert!(b.all::<VerifyRequest>().await.is_empty());
    let rejections = b.all::<Rejection>().await;
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0].patch, id);
    assert_eq!(rejections[0].task, original.key());

    let task = b.tasks("b").await.remove(0);
    assert_eq!((task.round, &task.obligation), (2, &original.obligation));
    assert_eq!(task.base_hint.as_ref(), Some(&base));
    assert_eq!(task.brief.objective, original.brief.objective);
    let told = task.brief.context.last().unwrap();
    assert!(told.content.contains("forbidden-path"), "{told:?}");
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 2));
    assert_eq!(b.head("b").await, base);
}

#[tokio::test]
async fn a_stranger_needs_a_delegation_and_must_stay_within_it() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let d = b.actor("d");

    b.offer("alice", "d", "label_printer/x.py").await;
    let detail = rejected(one(&d).await, reason::AUTHOR_NOT_ADMITTED);
    assert!(detail.contains("no delegation"), "{detail}");

    let dave = b.handle(&names::owner("dave"));
    b.world.delegate(&dave, "d", "alice").await.unwrap();
    b.offer("alice", "d", "setup.py").await;
    let detail = rejected(one(&d).await, reason::AUTHOR_NOT_ADMITTED);
    assert!(
        detail.contains("outside the allowlist: setup.py"),
        "{detail}"
    );

    b.offer("alice", "d", "label_printer/x.py").await;
    assert!(matches!(one(&d).await, Outcome::Merged { .. }));
    assert_eq!(b.obligation("d").await, (ObligationState::Proven, 3));
}

#[tokio::test]
async fn a_forged_delegation_admits_nobody() {
    let b = Bench::expanded().await;
    let mut delegation = b.world.delegation("d", "alice").unwrap();
    let statement = mas_trust::Delegation {
        realm: "d".into(),
        grantee: "alice".into(),
        contract: CONTRACT.into(),
        paths: vec!["**".into()],
        expires_at: chrono::DateTime::from_timestamp(4_102_444_800, 0).unwrap(),
    };
    let statement = Statement::new(statement).unwrap();
    let bobs = b.world.key(&names::owner("bob")).unwrap();
    delegation.envelope = sign_statement(&statement, bobs).unwrap();
    let bob = b.handle(&names::owner("bob"));
    out_kind(&bob, DEV, &delegation).await.unwrap();
    b.offer("alice", "d", "label_printer/x.py").await;
    rejected(one(&b.actor("d")).await, reason::AUTHOR_NOT_ADMITTED);
}

#[tokio::test]
async fn unsigned_and_malformed_patches_are_rejected() {
    let b = Bench::expanded().await;
    let actor = b.actor("b");
    let task = b.tasks("b").await.remove(0);
    let good = b.patch("bob", &task, "stock_report/x.py").await;
    // Mallory's patch under Bob's name.
    let by_carol = b.patch("carol", &task, "stock_report/x.py").await;
    let forged = Patch {
        envelope: by_carol.envelope,
        ..good.clone()
    };
    b.send("carol", &forged, None).await;
    // Bob's envelope with another base.
    let moved = Patch {
        base: b.head("c").await,
        ..good
    };
    b.send("bob", &moved, None).await;
    let nonsense = Tuple::new(DEV, Patch::KIND).field("realm", "b");
    let agent = b.handle(&names::agent("bob"));
    agent.out(nonsense, OutOpts::new()).await.unwrap();

    for _ in 0..3 {
        let outcome = one(&actor).await;
        // They consumed no task, so there is nothing to reopen.
        assert!(
            matches!(&outcome, Outcome::Rejected { next, .. } if *next == Next::Nothing),
            "{outcome:?}"
        );
        rejected(outcome, reason::BAD_SIGNATURE);
    }
    assert_eq!(b.tasks("b").await.len(), 1);
    assert_eq!(b.tasks("b").await[0].round, 1);
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
}

#[tokio::test]
async fn a_patch_that_does_not_apply_is_rejected() {
    use mas_vocab::BlobStore;
    let b = Bench::expanded().await;
    let task = b.tasks("b").await.remove(0);
    let mut patch = b.patch("bob", &task, "stock_report/x.py").await;
    let junk = b.world.blobs().put(b"not a diff").await.unwrap();
    for diff in [junk, mas_trust::Digest::of_bytes("never stored")] {
        let statement = mas_trust::Patch {
            realm: "b".into(),
            base: patch.base.to_string(),
            diff: diff.clone(),
            task: patch.task.clone(),
            author: "bob".into(),
        };
        let key = b.world.key(&names::agent("bob")).unwrap();
        patch.diff = diff;
        patch.envelope = sign_statement(&Statement::new(statement).unwrap(), key).unwrap();
        b.send("bob", &patch, None).await;
        rejected(one(&b.actor("b")).await, reason::DOES_NOT_APPLY);
    }
}

#[tokio::test]
async fn a_patch_for_an_old_base_is_stale() {
    let b = Bench::expanded().await;
    let task = b.tasks("b").await.remove(0);
    let late = b.patch("bob", &task, "stock_report/late.py").await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let runner = b.runner(truth);
    let merged = b.expect_merge("b").await;
    drop(runner);
    b.send("bob", &late, None).await;
    let detail = rejected(one(&b.actor("b")).await, reason::STALE_BASE);
    assert!(detail.contains(merged.as_str()), "{detail}");
    assert_eq!(b.head("b").await, merged);
}

#[tokio::test]
async fn the_last_round_exhausts_the_obligation_and_raises_a_problem() {
    let b = Bench::expanded().await;
    let actor = b.actor("b");
    for round in 1..=3 {
        assert_eq!(b.obligation("b").await, (ObligationState::Open, round));
        assert_eq!(b.tasks("b").await[0].round, round);
        assert!(b.all::<Problem>().await.is_empty());
        b.offer("bob", "b", "tests/cheat.py").await;
        rejected(one(&actor).await, reason::FORBIDDEN_PATH);
    }
    assert_eq!(b.obligation("b").await, (ObligationState::Exhausted, 3));
    assert!(b.tasks("b").await.is_empty());
    let problems = b.all::<Problem>().await;
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].state, IssueState::Open);
    assert!(problems[0].key.starts_with("inventory/"));

    // Later patches cannot revive it.
    let target = b.world.d1().to_owned();
    b.task("b", mas_trust::TaskRole::Adapt, None).await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let outcome = one(&actor).await;
    assert!(matches!(&outcome, Outcome::Rejected { next, .. } if *next == Next::Nothing));
    let detail = rejected(outcome, reason::OBLIGATION_SETTLED);
    assert!(
        detail.contains("exhausted") && detail.contains(&target),
        "{detail}"
    );
}

#[tokio::test]
async fn only_the_provider_may_expand_and_only_its_owner_may_propose() {
    let b = Bench::expanded().await;
    let task = Task {
        role: mas_trust::TaskRole::Expand,
        obligation: None,
        ..b.tasks("b").await[0].item.clone()
    };
    let patch = b.patch("bob", &task, "stock_report/x.py").await;
    b.send("bob", &patch, None).await;
    rejected(one(&b.actor("b")).await, reason::NOT_PROVIDER);

    // A change written by somebody else than the provider's owner counts for nothing.
    let b = Bench::bare(std::sync::Arc::new(mas_kernel::SystemClock::new())).await;
    let mut change: Change = b.world.change();
    change.require.expand.clear();
    let bob = b.handle(&names::owner("bob"));
    out_kind(&bob, DEV, &change).await.unwrap();
    let task = b.world.expand_task();
    let patch = b.patch("alice", &task, "inventory_api/x.py").await;
    b.send("alice", &patch, None).await;
    let _runner = b.runner(truth);
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("no change"), "{why}");
    assert!(b.all::<Verdict>().await.is_empty());
}

/// A patch put off does not hold up the ones behind it.
#[tokio::test]
async fn a_deferred_patch_makes_way() {
    let b = Bench::expanded().await;
    let actor = b.actor_with(MergeConfig {
        retry_after: Duration::from_secs(60),
        evidence_timeout: Duration::from_millis(30),
        ..b.config("b")
    });
    b.offer("bob", "b", "stock_report/x.py").await;
    deferred(one(&actor).await);
    let cancel = Default::default();
    assert_eq!(actor.process_one(NOW, &cancel).await.unwrap(), None);
    let agent = b.handle(&names::agent("bob"));
    let nonsense = Tuple::new(DEV, Patch::KIND).field("realm", "b");
    agent.out(nonsense, OutOpts::new()).await.unwrap();
    rejected(one(&actor).await, reason::BAD_SIGNATURE);
    let left = Template::new(DEV, Patch::KIND).leased(false);
    assert_eq!(agent.scan(&left, 10).await.unwrap().tuples.len(), 1);
}

/// One step can consume one task and offer many patches. Only one of them answers for it.
#[tokio::test]
async fn siblings_reopen_their_task_once() {
    let adapting = Bench::expanded().await;
    let expanding = Bench::proposed().await;
    for (b, person, realm) in [(&adapting, "bob", "b"), (&expanding, "alice", "a")] {
        let agent = b.handle(&names::agent(person));
        let actor = b.actor(realm);
        let lease = Duration::from_secs(60);
        let mine = Task::template().realm(realm);
        for round in 1..=2 {
            let claimed = agent.claim(&mine, lease, NOW).await.unwrap().unwrap();
            let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
            assert_eq!(task.round, round);
            let mut step = Step::new().guard(claimed.consume());
            for i in 0..4 {
                let path = format!("tests/cheat{i}.py");
                let patch = b.patch(person, &task, &path).await;
                step = step.out_kind(DEV, &patch).unwrap();
            }
            agent.step(&step, NOW).await.unwrap().unwrap();
            // An honest worker is fast enough to take the new task in between.
            rejected(one(&actor).await, reason::FORBIDDEN_PATH);
            let again = agent.claim(&mine, lease, NOW).await.unwrap().unwrap();
            for _ in 0..3 {
                let outcome = one(&actor).await;
                assert!(
                    matches!(&outcome, Outcome::Rejected { next, .. } if *next == Next::Nothing),
                    "{outcome:?}"
                );
            }
            let tasks = b.tasks(realm).await;
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].round, round + 1);
            agent.release(again.id(), again.fence, "").await.unwrap();
        }
    }
    assert_eq!(adapting.obligation("b").await, (ObligationState::Open, 3));
}

/// A late rejection must not turn the obligation back.
#[tokio::test]
async fn a_patch_of_an_earlier_round_leaves_the_obligation_alone() {
    let b = Bench::expanded().await;
    let flow = b.handle(names::FLOW);
    b.offer("bob", "b", "tests/cheat.py").await;
    let all = b.all::<Obligation>().await;
    let o = all.iter().find(|o| o.realm == "b").unwrap();
    let moved = Step::new().replace(o, &o.with_round(3)).unwrap();
    flow.step(&moved, NOW).await.unwrap().unwrap();
    let outcome = one(&b.actor("b")).await;
    assert!(matches!(&outcome, Outcome::Rejected { next, .. } if *next == Next::Nothing));
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 3));
    assert!(b.tasks("b").await.is_empty());
}
