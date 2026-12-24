//! Crashes, races and the reconciler.

mod common;

use std::ops::ControlFlow::Continue;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use mas_core::{
    Claimed, Commit, EventBatch, Lease, MetaKey, OutOpts, OutResult, Result, Snapshot, Space, Step,
    Stored, Template, Tuple,
};
use mas_demo::names;
use mas_kernel::Handle;
use mas_merge::{reason, Checkpoint, MergeActor, MergeConfig, MergeError, Outcome, Report};
use mas_trust::TestResult;
use mas_vocab::kinds::{
    MergeIntent, MergeRecord, Obligation, ObligationState, Patch, Rejection, Verdict,
};
use mas_vocab::{out_kind, CommitId, Kind, StepExt, Typed};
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

/// Moves realm b's branch by a commit on top of `parent`.
fn push_on_top(b: &Bench, parent: &CommitId) -> CommitId {
    let tree = format!("{parent}^{{tree}}");
    let new = b.git(
        "b",
        &["commit-tree", &tree, "-p", parent.as_str(), "-m", "x"],
    );
    b.git("b", &["update-ref", "refs/heads/main", &new]);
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

/// The decision is made again after a crash, and goes by what is true then.
#[tokio::test]
async fn a_decision_not_carried_out_does_not_outlast_its_reasons() {
    for given_up in [false, true] {
        let (b, clock) = Bench::manual().await;
        let _runner = b.runner(truth);
        let base = b.head("b").await;
        let before = b.rev().await;
        let patch = crash(&b, Checkpoint::Decided).await;
        b.revoke(&names::agent("bob"), before).await;
        if given_up {
            wear_out(&b, &clock).await;
        } else {
            clock.advance(Duration::from_secs(61));
            b.kernel.tick().await.unwrap();
            clock.advance(Duration::from_secs(1));
        }
        let report = reconcile(&b).await;
        assert_eq!(report.patch, patch);
        rejected(report.outcome, reason::BAD_SIGNATURE);
        assert_eq!(b.head("b").await, base);
        let intents = b.all::<MergeIntent>().await;
        assert!(intents.iter().all(|i| i.realm != "b"));
        assert_eq!(b.tasks("b").await[0].round, 1);
        let again = b.actor("b").reconcile(&CancellationToken::new()).await;
        assert_eq!(again.unwrap(), []);
    }
}

/// Lets a repository refuse pushes to its branch until the hook is removed.
fn refuse_pushes(b: &Bench, realm: &str) -> PathBuf {
    let repo = Path::new(b.world.realm(realm).unwrap().tuple.repo_url.as_str());
    let hook = repo.join("hooks/update");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\ntest \"$1\" != refs/heads/main\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&hook, mode).unwrap();
    hook
}

/// What the only intent for realm b announces.
async fn announced(b: &Bench) -> Typed<MergeIntent> {
    let mut intents = b.all::<MergeIntent>().await;
    intents.retain(|i| i.realm == "b");
    assert_eq!(intents.len(), 1);
    intents.remove(0)
}

/// Does something right before the space is asked for a dead patch.
struct Meddler<F> {
    inner: Handle,
    before: F,
}

#[async_trait]
impl<F: Fn() + Send + Sync> Space for Meddler<F> {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.inner.out(tuple, opts).await
    }
    async fn rd(&self, t: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.inner.rd(t, timeout).await
    }
    async fn scan(&self, t: &Template, limit: usize) -> Result<Snapshot> {
        if t.kind == Patch::KIND && t.meta.contains_key(&MetaKey::Dead) {
            (self.before)();
        }
        self.inner.scan(t, limit).await
    }
    async fn events(
        &self,
        t: &Template,
        from: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        self.inner.events(t, from, max, timeout).await
    }
    async fn claim(&self, t: &Template, ttl: Duration, wait: Duration) -> Result<Option<Claimed>> {
        self.inner.claim(t, ttl, wait).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.inner.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        self.inner.step(step, timeout).await
    }
}

