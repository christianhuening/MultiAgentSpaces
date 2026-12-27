//! Runs that a runner gives back again and again: people hear of it, and nothing else waits.

mod common;

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use mas_core::{Space, Step, Verb};
use mas_demo::{names, CONTRACT};
use mas_kernel::SystemClock;
use mas_merge::{reason, MergeConfig, Outcome};
use mas_trust::Phase;
use mas_vocab::kinds::{IssueState, ObligationState, Patch, Problem, Rejection, VerifyRequest};
use mas_vocab::{out_kind, Kind, StepExt, Typed, DEFAULT_SPACE as DEV};
use tokio_util::sync::CancellationToken;

const PATCH: &str = "stock_report/x.py";
const WHY: &str = "module example.com/m v1.2.3: the version does not exist";

fn key(realm: &str) -> String {
    Problem::key_for(CONTRACT, &format!("runner-cannot-run:{realm}"))
}

fn config(b: &Bench, realm: &str) -> MergeConfig {
    MergeConfig {
        stuck_after: Duration::from_millis(100),
        stuck_tries: 3,
        ..b.config(realm)
    }
}

/// Gives every request of this phase back until dropped or `able`, and answers the others.
fn clumsy(b: &Bench, phase: Phase, able: Arc<AtomicBool>) -> Clumsy {
    let runner = b.handle(names::RUNNER);
    let world = b.world.clone();
    Clumsy(tokio::spawn(async move {
        let lease = Duration::from_secs(60);
        loop {
            let Ok(claimed) = runner.claim(&VerifyRequest::template(), lease, lease).await else {
                return;
            };
            let Some(claimed) = claimed else { continue };
            let request = VerifyRequest::from_tuple(&claimed.tuple.tuple).unwrap();
            if request.phase == phase && !able.load(SeqCst) {
                let done = runner.release(claimed.id(), claimed.fence, WHY).await;
                done.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
            let step = Step::new().guard(claimed.consume());
            let answer = evidence(&world, &request, &truth(&request));
            let step = step.out_kind(DEV, &answer).unwrap();
            runner.step(&step, NOW).await.unwrap().unwrap();
        }
    }))
}

struct Clumsy(tokio::task::JoinHandle<()>);
impl Drop for Clumsy {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never happened");
}

async fn raised(b: &Bench) -> Typed<Problem> {
    let mut found = None;
    until("a problem", async || {
        found = b.problems().await.pop();
        found.is_some()
    })
    .await;
    found.unwrap()
}

#[tokio::test]
async fn a_run_that_nobody_can_do_becomes_known_and_is_done_all_the_same() {
    let b = Bench::expanded().await;
    let able = Arc::new(AtomicBool::new(false));
    let _runner = clumsy(&b, Phase::Green, able.clone());
    let patch = b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(config(&b, "b"));
    let job = tokio::spawn(async move { one(&actor).await });

    let problem = raised(&b).await;
    assert_eq!(problem.key, key("b"));
    for part in [
        "Green run of realm \"b\"",
        &format!("patch #{patch}"),
        "times",
        names::RUNNER,
        WHY,
        "tried again by itself",
        // What to do depends on where the cause is.
        "nobody has to do anything",
        "another round",
        "in the branch of realm \"b\"",
        "do not wait for this problem",
    ] {
        assert!(problem.text.contains(part), "{part}: {}", problem.text);
    }
    // Any of these can be wrong.
    for claim in ["nothing about the patch", "Nothing else", "nothing up"] {
        assert!(!problem.text.contains(claim), "{}", problem.text);
    }
    // Once, however long it takes.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.problems().await.len(), 1);
    assert_eq!(b.problems().await[0].id(), problem.id());
    assert!(!job.is_finished());

    able.store(true, SeqCst);
    assert!(matches!(job.await.unwrap(), Outcome::Merged { .. }));
    assert!(b.problems().await.is_empty());
    let all = b.all::<Problem>().await;
    let states: Vec<_> = all.iter().map(|p| p.state).collect();
    assert_eq!(states, [IssueState::Closed]);
    // That it is closed takes back nothing of what the runner has signed.
    assert_eq!(b.answered("b").await, 3);
    assert_eq!(b.obligation("b").await, (ObligationState::Proven, 1));
}

/// A runner that is restarted, or a machine that is offline for a moment, is no news.
#[tokio::test]
async fn a_run_given_back_now_and_then_is_no_problem() {
    let b = Bench::expanded().await;
    let _runner = clumsy(&b, Phase::Green, Arc::default());
    b.offer("bob", "b", PATCH).await;
    for (after, tries) in [(Duration::from_secs(60), 3), (NOW, 100_000)] {
        let actor = b.actor_with(MergeConfig {
            stuck_after: after,
            stuck_tries: tries,
            evidence_timeout: Duration::from_millis(300),
            ..b.config("b")
        });
        deferred(one(&actor).await);
        assert!(b.all::<Problem>().await.is_empty());
    }
}

fn no_runner(realm: &str) -> String {
    Problem::key_for(CONTRACT, &format!("no-runner:{realm}"))
}

fn impatient(b: &Bench) -> MergeConfig {
    MergeConfig {
        evidence_timeout: Duration::from_millis(300),
        ..config(b, "b")
    }
}

/// Nobody has started one, or its machine is off. Without a word all would look like work.
#[tokio::test]
async fn that_there_is_no_runner_becomes_known_and_passes_by_itself() {
    let b = Bench::expanded().await;
    let patch = b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(impatient(&b));
    // Not at once: one that is just being restarted is no news.
    deferred(one(&actor).await);
    assert!(b.problems().await.is_empty());
    for _ in 0..3 {
        deferred(one(&actor).await);
    }
    let problem = raised(&b).await;
    assert_eq!(problem.key, no_runner("b"));
    for part in ["mas run runner", &format!("patch #{patch}"), "by itself"] {
        assert!(problem.text.contains(part), "{part}: {}", problem.text);
    }
    // Neither time nor a restart changes anything about it.
    let actor = b.actor_with(impatient(&b));
    actor.reconcile(&CancellationToken::new()).await.unwrap();
    deferred(one(&actor).await);
    let open = b.problems().await;
    assert_eq!((open.len(), open[0].id()), (1, problem.id()));

    let _runner = b.runner(truth);
    b.expect_merge("b").await;
    assert!(b.problems().await.is_empty());
    assert_eq!(b.all::<Problem>().await.len(), 1);
    assert_eq!(b.answered("b").await, 3);
}

/// It does one run after the other, and some take long.
#[tokio::test]
async fn a_runner_that_is_busy_is_there() {
    let b = Bench::expanded().await;
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(impatient(&b));
    deferred(one(&actor).await);
    let runner = b.handle(names::RUNNER);
    let (any, lease) = (VerifyRequest::template(), Duration::from_secs(60));
    let held = runner.claim(&any, lease, NOW).await.unwrap().unwrap();
    for _ in 0..4 {
        deferred(one(&actor).await);
    }
    assert!(b.all::<Problem>().await.is_empty());
    // It stops, and is started again only after a while. What it does then is a sign of it even if
    // the run is still not done.
    runner
        .release(held.id(), held.fence, "stopping")
        .await
        .unwrap();
    for _ in 0..4 {
        deferred(one(&actor).await);
    }
    assert_eq!(raised(&b).await.key, no_runner("b"));
    let held = runner.claim(&any, lease, NOW).await.unwrap();
    deferred(one(&actor).await);
    assert!(b.problems().await.is_empty());
    drop(held);
}

/// The runner may need the merge of another realm to go on. And it says nothing about the work
/// of others.
#[tokio::test]
async fn it_holds_nobody_up() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let problem = Problem {
        key: key("b"),
        state: IssueState::Open,
        text: "?".into(),
    };
    let actor = b.handle(&names::merge_actor("b"));
    out_kind(&actor, DEV, &problem).await.unwrap();
    b.offer("carol", "c", PATCH).await;
    b.expect_merge("c").await;

    // Anybody else means something by it.
    let owner = b.handle(&names::owner("dave"));
    let step = Step::new().out_with(problem.to_tuple(DEV).unwrap(), Default::default());
    owner.step(&step, NOW).await.unwrap().unwrap();
    b.offer("dave", "d", PATCH).await;
    let why = deferred(one(&b.actor("d")).await);
    assert!(why.contains("a problem is open"), "{why}");
}

