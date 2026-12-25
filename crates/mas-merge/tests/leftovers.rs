//! Requests that nobody waits for any more go. Runners would do them all the same, the oldest
//! first, and those that no runner can do would be tried again for ever.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use mas_core::{Space, Step, Verb};
use mas_demo::names;
use mas_kernel::SystemClock;
use mas_merge::{reason, MergeConfig, Outcome};
use mas_trust::Phase;
use mas_vocab::kinds::{Delegation, Dependency, Patch, Task, VerifyRequest};
use mas_vocab::{Kind, DEFAULT_SPACE as DEV};
use tokio_util::sync::CancellationToken;

const PATCH: &str = "stock_report/x.py";

/// Does not wait long for answers.
fn hasty(b: &Bench, realm: &str) -> MergeConfig {
    MergeConfig {
        evidence_timeout: Duration::from_millis(100),
        ..b.config(realm)
    }
}

/// The ids of the requests that are there, with what they are about.
async fn asked(b: &Bench) -> BTreeSet<(u64, Phase)> {
    let all = b.all::<VerifyRequest>().await;
    all.iter().map(|r| (r.id(), r.phase)).collect()
}

async fn take<T: Kind>(b: &Bench, who: &str, template: impl Into<mas_core::Template>) {
    let step = Step::new().take(template.into());
    let done = b.handle(who).step(&step, NOW).await.unwrap();
    assert!(done.is_some(), "no {}", T::KIND);
}

#[tokio::test]
async fn nothing_is_left_of_a_patch_that_is_decided_on() {
    for case in ["stale", "withdrawn", "gone"] {
        let b = Bench::expanded().await;
        let cancel = CancellationToken::new();
        // Of others nothing is taken.
        b.offer("carol", "c", PATCH).await;
        deferred(one(&b.actor_with(hasty(&b, "c"))).await);
        let others = asked(&b).await;
        assert_eq!(others.len(), 3);

        b.offer("bob", "b", PATCH).await;
        let actor = b.actor_with(hasty(&b, "b"));
        deferred(one(&actor).await);
        assert_eq!(asked(&b).await.len(), 6);
        actor.reconcile(&cancel).await.unwrap();
        assert_eq!(asked(&b).await.len(), 6, "a pass takes nothing away");
        // A new instance does not know yet what the patch amounts to.
        let new = b.actor_with(hasty(&b, "b"));
        new.reconcile(&cancel).await.unwrap();
        assert_eq!(asked(&b).await.len(), 6);

        match case {
            "stale" => {
                move_on(&b, "b").await;
                rejected(one(&new).await, reason::STALE_BASE);
            }
            "withdrawn" => {
                let gone = Dependency::template().realm("b");
                take::<Dependency>(&b, &names::owner("bob"), gone).await;
                rejected(one(&actor).await, reason::DEPENDENCY_WITHDRAWN);
            }
            // By somebody who has no business with it.
            _ => {
                let lease = Duration::from_secs(60);
                let other = b.handle(&names::merge_actor("c"));
                let claimed = other.claim(&Patch::template().realm("b"), lease, NOW).await;
                let step = Step::new().guard(claimed.unwrap().unwrap().consume());
                other.step(&step, NOW).await.unwrap().unwrap();
                actor.reconcile(&cancel).await.unwrap();
            }
        }
        assert_eq!(asked(&b).await, others, "{case}");
    }
}

/// For a removal, the provider's merge actor asks about the realms of others.
#[tokio::test]
async fn nor_of_a_removal() {
    let b = Bench::all_adapted().await;
    b.offer("alice", "a", "inventory_api/remove.py").await;
    let actor = b.actor_with(hasty(&b, "a"));
    deferred(one(&actor).await);
    let all = b.all::<VerifyRequest>().await;
    let about: BTreeSet<_> = all.iter().map(|r| r.realm.clone()).collect();
    assert_eq!(about.len(), 4, "{about:?}");
    move_on(&b, "a").await;
    rejected(one(&actor).await, reason::STALE_BASE);
    assert!(asked(&b).await.is_empty());
}

/// Lets the actor work until it has looked at this patch. Which one's turn it is depends on how
/// fast the machine is.
async fn judged(actor: &Actor, patch: u64) -> Outcome {
    let (cancel, wait) = (CancellationToken::new(), Duration::from_secs(10));
    loop {
        let report = actor.process_one(wait, &cancel).await.unwrap().unwrap();
        if report.patch == patch {
            return report.outcome;
        }
        deferred(report.outcome);
    }
}

/// Offers a patch by Alice for the same commit as Bob's, as his delegate.
async fn second_patch(b: &Bench, task: &Task) -> u64 {
    let bob = b.handle(&names::owner("bob"));
    b.world.delegate(&bob, "b", "alice").await.unwrap();
    let patch = b.patch("alice", task, PATCH).await;
    b.send("alice", &patch, None).await
}

/// Two patches for the same commit have one request for the run without either.
#[tokio::test]
async fn what_another_patch_waits_for_stays() {
    let b = Bench::expanded().await;
    let task = b.tasks("b").await.remove(0).item;
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(MergeConfig {
        // Then it is the turn of the other.
        retry_after: Duration::from_millis(300),
        ..hasty(&b, "b")
    });
    deferred(one(&actor).await);
    let bobs = asked(&b).await;
    let second = second_patch(&b, &task).await;
    deferred(judged(&actor, second).await);
    assert_eq!(asked(&b).await.len(), 5);

    let gone = Delegation::template().realm("b");
    take::<Delegation>(&b, &names::owner("bob"), gone).await;
    let detail = rejected(judged(&actor, second).await, reason::AUTHOR_NOT_ADMITTED);
    assert_eq!(asked(&b).await, bobs, "{detail}");

    let _runner = b.runner(truth);
    b.expect_merge("b").await;
    assert_eq!(b.answered("b").await, 3);
}