/// The push of the former decision takes effect while the patch is judged again: right after
/// the branch was found where it was, and while the tests that now speak against the patch
/// are run.
#[tokio::test]
async fn a_push_that_lands_while_the_patch_is_judged_again_counts() {
    let (b, clock) = Bench::manual().await;
    let runner = b.runner(truth);
    crash(&b, Checkpoint::Decided).await;
    wear_out(&b, &clock).await;
    drop(runner);
    let candidate = announced(&b).await.candidate.clone();
    let (repo, new) = (b.world.realm("b").unwrap(), candidate.clone());
    let repo = repo.tuple.repo_url.as_str().to_owned();
    let land = move || {
        let args = ["-C", &repo, "update-ref", "refs/heads/main", new.as_str()];
        assert!(Command::new("git").args(args).status().unwrap().success());
    };
    let name = names::merge_actor("b");
    let meddler = Meddler {
        inner: b.handle(&name),
        before: land,
    };
    let key = b.world.key(&name).unwrap().clone();
    let blobs = b.world.blobs().clone();
    let actor = MergeActor::new(meddler, blobs, key, b.world.root_public(), b.config("b"));
    let reports = actor.reconcile(&CancellationToken::new()).await.unwrap();
    let merged = Outcome::Merged {
        candidate: candidate.clone(),
    };
    assert_eq!(reports[0].outcome, merged);
    merged_once(&b, &candidate).await;

    let b = Bench::expanded().await;
    let runner = b.runner(truth);
    crash(&b, Checkpoint::Decided).await;
    drop(runner);
    let candidate = announced(&b).await.candidate.clone();
    // The evidence there is counts no more.
    b.repolicy("b", |p| p.require.iter_mut().for_each(|l| l.min_runs = 2))
        .await;
    let repo = b.world.realm("b").unwrap().tuple.repo_url.clone();
    let new = candidate.clone();
    let _runner = b.runner(move |r| {
        let args = ["-C", repo.as_str(), "update-ref", "refs/heads/main"];
        let mut git = Command::new("git");
        assert!(git.args(args).arg(new.as_str()).status().unwrap().success());
        if r.subject == r.base {
            return truth(r);
        }
        Answer::Signed(TestResult::Failed)
    });
    let actor = b.actor("b");
    let wait = Duration::from_secs(10);
    let report = actor.process_one(wait, &CancellationToken::new()).await;
    let Outcome::Merged { candidate: landed } = report.unwrap().unwrap().outcome else {
        panic!("a merge")
    };
    assert_eq!(landed, candidate);
    merged_once(&b, &candidate).await;
}

/// Any merge actor may take any intent. Only the one that made it can withdraw it.
async fn take_intents(b: &Bench) {
    let stranger = b.handle(&names::merge_actor("c"));
    let intents = b.all::<MergeIntent>().await;
    let theirs = intents.iter().filter(|i| i.realm != "c");
    let step = theirs.fold(Step::new(), |step, i| step.take(i.this()));
    stranger.step(&step, NOW).await.unwrap().unwrap();
}

/// The branch has moved, but whoever looks for the intent does not find it.
#[tokio::test]
async fn an_intent_somebody_else_took_is_still_carried_out() {
    for claimed_again in [true, false] {
        let (b, clock) = Bench::manual().await;
        let _runner = b.runner(truth);
        let patch = crash(&b, Checkpoint::Pushed).await;
        let candidate = b.head("b").await;
        take_intents(&b).await;
        let report = if claimed_again {
            clock.advance(Duration::from_secs(61));
            b.kernel.tick().await.unwrap();
            clock.advance(Duration::from_secs(1));
            let cancel = CancellationToken::new();
            let report = b.actor("b").process_one(NOW, &cancel).await;
            report.unwrap().expect("the patch")
        } else {
            wear_out(&b, &clock).await;
            reconcile(&b).await
        };
        assert_eq!(report.patch, patch);
        let merged = Outcome::Merged {
            candidate: candidate.clone(),
        };
        assert_eq!(report.outcome, merged);
        merged_once(&b, &candidate).await;
        announced(&b).await;
    }
}