/// The patch is turned down, or gone. Then nobody waits for the run any more.
#[tokio::test]
async fn it_ends_with_the_patch() {
    for gone in [false, true] {
        let b = Bench::expanded().await;
        let runner = clumsy(&b, Phase::Green, Arc::default());
        let hasty = MergeConfig {
            evidence_timeout: Duration::from_millis(600),
            // Then it is the turn of others.
            retry_after: Duration::from_secs(2),
            ..config(&b, "b")
        };
        b.offer("bob", "b", PATCH).await;
        let actor = b.actor_with(hasty);
        deferred(one(&actor).await);
        raised(&b).await;
        // It is still wanted, whatever becomes of another patch.
        let other = Patch {
            base: b.head("c").await,
            ..b.all::<Patch>().await.remove(0).item
        };
        let other = b.send("bob", &other, None).await;
        one(&actor).await;
        assert_eq!(b.all::<Rejection>().await.remove(0).patch, other);
        assert_eq!(b.problems().await.len(), 1);

        drop(runner);
        let cancel = CancellationToken::new();
        if gone {
            // By somebody who has no business with it.
            let flow = b.handle(&names::merge_actor("c"));
            let patches = Patch::template().realm("b");
            let lease = Duration::from_secs(60);
            let claimed = flow.claim(&patches, lease, NOW).await.unwrap().unwrap();
            let step = Step::new().guard(claimed.consume());
            flow.step(&step, NOW).await.unwrap().unwrap();
            actor.reconcile(&cancel).await.unwrap();
        } else {
            move_on(&b, "b").await;
            let wait = Duration::from_secs(10);
            let report = actor.process_one(wait, &cancel).await.unwrap();
            rejected(report.unwrap().outcome, reason::STALE_BASE);
        }
        assert!(b.problems().await.is_empty(), "{gone}");
    }
}

