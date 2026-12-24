//! The other actors are killed, stopped and doubled.

use std::time::Duration;

use mas_core::{Event, EventKind};
use mas_demo::{names, CONSUMERS, PERSONS};
use mas_trust::TaskRole;
use mas_vocab::kinds::{Evidence, MergeRecord, Obligation, Patch, Task, VerifyRequest};
use mas_vocab::Typed;

use crate::stage::{actors, second, Setup, Stage};

fn gated(who: &[&'static str]) -> Setup {
    Setup {
        lease: Duration::from_secs(2),
        gated: who.to_vec(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_killed_during_a_run_takes_the_tests_with_it() {
    let mut stage = Stage::open(gated(&[names::RUNNER])).await;
    let tests = stage.gate(names::RUNNER);
    tests.hold(1);
    tests.hold(4);
    actors().iter().for_each(|name| stage.start(name));
    stage.propose().await;
    for n in [1, 4] {
        let running = tests.begun(n).await;
        stage.kill(names::RUNNER);
        // They would wait for a long time yet.
        stage.gone(running).await;
        stage.start(names::RUNNER);
    }
    stage.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_killed_before_and_after_it_published() {
    let mut stage = Stage::open(gated(&["alice", "bob", "carol"])).await;
    for person in ["alice", "bob", "carol"] {
        stage.gate(person).hold(1);
    }
    actors().iter().for_each(|name| stage.start(name));
    stage.propose().await;
    for (person, pause) in [("alice", 0), ("bob", 0), ("carol", 40)] {
        let (worker, agent) = (names::agent(person), stage.gate(person));
        let working = agent.begun(1).await;
        if pause > 0 {
            // The agent does its work, and the worker dies somewhere on the way from there
            // to the patch.
            agent.let_go(1);
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
        stage.kill(&worker);
        stage.gone(working).await;
        stage.start(&worker);
        let by_worker = |_: &_, p: &Typed<Patch>| p.author == person;
        stage.event("a patch", by_worker).await;
        stage.restart(&worker);
    }
    stage
        .event::<Patch>("a patch", |_, p| p.author == "dave")
        .await;
    stage.restart("agent-dave");
    stage.finish().await;
}

/// The flow rules die after everything they have to react to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_flow_rules_killed_over_and_over() {
    let mut stage = Stage::busy(Setup::default()).await;
    let expanded = |_: &_, r: &Typed<MergeRecord>| r.role == TaskRole::Expand;
    stage.event("the first merge", expanded).await;
    stage.restart(names::FLOW);
    for realm in CONSUMERS {
        let obligation = |_: &_, o: &Typed<Obligation>| o.realm == realm;
        stage.event("an obligation", obligation).await;
        stage.restart(names::FLOW);
    }
    for realm in CONSUMERS {
        stage
            .event::<MergeRecord>("a merge", |_, r| r.realm == realm)
            .await;
        stage.kill(names::FLOW);
        tokio::time::sleep(Duration::from_millis(100)).await;
        stage.start(names::FLOW);
    }
    let removal = |_: &_, t: &Typed<Task>| t.role == TaskRole::Contract;
    stage.event("the removal task", removal).await;
    stage.restart(names::FLOW);
    stage.finish().await;
}

/// Two processes of every participant from the beginning. Halfway through, one of each
/// dies, not always the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_of_everybody() {
    let mut stage = Stage::open(Setup::default()).await;
    for name in actors() {
        stage.start(&name);
        stage.start(&second(&name));
    }
    stage.propose().await;
    stage
        .claimed::<VerifyRequest>(|r| r.role == TaskRole::Adapt)
        .await;
    for (n, name) in actors().iter().enumerate() {
        let victim = if n % 2 == 0 {
            name.clone()
        } else {
            second(name)
        };
        stage.kill(&victim);
    }
    stage.finish().await;
}

fn expired<T>(event: &Event, _: &Typed<T>) -> bool {
    event.kind == EventKind::Expired
}

/// A worker and a runner are stopped until others have taken over their work. They go on
/// while the others are still at it, so that both could hand in the same thing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_results_do_not_count() {
    let mut stage = Stage::open(gated(&["bob", names::RUNNER])).await;
    let (agent, tests) = (stage.gate("bob"), stage.gate(names::RUNNER));
    for n in [1, 2] {
        agent.hold(n);
        tests.hold(n);
    }
    actors().iter().for_each(|name| stage.start(name));
    stage.propose().await;

    for (name, gate) in [
        (names::RUNNER.to_owned(), &tests),
        (names::agent("bob"), &agent),
    ] {
        gate.begun(1).await;
        stage.freeze(&name);
        gate.let_go(1);
        if name == names::RUNNER {
            stage
                .event::<VerifyRequest>("the end of a lease", expired)
                .await;
        } else {
            stage.event::<Task>("the end of a lease", expired).await;
        }
        // Once the pause after an expired lease is over, it is offered before all others.
        tokio::time::sleep(Duration::from_millis(500)).await;
        stage.start(&second(&name));
        gate.begun(2).await;
        stage.thaw(&name);
        stage.logged(&name, "lost").await;
        gate.let_go(2);
    }
    stage.removal().await;

    for (event, task) in stage.events::<Task>().await {
        if event.kind == EventKind::Taken && task.realm == "b" {
            // The second lease on it, not the first.
            assert_eq!(task.envelope.attempt, 1);
        }
    }
    let requests = stage.events::<VerifyRequest>().await;
    let late = requests.iter().find(|(e, r)| expired(e, r)).unwrap().1.id();
    let taken =
        |(e, r): &&(Event, Typed<VerifyRequest>)| e.kind == EventKind::Taken && r.id() == late;
    let taken: Vec<_> = requests.iter().filter(taken).collect();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].1.envelope.attempt, 1);
    let answers = stage.events::<Evidence>().await;
    for (_, a) in &answers {
        let same = answers.iter().filter(|(_, b)| a.request == b.request);
        assert_eq!(same.count(), 1, "answered twice: {:?}", a.request);
    }
    let patches = stage.events::<Patch>().await;
    let patches = patches.iter().filter(|(e, _)| e.kind == EventKind::Out);
    assert_eq!(patches.count(), PERSONS.len() + 1);
    stage.finish().await;
}