/// However often the repository refuses, the decision is one.
#[tokio::test]
async fn the_same_decision_is_not_written_twice() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let hook = refuse_pushes(&b, "b");
    b.offer("bob", "b", "stock_report/x.py").await;
    deferred(one(&b.actor("b")).await);
    let intent = announced(&b).await;
    let verdicts = async || {
        let mut all = b.all::<Verdict>().await;
        all.retain(|v| v.realm == "b");
        all.iter().map(Typed::id).collect::<Vec<_>>()
    };
    let first = verdicts().await;
    assert_eq!(first.len(), 1);
    for _ in 0..3 {
        deferred(one(&b.actor("b")).await);
        deferred(reconcile(&b).await.outcome);
    }
    assert_eq!(announced(&b).await, intent);
    assert_eq!(verdicts().await, first);

    // Under other rules it is another one.
    b.repolicy("b", |_| {}).await;
    deferred(one(&b.actor("b")).await);
    assert_ne!(announced(&b).await.id(), intent.id());
    assert_eq!(verdicts().await.len(), 2);
    std::fs::remove_file(&hook).unwrap();
    let candidate = b.expect_merge("b").await;
    merged_once(&b, &candidate).await;
}

/// The runner does not answer what has to be asked again about a merge that was left behind.
#[tokio::test]
async fn a_merge_left_behind_does_not_keep_the_actor_from_other_patches() {
    let b = Bench::expanded().await;
    let runner = b.runner(truth);
    let task = b.tasks("b").await.remove(0).item;
    let mut stale = b.patch("bob", &task, "stock_report/y.py").await;
    stale.base = b.head("c").await;
    let before = b.rev().await;
    let left = crash(&b, Checkpoint::Decided).await;
    drop(runner);
    b.revoke(names::RUNNER, before).await;
    let other = b.send("bob", &stale, None).await;
    let space = b.handle(names::FLOW);
    let free = Template::from(Patch::template()).id(left).leased(false);
    while space.rd(&free, NOW).await.unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let actor = b.actor_with(MergeConfig {
        evidence_timeout: Duration::from_secs(600),
        retry_after: Duration::from_secs(600),
        // Less than a pass takes.
        reconcile_every: Duration::from_millis(1),
        ..b.config("b")
    });
    let stop = CancellationToken::new();
    let about = Rejection::template().patch(other);
    let turned_down = async {
        let rejection = space.rd(&about.into(), Duration::from_secs(20)).await;
        stop.cancel();
        rejection.unwrap()
    };
    let (ran, rejection) = tokio::join!(actor.run(&stop), turned_down);
    ran.unwrap();
    assert!(rejection.is_some(), "the other patch is never looked at");
    announced(&b).await;
}

/// The repository refused the push. By the time it lets it through, a consumer has gone back
/// and somebody has a question.
#[tokio::test]
async fn a_removal_that_could_not_be_pushed_is_judged_again() {
    let b = Bench::all_adapted().await;
    let _runner = b.runner(truth);
    let before = b.head("a").await;
    let hook = refuse_pushes(&b, "a");
    b.offer("alice", "a", "inventory_api/x.py").await;
    deferred(one(&b.actor("a")).await);
    let mut intents = b.all::<MergeIntent>().await;
    intents.retain(|i| i.role == mas_trust::TaskRole::Contract);
    assert_eq!(intents.len(), 1, "it was decided");

    std::fs::remove_file(&hook).unwrap();
    let adapted = b.head("c").await;
    let undone = b.records("c").await.remove(0).base.clone();
    b.git("c", &["update-ref", "refs/heads/main", undone.as_str()]);
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("no longer in its branch"), "{why}");
    b.git("c", &["update-ref", "refs/heads/main", adapted.as_str()]);
    let carol = b.handle(&names::owner("carol"));
    b.world.ask_question(&carol, "qty", "?").await.unwrap();
    let mut reports = b.actor("a").reconcile(&CancellationToken::new()).await;
    let why = deferred(reports.as_mut().unwrap().remove(0).outcome);
    assert!(why.contains("question"), "{why}");
    assert_eq!(b.head("a").await, before);

    b.world.close_question(&carol, "qty", "!").await.unwrap();
    b.expect_merge("a").await;
    assert_eq!(b.records("a").await.len(), 2);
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
    b.git("b", &["update-ref", "refs/heads/main", candidate.as_str()]);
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
        audience: mas_trust::Audience::new(b.world.space_id()),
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
    // Its patch is gone and it has moved nothing, so there is nothing to come back to.
    let again = b.actor("b").reconcile(&CancellationToken::new()).await;
    assert_eq!(again.unwrap(), []);
}