/// An actor that has just been started does not know yet what it waits for.
#[tokio::test]
async fn it_outlasts_a_restart() {
    let b = Bench::expanded().await;
    let _runner = clumsy(&b, Phase::Green, Arc::default());
    b.offer("bob", "b", PATCH).await;
    let hasty = MergeConfig {
        evidence_timeout: Duration::from_millis(600),
        ..config(&b, "b")
    };
    deferred(one(&b.actor_with(hasty.clone())).await);
    let problem = raised(&b).await;
    let actor = b.actor_with(hasty);
    actor.reconcile(&CancellationToken::new()).await.unwrap();
    assert_eq!(raised(&b).await.id(), problem.id());
    deferred(one(&actor).await);
    assert_eq!(raised(&b).await.id(), problem.id());
}

/// The permissions of a space are written down when it is made. Where they are older than this,
/// the problem stays, which must not keep the actor from its work.
#[tokio::test]
async fn a_space_that_does_not_let_it_go_stops_nobody() {
    let edit = |config: &mut mas_kernel::Config| {
        for rule in &mut config.rules {
            if rule.kind == Problem::KIND
                && rule.role.as_deref() == Some(mas_vocab::roles::MERGE_ACTOR)
            {
                rule.verbs.retain(|verb| *verb != Verb::Take);
            }
        }
    };
    let b = Bench::expanded_with(Arc::new(SystemClock::new()), edit).await;
    let able = Arc::new(AtomicBool::new(false));
    let _runner = clumsy(&b, Phase::Green, able.clone());
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(config(&b, "b"));
    let job = tokio::spawn(async move { one(&actor).await });
    raised(&b).await;
    able.store(true, SeqCst);
    assert!(matches!(job.await.unwrap(), Outcome::Merged { .. }));
    assert_eq!(b.problems().await.len(), 1);
    b.actor("b")
        .reconcile(&CancellationToken::new())
        .await
        .unwrap();
    // Nor does it hold up the next.
    b.offer("carol", "c", PATCH).await;
    b.expect_merge("c").await;
}

/// The same for a merge that has to be vouched for again, which no patch waits for.
#[tokio::test]
async fn a_run_for_a_merge_that_is_judged_again_becomes_known() {
    let b = Bench::expanded().await;
    let before = b.rev().await;
    let runner = b.runner(truth);
    stop_when_pushed(&b).await;
    let cancel = CancellationToken::new();
    drop(runner);
    b.revoke(names::RUNNER, before).await;
    let new = rotate(&b, "b", before).await;
    let _runner = clumsy(&b, Phase::Green, Arc::default());
    let actor = b.actor_with_key(config(&b, "b"), new);
    until("a problem", async || {
        actor.reconcile(&cancel).await.unwrap();
        !b.problems().await.is_empty()
    })
    .await;
    let problem = b.problems().await.remove(0);
    assert_eq!(problem.key, key("b"));
}
