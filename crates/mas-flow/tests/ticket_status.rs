//! What people are told about tickets: what a job waits for, and what else was found.

mod common;
mod desk;

use std::time::Duration;

use common::{commit, BRIDGE, NOW};
use desk::{blocked, done, extra, need, patched, ticket, Desk, TICKET};
use mas_core::Space;
use mas_demo::names;
use mas_flow::{tickets, Awaits, TicketStatus, Tickets};
use mas_trust::{Phase, TaskRole};
use mas_vocab::kinds::*;
use mas_vocab::{transition, KitSelector, Typed, DEFAULT_SPACE};

const LEASE: Duration = Duration::from_secs(60);

/// What everybody sees, as data and as text.
async fn look(d: &Desk, ticket: Option<&str>) -> (Tickets, String) {
    let all = tickets(&d.s.flow(), d.s.world.verifier(), DEFAULT_SPACE, ticket).await;
    let all = all.unwrap();
    let text = all.at(mas_kernel::Clock::now(&*d.s.clock)).to_string();
    (all, text)
}

async fn awaits(d: &Desk) -> (Option<Awaits>, String) {
    let (mut all, text) = look(d, None).await;
    (all.tickets.remove(0).jobs.remove(0).awaits, text)
}

/// A patch of this job in realm b that nobody has decided on.
async fn undecided(d: &Desk) -> Typed<Patch> {
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", patched("Tests.")).await;
    d.s.all::<Patch>().await.remove(0)
}

/// Nobody can see which processes run, but which of them would have to do something next.
#[tokio::test]
async fn the_status_names_the_process_that_a_job_waits_for() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    let (all, text) = look(&d, None).await;
    assert_eq!(all.tickets[0].jobs, []);
    let flow = "no job yet, waits for the flow rules (mas run flow)";
    assert!(text.contains(flow), "{text}");

    d.settle().await;
    let (who, text) = awaits(&d).await;
    assert_eq!(who, Some(Awaits::Worker));
    let says = "nobody has the task, for less than a minute\n      waits for a worker (mas run \
                worker) of somebody who may work in b (patch_from in its policy)\n";
    assert!(text.contains(says), "{text}");
    let (_, agent, claimed) = d.claim("1").await;
    let (who, text) = awaits(&d).await;
    assert_eq!(who, None);
    assert!(!text.contains("waits for"), "{text}");
    agent
        .release(claimed.id(), claimed.fence, "later")
        .await
        .unwrap();

    d.hand_in("1", patched("Tests.")).await;
    let patch = d.s.all::<Patch>().await.remove(0);
    d.s.clock.advance(Duration::from_secs(180));
    let (who, text) = awaits(&d).await;
    assert_eq!(who, Some(Awaits::MergeActor));
    let says = format!(
        "no merge actor has patch #{} by bob, for 3 min\n      waits for the merge actor of b (mas \
         run merge)\n",
        patch.id()
    );
    assert!(text.contains(&says), "{text}");

    let merger = d.s.handle(&names::merge_actor("b"));
    let held = merger.claim(&patch.this(), LEASE, NOW).await.unwrap();
    let held = held.unwrap();
    let (who, text) = awaits(&d).await;
    assert_eq!(who, None);
    let says = format!(
        "merge-b judges patch #{} by bob, for less than a minute\n",
        patch.id()
    );
    assert!(text.contains(&says), "{text}");

    // It asks for the tests, and for those of somebody else's job.
    let request = |target: &str| VerifyRequest {
        realm: "b".into(),
        subject: commit(5),
        phase: Phase::Control,
        kit: KitSelector::PreExisting,
        tests_from: commit(5),
        base: commit(1),
        fixture: None,
        contract: TICKET.into(),
        target: target.into(),
        role: TaskRole::Test,
        obligation: None,
        runs: 1,
        policy: None,
    };
    d.put(&names::merge_actor("b"), &request("2")).await;
    assert_eq!(awaits(&d).await.0, None);
    let asked = d.put(&names::merge_actor("b"), &request("1")).await;
    let (who, text) = awaits(&d).await;
    assert_eq!(who, Some(Awaits::Runner));
    let says = "waits for a runner (mas run runner), as none has its tests";
    assert!(text.contains(says), "{text}");
    let runner = d.s.handle(names::RUNNER);
    let run = runner.claim(&asked.this(), LEASE, NOW).await.unwrap();
    assert!(run.is_some());
    assert_eq!(awaits(&d).await.0, None);

    // Given back, it waits again.
    merger
        .release(held.id(), held.fence, "the branch has moved")
        .await
        .unwrap();
    let (who, text) = awaits(&d).await;
    assert_eq!(who, Some(Awaits::MergeActor));
    assert!(text.contains("the branch has moved"), "{text}");
}

#[tokio::test]
async fn what_waits_for_a_person_does_not_wait_for_a_process() {
    let d = Desk::new().await;
    undecided(&d).await;
    let raise = |key: &str| Problem {
        key: key.into(),
        state: IssueState::Open,
        text: "The tests fail anyway.".into(),
    };
    // Of another ticket, of another realm, and by somebody who judges nothing here.
    let key = format!("{TICKET}/tests-fail-without-patch:b#9");
    let other = format!("{TICKET}0/tests-fail-without-patch:b#9");
    let merger = names::merge_actor("b");
    d.put(&merger, &raise(&other)).await;
    let elsewhere = format!("{TICKET}/tests-fail-without-patch:a#9");
    d.put(&names::merge_actor("a"), &raise(&elsewhere)).await;
    let owner = names::owner("alice");
    let by_alice = format!("{TICKET}/tests-fail-without-patch:b#1");
    d.put(&owner, &raise(&by_alice)).await;
    assert_eq!(awaits(&d).await.0, Some(Awaits::MergeActor));

    d.put(&merger, &raise(&key)).await;
    let (who, text) = awaits(&d).await;
    assert_eq!(who, Some(Awaits::Person(key.clone())));
    let says =
        format!("waits for a person: open problem {key}, see mas problem list --ticket {TICKET}\n");
    assert!(text.contains(&says), "{text}");
}

