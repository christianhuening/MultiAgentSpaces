//! Crashes, races and the reconciler.

mod common;

use std::ops::ControlFlow::Continue;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::*;
use mas_core::{Space, Step, Template};
use mas_demo::names;
use mas_kernel::ManualClock;
use mas_merge::{reason, Checkpoint, MergeConfig, MergeError, Outcome, Report};
use mas_vocab::kinds::{MergeIntent, Obligation, ObligationState, Patch, Rejection, Verdict};
use mas_vocab::{out_kind, CommitId, StepExt};
use tokio_util::sync::CancellationToken;

/// Lets an actor for realm b crash at a checkpoint on a patch by bob. Its lease runs out
/// soon after.
async fn crash(b: &Bench, at: Checkpoint) -> u64 {
    let id = b.offer("bob", "b", "stock_report/x.py").await;
    let config = MergeConfig {
        lease: Duration::from_millis(300),
        ..b.config("b")
    };
    let actor = crash_at(b.actor_with(config), at);
    let result = actor.process_one(NOW, &CancellationToken::new()).await;
    assert!(
        matches!(&result, Err(MergeError::Stopped(c)) if *c == at),
        "{result:?}"
    );
    id
}

/// Reconciles as a fresh process would until there is something to report.
async fn reconcile(b: &Bench) -> Report {
    let actor = b.actor("b");
    for _ in 0..200 {
        let mut reports = actor.reconcile(&CancellationToken::new()).await.unwrap();
        if let Some(report) = reports.pop() {
            assert!(reports.is_empty());
            return report;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nothing to reconcile");
}

async fn merged_once(b: &Bench, candidate: &CommitId) {
    assert_eq!(b.head("b").await, *candidate);
    assert_eq!(b.moves("b"), 1);
    let records = b.records("b").await;
    assert_eq!(records.len(), 1);
    records[0].verify(b.world.verifier()).unwrap();
    assert_eq!(b.obligation("b").await.0, ObligationState::Proven);
    assert!(b.all::<Patch>().await.is_empty());
    assert!(b.all::<Rejection>().await.is_empty());
    // And nothing is left to do.
    let actor = b.actor("b");
    let cancel = CancellationToken::new();
    assert_eq!(actor.reconcile(&cancel).await.unwrap(), []);
    assert_eq!(actor.process_one(NOW, &cancel).await.unwrap(), None);
    assert_eq!(b.moves("b"), 1);
}

#[tokio::test]
async fn a_crash_after_the_decision_is_repaired_by_the_reconciler() {
    for at in [Checkpoint::Decided, Checkpoint::Pushed] {
        let (b, clock) = Bench::manual().await;
        let _runner = b.runner(truth);
        let patch = crash(&b, at).await;
        assert_eq!(b.moves("b"), usize::from(at == Checkpoint::Pushed));
        assert!(b.records("b").await.is_empty());
        // While the lease lasts, the merge could still be in progress.
        let early = b.actor("b").reconcile(&CancellationToken::new()).await;
        assert_eq!(early.unwrap(), []);
        clock.advance(Duration::from_secs(60));
        b.kernel.tick().await.unwrap();
        clock.advance(Duration::from_secs(1));

        let report = reconcile(&b).await;
        assert_eq!(report.patch, patch);
        let Outcome::Merged { candidate } = report.outcome else {
            panic!("{:?}", report.outcome)
        };
        merged_once(&b, &candidate).await;
    }
}

/// The patch may be claimed again before a reconciler gets to it.
#[tokio::test]
async fn a_crashed_merge_is_also_finished_when_the_patch_is_claimed_again() {
    for at in [
        Checkpoint::Published,
        Checkpoint::Requested,
        Checkpoint::Decided,
        Checkpoint::Pushed,
    ] {
        let b = Bench::expanded().await;
        let _runner = b.runner(truth);
        crash(&b, at).await;
        let report = b
            .actor("b")
            .process_one(Duration::from_secs(10), &CancellationToken::new())
            .await;
        let report = report.unwrap().expect("the patch again");
        let Outcome::Merged { candidate } = report.outcome else {
            panic!("{at:?}: {:?}", report.outcome)
        };
        merged_once(&b, &candidate).await;
    }
}

/// Runs git in realm b's repository, as somebody outside would.
fn git(b: &Bench, args: &[&str]) -> String {
    let url = &b.world.realm("b").unwrap().tuple.repo_url;
    let out = Command::new("git")
        .arg("-C")
        .arg(url.as_str())
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(["AUTHOR", "COMMITTER"].map(|w| (format!("GIT_{w}_NAME"), "x")))
        .envs(["AUTHOR", "COMMITTER"].map(|w| (format!("GIT_{w}_EMAIL"), "x@x")))
        .envs(["AUTHOR", "COMMITTER"].map(|w| (format!("GIT_{w}_DATE"), "@1800000000 +0000")))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Moves realm b's branch by a commit on top of `parent`.
fn push_on_top(b: &Bench, parent: &CommitId) -> CommitId {
    let tree = format!("{parent}^{{tree}}");
    let new = git(b, &["commit-tree", &tree, "-p", parent.as_str(), "-m", "x"]);
    git(b, &["update-ref", "refs/heads/main", &new]);
    CommitId::new(new).unwrap()
}

#[tokio::test]
async fn an_intent_overtaken_by_another_commit_is_dropped() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let patch = crash(&b, Checkpoint::Decided).await;
    let base = b.head("b").await;
    let head = push_on_top(&b, &base);

    let report = reconcile(&b).await;
    assert_eq!(report.patch, patch);
    rejected(report.outcome, reason::STALE_BASE);
    assert_eq!(b.head("b").await, head);
    let intents = b.all::<MergeIntent>().await;
    assert!(intents.iter().all(|i| i.realm != "b"));
    assert!(b.records("b").await.is_empty());
    // The same round again: that the branch has moved is nobody's fault.
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    let task = b.tasks("b").await.remove(0);
    assert_eq!((task.round, task.item.base_hint), (1, Some(head)));

    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
    assert_eq!(b.obligation("b").await.0, ObligationState::Proven);
}

/// The candidate landed and somebody built on it before the merge was on record.
#[tokio::test]
async fn a_merge_that_was_built_upon_is_still_a_merge() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    crash(&b, Checkpoint::Pushed).await;
    let candidate = b.head("b").await;
    let head = push_on_top(&b, &candidate);
    let report = reconcile(&b).await;
    assert_eq!(
        report.outcome,
        Outcome::Merged {
            candidate: candidate.clone()
        }
    );
    assert_eq!(b.head("b").await, head);
    assert_eq!(b.records("b").await[0].candidate, candidate);
    assert_eq!(b.obligation("b").await.0, ObligationState::Proven);
}

/// Lets the space give up the only patch there is.
async fn wear_out(b: &Bench, clock: &ManualClock) {
    let space = b.handle(&names::merge_actor("b"));
    let any = Template::new("dev", "patch");
    for _ in 0..b.kernel.config().default_max_attempts {
        clock.advance(Duration::from_secs(3600));
        b.kernel.tick().await.unwrap();
        // Past the backoff.
        clock.advance(Duration::from_secs(1));
        space
            .claim(&any, Duration::from_secs(1), NOW)
            .await
            .unwrap();
    }
    assert!(b.all::<Patch>().await.is_empty());
}

/// The patch itself is dead-lettered after too many crashes; the merge is still finished.
#[tokio::test]
async fn an_intent_outlives_its_patch() {
    for at in [Checkpoint::Decided, Checkpoint::Pushed] {
        let (b, clock) = Bench::manual().await;
        let _runner = b.runner(truth);
        crash(&b, at).await;
        wear_out(&b, &clock).await;
        let report = reconcile(&b).await;
        let Outcome::Merged { candidate } = report.outcome else {
            panic!("{:?}", report.outcome)
        };
        merged_once(&b, &candidate).await;
    }
}

/// Without a decision, the task that went with the patch comes back.
#[tokio::test]
async fn a_patch_given_up_without_a_decision_is_rejected() {
    let (b, clock) = Bench::manual().await;
    let patch = crash(&b, Checkpoint::Requested).await;
    assert!(b.tasks("b").await.is_empty());
    wear_out(&b, &clock).await;
    let report = reconcile(&b).await;
    assert_eq!(report.patch, patch);
    rejected(report.outcome, reason::GIVEN_UP);
    assert_eq!(b.tasks("b").await[0].round, 1);
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    // Once.
    let again = b.actor("b").reconcile(&CancellationToken::new()).await;
    assert_eq!(again.unwrap(), []);
    let _runner = b.runner(truth);
    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
}

/// A push that was given up on may still take effect.
#[tokio::test]
async fn a_late_push_is_put_on_record() {
    let (b, clock) = Bench::manual().await;
    let _runner = b.runner(truth);
    crash(&b, Checkpoint::Decided).await;
    let intents = b.all::<MergeIntent>().await;
    let candidate = intents.iter().find(|i| i.realm == "b").unwrap();
    let candidate = candidate.candidate.clone();
    git(&b, &["update-ref", "refs/heads/main", candidate.as_str()]);
    wear_out(&b, &clock).await;
    let report = reconcile(&b).await;
    assert!(matches!(report.outcome, Outcome::Merged { .. }));
    merged_once(&b, &candidate).await;
}

/// Another patch may use up the last round while this one is between push and record.
#[tokio::test]
async fn a_merge_proves_an_obligation_exhausted_meanwhile() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    crash(&b, Checkpoint::Pushed).await;
    let all = b.all::<Obligation>().await;
    let o = all.iter().find(|o| o.realm == "b").unwrap();
    let step = Step::new();
    let step = step.replace(o, &o.with_state(ObligationState::Exhausted));
    let flow = b.handle(names::FLOW);
    flow.step(&step.unwrap(), NOW).await.unwrap().unwrap();
    let report = reconcile(&b).await;
    assert!(matches!(report.outcome, Outcome::Merged { .. }));
    assert_eq!(b.obligation("b").await.0, ObligationState::Proven);
}