/// Another instance of the actor has the other patch, and this one does not know what it asks.
#[tokio::test]
async fn what_another_instance_waits_for_stays() {
    let b = Bench::expanded().await;
    let task = b.tasks("b").await.remove(0).item;
    b.offer("bob", "b", PATCH).await;
    let other = b.actor("b");
    let job = tokio::spawn(async move { one(&other).await });
    b.requested().await;
    let second = second_patch(&b, &task).await;
    let actor = b.actor_with(hasty(&b, "b"));
    deferred(one(&actor).await);
    let before = asked(&b).await;
    assert_eq!(before.len(), 5);

    let gone = Delegation::template().realm("b");
    take::<Delegation>(&b, &names::owner("bob"), gone).await;
    rejected(one(&actor).await, reason::AUTHOR_NOT_ADMITTED);
    assert_eq!(b.all::<Patch>().await.len(), 1, "without #{second}");
    // Which of them the other patch needs is not known here. The run without either is.
    actor.reconcile(&CancellationToken::new()).await.unwrap();
    assert_eq!(asked(&b).await, before);
    assert!(!job.is_finished());

    let _runner = b.runner(truth);
    assert!(matches!(job.await.unwrap(), Outcome::Merged { .. }));
}

/// The merge is in the branch, its patch is gone, and it has to be vouched for again.
#[tokio::test]
async fn what_a_merge_waits_for_stays() {
    let b = Bench::expanded().await;
    let before = b.rev().await;
    let runner = b.runner(truth);
    b.offer("bob", "b", PATCH).await;
    b.expect_merge("b").await;
    drop(runner);
    b.revoke(names::RUNNER, before).await;
    let new = rotate(&b, "b", before).await;
    let cancel = CancellationToken::new();
    let actor = b.actor_with_key(b.config("b"), new);
    actor.reconcile(&cancel).await.unwrap();
    let asked_again = asked(&b).await;
    assert_eq!(asked_again.len(), 3);
    actor.reconcile(&cancel).await.unwrap();
    assert_eq!(asked(&b).await, asked_again);
}

/// Whoever has begun a run may end it. What it gives back goes then.
#[tokio::test]
async fn a_run_that_has_begun_is_left_to_the_runner() {
    let b = Bench::expanded().await;
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(hasty(&b, "b"));
    deferred(one(&actor).await);
    let runner = b.handle(names::RUNNER);
    let lease = Duration::from_secs(60);
    let any = VerifyRequest::template();
    let claim = || runner.claim(&any, lease, NOW);
    let first = claim().await.unwrap().unwrap();
    let second = claim().await.unwrap().unwrap();

    move_on(&b, "b").await;
    rejected(one(&actor).await, reason::STALE_BASE);
    let ids = |all: BTreeSet<(u64, Phase)>| all.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids(asked(&b).await), [first.id(), second.id()]);

    let request = VerifyRequest::from_tuple(&first.tuple.tuple).unwrap();
    let answer = evidence(&b.world, &request, &truth(&request));
    let answer = answer.to_tuple(DEV).unwrap();
    let step = Step::new().guard(first.consume());
    let step = step.out_with(answer, Default::default());
    runner.step(&step, NOW).await.unwrap().unwrap();
    let back = runner.release(second.id(), second.fence, "no network");
    back.await.unwrap();
    actor.reconcile(&CancellationToken::new()).await.unwrap();
    assert!(asked(&b).await.is_empty());
}

/// Nobody answers a request that somebody has taken by mistake. It is made again.
#[tokio::test]
async fn a_request_that_is_missing_is_made_again() {
    let b = Bench::expanded().await;
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(hasty(&b, "b"));
    deferred(one(&actor).await);
    let green = VerifyRequest::template().phase(Phase::Green);
    take::<VerifyRequest>(&b, &names::merge_actor("c"), green).await;
    assert_eq!(asked(&b).await.len(), 2);
    deferred(one(&actor).await);
    assert_eq!(asked(&b).await.len(), 3);
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
}

/// The permissions of a space are written down when it is made, perhaps before this one.
#[tokio::test]
async fn a_space_that_does_not_let_them_go_stops_nobody() {
    let edit = |config: &mut mas_kernel::Config| {
        for rule in &mut config.rules {
            if rule.kind == VerifyRequest::KIND
                && rule.role.as_deref() == Some(mas_vocab::roles::MERGE_ACTOR)
            {
                rule.verbs.retain(|verb| *verb != Verb::Take);
            }
        }
    };
    let b = Bench::expanded_with(Arc::new(SystemClock::new()), edit).await;
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(hasty(&b, "b"));
    deferred(one(&actor).await);
    move_on(&b, "b").await;
    rejected(one(&actor).await, reason::STALE_BASE);
    let cancel = CancellationToken::new();
    actor.reconcile(&cancel).await.unwrap();
    assert_eq!(asked(&b).await.len(), 3);
    b.offer("bob", "b", PATCH).await;
    let _runner = b.runner(truth);
    let stop = cancel.clone();
    let job = tokio::spawn(async move { actor.run(&stop).await });
    for _ in 0..500 {
        if !b.records("b").await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(b.records("b").await.len(), 1);
    assert!(!job.is_finished());
    cancel.cancel();
    job.await.unwrap().unwrap();
}