/// A report that nobody has looked at yet.
#[tokio::test]
async fn between_two_tasks_it_is_the_turn_of_the_flow_rules() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![need("a", "Field")])).await;
    let (who, text) = awaits(&d).await;
    assert_eq!(who, Some(Awaits::Flow));
    let says = "    waits for the flow rules (mas run flow)\n";
    assert!(text.contains(says), "{text}");
    d.settle().await;
    assert_eq!(awaits(&d).await.0, None, "it waits for a job");
}

#[tokio::test]
async fn what_is_cut_says_where_all_of_it_is() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    let long = format!("Four places.\n{}The end.", "- one\n".repeat(200));
    d.hand_in("1", done(&long)).await;
    d.settle().await;
    let (all, text) = look(&d, None).await;
    let says = format!("... (all of it: mas ticket show {TICKET} --json)\n");
    assert!(text.contains(&says), "{text}");
    assert_eq!(all.tickets[0].jobs[0].summary.as_deref(), Some(&*long));
}

fn found(status: &TicketStatus) -> Vec<(u32, &str, Option<&str>)> {
    let all = status.follow_ups.iter();
    all.map(|f| (f.number, &*f.body, f.taken_up.as_deref()))
        .collect()
}

/// Without GitHub nothing makes tickets of it, so people have to be able to.
#[tokio::test]
async fn what_else_was_found_is_told_until_somebody_takes_it_up() {
    let d = Desk::new().await;
    // By hand, as without GitHub.
    let by_hand = |id: &str, realm: &str, title: &str| Ticket {
        title: title.into(),
        url: None,
        shown: None,
        approved_by: None,
        approval: None,
        ..ticket(id, realm, Wants::Answer)
    };
    let bob = names::owner("bob");
    d.put(&bob, &by_hand("first", "b", "Who uses it?")).await;
    d.settle().await;
    let mut d = d;
    d.id = "first".into();
    let more = vec![extra("a", "Old docs"), extra("c", "A typo")];
    d.hand_in(
        "1",
        Report {
            found: more,
            ..done("Nobody.")
        },
    )
    .await;
    d.settle().await;

    let (all, text) = look(&d, None).await;
    assert!(!all.has_bridge);
    assert_eq!(all.tickets[0].state, TicketState::Done);
    let (docs, typo) = ("All about Old docs.", "All about A typo.");
    assert_eq!(found(&all.tickets[0]), [(1, docs, None), (2, typo, None)]);
    assert!(
        text.contains("follow-up 1, realm a, not taken up: Old docs\n"),
        "{text}"
    );
    let left = |all: &Tickets| {
        let left = all
            .not_taken_up()
            .map(|(t, f)| (t.ticket.clone(), f.number));
        left.collect::<Vec<_>>()
    };
    assert_eq!(left(&all), [("first".into(), 1), ("first".into(), 2)]);

    // A ticket of that name takes it up, one for another realm or by a stranger does not.
    let (alice, carol) = (names::owner("alice"), names::owner("carol"));
    d.put(&carol, &by_hand("other", "c", "old docs")).await;
    d.put(&carol, &by_hand("foreign", "a", "Old docs")).await;
    assert_eq!(left(&look(&d, None).await.0).len(), 2);
    d.put(&alice, &by_hand("docs", "a", "old  docs")).await;
    // Also if one looks at the one ticket only.
    for ticket in [None, Some("first")] {
        let (all, text) = look(&d, ticket).await;
        let first = all.tickets.iter().find(|t| t.ticket == "first").unwrap();
        assert_eq!(found(first), [(1, docs, Some("docs")), (2, typo, None)]);
        assert_eq!(left(&all), [("first".into(), 2)]);
        let says = "follow-up 1, realm a, taken up as ticket docs: Old docs\n";
        assert!(text.contains(says), "{text}");
        assert!(!all.has_bridge);
    }

    // The bridge shows itself by what it writes.
    d.put(BRIDGE, &ticket("acme.shop.12", "b", Wants::Answer))
        .await;
    for ticket in [None, Some("first")] {
        assert!(look(&d, ticket).await.0.has_bridge);
    }
    let follow_up = d.s.all::<FollowUp>().await.remove(1);
    let filed = FollowUp {
        state: FollowUpState::Filed,
        url: Some("https://github.com/acme/c/issues/3".into()),
        ..follow_up.item.clone()
    };
    let bridge = d.s.handle(BRIDGE);
    let done = transition(&bridge, &follow_up, &filed, NOW).await.unwrap();
    done.unwrap();
    let (all, text) = look(&d, None).await;
    assert_eq!(left(&all), []);
    let says = "follow-up 2, realm c, filed https://github.com/acme/c/issues/3: A typo\n";
    assert!(text.contains(says), "{text}");
}

/// Of a ticket that was taken back, nobody has to do anything, not even look at what it found.
#[tokio::test]
async fn nothing_is_left_over_of_a_withdrawn_ticket() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let more = vec![need("a", "Field"), extra("c", "Beside")];
    d.hand_in("1", blocked(&[], more)).await;
    d.settle().await;
    let left = |all: Tickets| all.not_taken_up().count();
    assert_eq!(left(look(&d, None).await.0), 1);
    d.withdraw().await;
    // Before the rules have taken it away.
    assert_eq!(d.s.all::<FollowUp>().await.len(), 1);
    assert_eq!(left(look(&d, None).await.0), 0);
}