#[tokio::test]
async fn an_intent_beyond_repair_does_not_hold_up_the_others() {
    let (b, clock) = Bench::manual().await;
    let _runner = b.runner(truth);
    // Vouched for, but there is no such commit.
    let nowhere = CommitId::new("ab".repeat(20)).unwrap();
    let digest = || mas_trust::Digest::of_bytes("");
    let statement = mas_trust::Verdict {
        realm: "b".into(),
        obligation: None,
        candidate: nowhere.to_string(),
        policy_digest: digest(),
        extra_lines_digest: None,
        bundle_digest: digest(),
        satisfied: true,
    };
    let statement = mas_trust::Statement::new(statement).unwrap();
    let key = b.world.key("merge-b").unwrap();
    let verdict = Verdict {
        realm: "b".into(),
        contract: mas_demo::CONTRACT.into(),
        target: b.world.d1().into(),
        subject: nowhere.clone(),
        satisfied: true,
        envelope: mas_trust::sign_statement(&statement, key).unwrap(),
        evaluation: serde_json::Value::Null,
    };
    let intent = MergeIntent {
        realm: "b".into(),
        contract: verdict.contract.clone(),
        target: verdict.target.clone(),
        base: b.head("b").await,
        candidate: nowhere,
        role: mas_trust::TaskRole::Adapt,
        patch: 999_999,
        task: "none".into(),
    };
    let space = b.handle("merge-b");
    out_kind(&space, "dev", &verdict).await.unwrap();
    out_kind(&space, "dev", &intent).await.unwrap();
    let patch = crash(&b, Checkpoint::Decided).await;
    wear_out(&b, &clock).await;

    let reports = b.actor("b").reconcile(&CancellationToken::new()).await;
    let reports = reports.unwrap();
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert_eq!(reports[0].patch, 999_999);
    assert!(matches!(reports[0].outcome, Outcome::Deferred { .. }));
    assert_eq!(reports[1].patch, patch);
    assert!(matches!(reports[1].outcome, Outcome::Merged { .. }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_two_racing_actors_one_merges() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let task = b.tasks("b").await.remove(0);
    let second = b.patch("bob", &task, "stock_report/y.py").await;
    b.offer("bob", "b", "stock_report/x.py").await;
    b.send("bob", &second, None).await;
    // Both have decided before either moves the branch.
    let together = Arc::new(Barrier::new(2));
    let race = || {
        let together = together.clone();
        let actor = b.actor("b").with_checkpoints(move |at| {
            if at == Checkpoint::Decided {
                together.wait();
            }
            Continue(())
        });
        tokio::spawn(async move { one(&actor).await })
    };
    let (x, y) = (race(), race());
    let outcomes = [x.await.unwrap(), y.await.unwrap()];
    let merged: Vec<_> = outcomes
        .iter()
        .filter_map(|o| match o {
            Outcome::Merged { candidate } => Some(candidate),
            _ => None,
        })
        .collect();
    assert_eq!(merged.len(), 1, "{outcomes:?}");
    assert_eq!(b.head("b").await, *merged[0]);
    assert_eq!(b.moves("b"), 1);
    let rejections = b.all::<Rejection>().await;
    assert_eq!(rejections.len(), 1);
    assert_eq!(rejections[0].reason, reason::STALE_BASE);
    assert_eq!(b.records("b").await.len(), 1);
    assert_eq!(b.obligation("b").await.0, ObligationState::Proven);
    // Both decisions stand; only one intent is left, and it is on record.
    let mut verdicts = b.all::<Verdict>().await;
    verdicts.retain(|v| v.realm == "b");
    assert_eq!(verdicts.len(), 2);
    let mut intents = b.all::<MergeIntent>().await;
    intents.retain(|i| i.realm == "b");
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].candidate, *merged[0]);
}