/// The merge actor's own verdict on this very commit, which is in the branch already, but made
/// in another space, where the policy may ask for less.
#[tokio::test]
async fn a_verdict_of_another_space_vouches_for_nothing() {
    let (b, clock) = Bench::manual().await;
    let patch = crash(&b, Checkpoint::Requested).await;
    let requests = b.all::<mas_vocab::kinds::VerifyRequest>().await;
    let green = requests.iter().find(|r| r.phase == mas_trust::Phase::Green);
    let candidate = green.unwrap().subject.clone();
    b.git("b", &["update-ref", "refs/heads/main", candidate.as_str()]);
    clock.advance(Duration::from_secs(61));
    b.kernel.tick().await.unwrap();

    let there = b.elsewhere().await;
    let digest = || mas_trust::Digest::of_bytes("");
    for (space_id, counts) in [(there.space_id(), false), (b.world.space_id(), true)] {
        let statement = mas_trust::Verdict {
            audience: mas_trust::Audience::new(space_id),
            realm: "b".into(),
            obligation: None,
            candidate: candidate.to_string(),
            policy_digest: digest(),
            extra_lines_digest: None,
            bundle_digest: digest(),
            satisfied: true,
        };
        let statement = mas_trust::Statement::new(statement).unwrap();
        let verdict = Verdict {
            realm: "b".into(),
            contract: mas_demo::CONTRACT.into(),
            target: b.world.d1().into(),
            subject: candidate.clone(),
            satisfied: true,
            envelope: mas_trust::sign_statement(&statement, there.key("merge-b").unwrap()).unwrap(),
            evaluation: serde_json::Value::Null,
        };
        let intent = MergeIntent {
            realm: "b".into(),
            contract: verdict.contract.clone(),
            target: verdict.target.clone(),
            base: b.world.realm("b").unwrap().head.clone(),
            candidate: candidate.clone(),
            role: mas_trust::TaskRole::Adapt,
            patch,
            task: "none".into(),
        };
        let space = b.handle("merge-b");
        for tuple in [verdict.to_tuple("dev"), intent.to_tuple("dev")] {
            space.out(tuple.unwrap(), OutOpts::new()).await.unwrap();
        }
        clock.advance(Duration::from_secs(1));
        let outcome = reconcile(&b).await.outcome;
        if counts {
            assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
        } else {
            names_both_spaces(&b, &deferred(outcome));
        }
        assert_eq!(b.records("b").await.len(), usize::from(counts));
        clock.advance(Duration::from_secs(61));
        b.kernel.tick().await.unwrap();
    }
}

/// The branch has moved, and the actor's own record of just that merge is there, but was made
/// in another space.
#[tokio::test]
async fn a_record_of_another_space_is_none() {
    let (b, clock) = Bench::manual().await;
    let _runner = b.runner(truth);
    crash(&b, Checkpoint::Pushed).await;
    let intents = b.all::<MergeIntent>().await;
    let intent = intents.iter().find(|i| i.realm == "b").unwrap();
    let there = b.elsewhere().await;
    let statement = mas_trust::MergeRecord {
        audience: mas_trust::Audience::new(there.space_id()),
        realm: intent.realm.clone(),
        base: intent.base.to_string(),
        candidate: intent.candidate.to_string(),
        observed_ref: "refs/heads/main".into(),
        role: intent.role,
        lineage: mas_trust::Lineage {
            contract: intent.contract.clone(),
            target: intent.target.clone(),
        },
    };
    let statement = mas_trust::Statement::new(statement).unwrap();
    let replayed = MergeRecord {
        realm: intent.realm.clone(),
        contract: intent.contract.clone(),
        target: intent.target.clone(),
        base: intent.base.clone(),
        candidate: intent.candidate.clone(),
        role: intent.role,
        envelope: mas_trust::sign_statement(&statement, there.key("merge-b").unwrap()).unwrap(),
        patch: intent.patch,
        task: intent.task.clone(),
    };
    let space = b.handle("merge-b");
    out_kind(&space, "dev", &replayed).await.unwrap();
    clock.advance(Duration::from_secs(61));
    b.kernel.tick().await.unwrap();
    // Past the backoff.
    clock.advance(Duration::from_secs(1));
    let outcome = reconcile(&b).await.outcome;
    assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
    let records = b.records("b").await;
    let valid = records.iter().map(|r| r.verify(b.world.verifier()).is_ok());
    assert_eq!(valid.collect::<Vec<_>>(), [false, true]);
    assert_eq!(b.obligation("b").await.0, ObligationState::Proven);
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
