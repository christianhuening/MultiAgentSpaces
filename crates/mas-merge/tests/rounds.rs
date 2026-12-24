//! Rounds, from the task that starts them to the merge actor that ends them.

mod common;

use common::*;
use mas_core::{EventKind, Space};
use mas_demo::{names, CONTRACT};
use mas_flow::{status, FlowConfig, Rules};
use mas_merge::{reason, MergeConfig, Next, Outcome};
use mas_vocab::kinds::{ObligationState, Problem, Task};
use mas_vocab::{Kind, FIRST_ROUND};

/// Offers bad patches for the realm's task until there is none left, and returns the rounds
/// they were for.
async fn use_up(b: &Bench, person: &str, realm: &str) -> Vec<u32> {
    let actor = b.actor(realm);
    let mut rounds = Vec::new();
    while let [task] = &b.tasks(realm).await[..] {
        rounds.push(task.round);
        b.offer(person, realm, "tests/cheat.py").await;
        let outcome = one(&actor).await;
        let next = match &outcome {
            Outcome::Rejected { next, .. } => *next,
            other => panic!("{other:?}"),
        };
        rejected(outcome, reason::FORBIDDEN_PATH);
        let again = match b.tasks(realm).await.first() {
            Some(task) => Next::Reopened { round: task.round },
            None => Next::Exhausted,
        };
        assert_eq!(next, again);
    }
    // Nor was there ever another.
    let tasks = Task::template().realm(realm).into();
    let events = b.handle(names::FLOW).events(&tasks, 0, 1000, NOW).await;
    let events = events.unwrap().events;
    let outs = events.iter().filter(|e| e.kind == EventKind::Out);
    assert_eq!(outs.count(), rounds.len());
    rounds
}

/// `max_rounds = 3` means three attempts, no matter who started the count: the demo's expand
/// task and the flow rules' adapt tasks begin in the round the merge actor counts from.
#[tokio::test]
async fn three_rounds_are_three_attempts_from_fan_out_to_exhaustion() {
    let max_rounds = MergeConfig::new("b", "x").max_rounds;
    assert_eq!((FIRST_ROUND, max_rounds), (1, 3));

    let b = Bench::proposed().await;
    assert_eq!(use_up(&b, "alice", "a").await, [1, 2, 3]);

    let b = Bench::proposed().await;
    let runner = b.runner(truth);
    b.offer("alice", "a", "inventory_api/expand.py").await;
    b.expect_merge("a").await;
    drop(runner);
    let (flow, verifier) = (b.handle(names::FLOW), b.world.verifier());
    let rules = Rules::new(flow.clone(), verifier.clone(), FlowConfig::default());
    assert_eq!(rules.tick().await.unwrap().fanned_out.len(), 3);
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));

    assert_eq!(use_up(&b, "bob", "b").await, [1, 2, 3]);
    assert_eq!(b.obligation("b").await, (ObligationState::Exhausted, 3));
    assert_eq!(b.all::<Problem>().await.len(), 1);
    // The rules leave it at that.
    assert!(rules.tick().await.unwrap().is_idle());
    assert!(b.tasks("b").await.is_empty());
    let status = status(&flow, verifier, CONTRACT).await.unwrap();
    let printed = status.to_string();
    assert!(printed.contains("round 3, exhausted"), "{printed}");
}
