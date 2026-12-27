//! Section 14: from a ticket to its last merge, and what can go wrong on the way.

mod common;
mod desk;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use common::{commit, Setup, BRIDGE, NOW};
use desk::{blocked, done, extra, need, owner_of, patched, said, ticket, Desk, Mode, TICKET};
use mas_core::{OutOpts, Space, Step, Tuple};
use mas_demo::names;
use mas_flow::{status, tickets, Activity, FlowConfig};
use mas_trust::{Revocation, Role, TaskRole, TrustPolicy as Trusted};
use mas_vocab::kinds::*;
use mas_vocab::{rd_kind, transition, with_run, Kind, StepExt, DEFAULT_SPACE};
use tokio_util::sync::CancellationToken;

/// The keys of all tasks that there have been for the ticket, without its id.
async fn issued(d: &Desk) -> Vec<String> {
    let mut all = d.history::<Task>().await;
    all.retain(|t| t.contract == d.id);
    let key = |t: &Task| t.key().replace(&format!("/{}/", d.id), "/");
    all.iter().map(|t| key(t)).collect()
}

/// A job that waits for another in a second realm, and goes on with what came out of that.
async fn whole_story(mode: Mode) {
    let d = Desk::with(mode).await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/1"]);

    let found = vec![need("a", "Price field"), extra("c", "Old docs")];
    d.hand_in("1", blocked(&[], found)).await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting open");
    assert_eq!(d.tasks().await, ["a/test/2/1"]);
    let second = d.job("2").await;
    assert_eq!((&*second.realm, second.depth), ("a", 1));
    assert_eq!(second.found_by.as_deref(), Some("1"));
    let about = d.told("2", "job").await;
    assert!(about.contains("> All about Price field."), "{about}");

    d.hand_in("2", patched("Tests for the field.")).await;
    d.settle().await;
    // Nothing but the word of the merge actor counts.
    assert_eq!(
        (d.states().await, d.tasks().await.len()),
        ("waiting open".into(), 0)
    );
    let with_tests = d.accept_tests("2").await;
    d.settle().await;
    let task = d.task("2").await;
    assert_eq!(
        (task.role, task.base_hint.clone()),
        (TaskRole::Code, Some(with_tests))
    );
    assert_eq!(d.job("2").await.role, TaskRole::Code);
    d.hand_in("2", patched("The field is there.")).await;
    let merged = d.merge("2").await;
    d.settle().await;
    let result = d.job("2").await.result.clone().unwrap();
    assert_eq!(result.commit, Some(merged.clone()));
    assert_eq!(result.summary, "The field is there.");

    assert_eq!(d.states().await, "open done");
    let result = d.told("1", "result of job 2").await;
    assert!(result.contains(merged.as_str()), "{result}");
    assert!(result.contains("> The field is there."), "{result}");
    d.finish("1").await;
    assert_eq!(d.states().await, "done done");
    assert_eq!(d.the_ticket().await.state, TicketState::Done);

    // Nothing got lost, and nothing was there twice.
    let all = [
        "b/test/1/1",
        "a/test/2/1",
        "a/code/2/1",
        "b/test/1/1",
        "b/code/1/1",
    ];
    assert_eq!(issued(&d).await, all);
    let follow_ups = d.history::<FollowUp>().await;
    assert_eq!(follow_ups.len(), 1);
    let f = &follow_ups[0];
    assert_eq!(
        (&*f.realm, &*f.title, f.state),
        ("c", "Old docs", FollowUpState::Wanted)
    );
    assert!(d.s.all::<Report>().await.is_empty() && d.problems().await.is_empty());
}

#[tokio::test]
async fn a_ticket_goes_from_its_approval_to_its_last_merge() {
    whole_story(Mode::Alone).await;
}

#[tokio::test]
async fn it_does_if_another_copy_is_always_faster() {
    whole_story(Mode::Overtaken).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_does_with_two_copies_at_once() {
    for _ in 0..3 {
        whole_story(Mode::Two).await;
    }
}

#[tokio::test]
async fn it_does_if_the_rules_break_off_before_and_after_their_steps() {
    whole_story(Mode::Crashing).await;
}

/// Every fourth moment of a pass in each of four spaces, which is faster than all in one.
async fn at_every_moment<F>(from: fn(usize) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let shares = [0, 1, 2, 3].map(|first| tokio::spawn(from(first)));
    for share in shares {
        share.await.unwrap();
    }
}

/// Whatever others do comes at each moment of a pass once, for a ticket of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn it_does_not_matter_when_the_others_act() {
    at_every_moment(act_during_passes).await;
}

async fn act_during_passes(first: usize) {
    let mut d = Desk::new().await;
    let mut in_time = true;
    for calls in (first..).step_by(4) {
        if !in_time {
            break;
        }
        in_time = false;
        d.id = format!("acme.shop.{}", calls + 100);
        let open = async { _ = d.open("b", Wants::Code).await };
        in_time |= d.during(calls, open).await;
        d.settle().await;

        let found = vec![need("a", "Price field"), extra("c", "Old docs")];
        let report = async { _ = d.hand_in("1", blocked(&[], found)).await };
        in_time |= d.during(calls, report).await;
        d.settle().await;
        for job in ["2", "1"] {
            let offer = async { _ = d.hand_in(job, patched("Tests.")).await };
            in_time |= d.during(calls, offer).await;
            let accept = async { _ = d.accept_tests(job).await };
            in_time |= d.during(calls, accept).await;
            d.settle().await;
            let code = async { _ = d.hand_in(job, patched("Code.")).await };
            if job == "1" {
                code.await;
                d.settle().await;
                let merge = async { _ = d.merge(job).await };
                in_time |= d.during(calls, merge).await;
            } else {
                // Judged at once, even before the report has been looked at.
                let both = async {
                    code.await;
                    d.merge(job).await;
                };
                in_time |= d.during(calls, both).await;
            }
            d.settle().await;
            assert_eq!(d.job(job).await.state, JobState::Done);
        }
        assert_eq!(d.the_ticket().await.state, TicketState::Done, "{calls}");
        assert_eq!(issued(&d).await.len(), 5, "{calls}: {:?}", issued(&d).await);
        assert!(d.s.all::<Report>().await.is_empty());
    }
}

/// Another copy of the rules does the same or more in the middle of a pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_that_is_overtaken_neither_doubles_nor_takes_away_anything() {
    at_every_moment(overtake_passes).await;
}

async fn overtake_passes(first: usize) {
    let mut d = Desk::new().await;
    let mut in_time = true;
    for calls in (first..).step_by(4) {
        if !in_time {
            break;
        }
        d.id = format!("acme.shop.{}", calls + 100);
        d.open("b", Wants::Answer).await;
        d.settle().await;
        // Both see that the task is gone.
        d.waste("1").await;
        in_time = d.during(calls, d.another_pass()).await;
        d.settle().await;
        assert_eq!(issued(&d).await, ["b/answer/1/1"; 2], "{calls}");

        // One sees a job that has failed, and then the report of the next attempt.
        d.wear_out("1", "no").await;
        d.settle().await;
        let problem = d.problems().await.remove(0);
        let next = async {
            d.close("bob", &problem, None).await;
            d.another_pass().await;
            d.hand_in("1", done("It is 42.")).await;
        };
        in_time |= d.during(calls, next).await;
        d.settle().await;
        assert_eq!(d.states().await, "done", "{calls}");
    }
}

#[tokio::test]
async fn a_ticket_can_be_withdrawn_at_any_moment_of_a_pass() {
    let mut d = Desk::new().await;
    let mut in_time = true;
    for calls in 0.. {
        if !in_time {
            break;
        }
        d.id = format!("acme.shop.{}", calls + 100);
        d.open("b", Wants::Code).await;
        d.settle().await;
        let found = vec![need("a", "Price field"), extra("c", "Old docs")];
        d.hand_in("1", blocked(&[], found)).await;
        in_time = d.during(calls, d.withdraw()).await;
        d.settle().await;
        let jobs = d.states().await;
        assert!(
            ["dropped", "dropped dropped"].contains(&&*jobs),
            "{calls}: {jobs}"
        );
        assert!(d.live_tasks().await.is_empty(), "{calls}");
        assert!(d.s.all::<Report>().await.is_empty());
        assert!(d.s.all::<FollowUp>().await.is_empty());
    }
}

#[tokio::test]
async fn a_question_is_answered_without_a_merge() {
    let d = Desk::new().await;
    // Realm d takes no code for tickets.
    d.open("d", Wants::Answer).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["d/answer/1/1"]);
    d.hand_in("1", done("  ")).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["d/answer/1/2"]);
    d.hand_in("1", done("It is 42.")).await;
    d.settle().await;
    let result = d.job("1").await.result.clone().unwrap();
    assert_eq!((&*result.summary, result.commit), ("It is 42.", None));
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

// --- what counts --------------------------------------------------------------------------------

#[tokio::test]
async fn a_report_counts_only_with_the_task_it_is_about() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    let task = d.task("1").await;
    let found = vec![need("a", "A trap"), extra("c", "Another")];
    let report = Report {
        found,
        ..done("I say so.")
    };

    // By somebody who has never had it.
    let stranger = names::agent("dave");
    d.put(&stranger, &Desk::on(&task, "dave", report.clone()))
        .await;
    let ticks = d.settle().await;
    assert_eq!(ticks[0].discarded, [task.key()]);

    // By somebody who has it, and does not give it back with the report.
    let (_, agent, claimed) = d.claim("1").await;
    d.put(
        &names::agent("bob"),
        &Desk::on(&task, "bob", report.clone()),
    )
    .await;
    d.settle().await;
    agent
        .release(claimed.id(), claimed.fence, "later")
        .await
        .unwrap();

    // In the step that consumes another task, which is put back.
    d.s.clock.advance(Duration::from_secs(3600));
    let report = Desk::on(&task, "bob", report);
    let forged = Report {
        round: 7,
        task: task.key().replace("/1/1", "/1/7"),
        ..report.clone()
    };
    let (_, agent, claimed) = d.claim("1").await;
    let step = Step::new().guard(claimed.consume());
    let step = step.out_kind(DEFAULT_SPACE, &forged).unwrap();
    agent.step(&step, NOW).await.unwrap().unwrap();
    let ticks = d.settle().await;
    let restored: Vec<_> = ticks.iter().flat_map(|t| &t.restored).collect();
    assert_eq!(restored, [&task.key()]);

    // For another person.
    let (_, agent, claimed) = d.claim("1").await;
    let step = Step::new().guard(claimed.consume());
    let forged = Report {
        author: "alice".into(),
        ..report
    };
    let step = step.out_kind(DEFAULT_SPACE, &forged).unwrap();
    agent.step(&step, NOW).await.unwrap().unwrap();
    d.settle().await;

    assert_eq!(
        (d.states().await, d.tasks().await),
        ("open".into(), vec!["b/answer/1/1".into()])
    );
    assert!(d.s.all::<FollowUp>().await.is_empty());
    assert_eq!(d.job("1").await.result, None);
}

/// Whose work a realm accepts is for its owner to say.
#[tokio::test]
async fn a_report_counts_only_by_people_whose_work_the_realm_accepts() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    // Carol works for her own realm, and the hub lets her agent take any task.
    let found = vec![question("a", "A trap"), extra("c", "Another")];
    let report = Report {
        found,
        ..done("I say so.")
    };
    d.hand_in_by("carol", "1", report.clone()).await;
    let ticks = d.settle().await;
    let key = d.task("1").await.key();
    assert_eq!(ticks[0].discarded, [&*key]);
    let restored: Vec<_> = ticks.iter().flat_map(|t| &t.restored).collect();
    assert_eq!(restored, [&key]);
    assert_eq!(d.states().await, "open");
    assert_eq!(d.job("1").await.result, None);
    assert!(d.s.all::<FollowUp>().await.is_empty());

    let accept = |p: &mut mas_trust::Policy| p.patch_from.push("carol".into());
    d.publish("b", 3, accept).await;
    d.hand_in_by("carol", "1", report).await;
    d.settle().await;
    assert_eq!(d.states().await, "done open");
    assert_eq!(d.s.all::<FollowUp>().await.len(), 1);
}

/// Owners may write tasks, but for tickets the rules do.
#[tokio::test]
async fn a_task_by_an_owner_leads_to_nothing() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![question("c", "Look at the logs")]))
        .await;
    d.settle().await;
    let planted = Task {
        realm: "b".into(),
        target: "1".into(),
        ..d.task("2").await.item.clone()
    };
    d.put(&names::owner("dave"), &planted).await;
    let agent = d.s.handle(&names::agent("dave"));
    let template = Task::template().contract(TICKET).target("1");
    let claimed = agent.claim(&template, Duration::from_secs(60), NOW).await;
    let step = Step::new().guard(claimed.unwrap().unwrap().consume());
    let report = Desk::on(&planted, "dave", done("All of it is done."));
    let step = step.out_kind(DEFAULT_SPACE, &report).unwrap();
    agent.step(&step, NOW).await.unwrap().unwrap();
    d.put(&names::owner("dave"), &planted).await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting open");
    assert_eq!(d.tasks().await, ["c/answer/2/1"]);
    assert!(d.s.all::<Report>().await.is_empty());
}

#[tokio::test]
async fn tests_and_merges_count_only_by_the_merge_actor_of_the_realm() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let tests = Tests {
        ticket: TICKET.into(),
        job: "1".into(),
        realm: "b".into(),
        round: 1,
        base: commit(1),
        commit: commit(2),
        diff: mas_trust::Digest::of_bytes("x"),
        patch: 1,
        author: "carol".into(),
        touched: vec![],
    };
    d.put(&names::merge_actor("c"), &tests).await;
    let record = d.s.record_of(TICKET, "b", TaskRole::Code, "1", commit(3));
    let forged =
        d.s.signed_by(d.s.world.key(&names::merge_actor("c")).unwrap(), record);
    d.put(&names::merge_actor("c"), &forged).await;
    d.settle().await;
    assert_eq!(
        (d.states().await, d.tasks().await),
        ("open".into(), vec!["b/test/1/1".into()])
    );

    // Nor do those of another job.
    let other = d.s.record_of(TICKET, "b", TaskRole::Code, "2", commit(4));
    d.put(&names::merge_actor("b"), &other).await;
    d.settle().await;
    assert_eq!(d.states().await, "open");
}

#[tokio::test]
async fn what_nobody_can_read_does_not_keep_a_ticket_open() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    let agent = d.s.handle(&names::agent("dave"));
    let garbled = Tuple::new(DEFAULT_SPACE, Report::KIND).field("ticket", TICKET);
    agent.out(garbled, OutOpts::new()).await.unwrap();
    d.hand_in("1", done("Yes.")).await;
    d.settle().await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
    assert!(d
        .s
        .flow()
        .rd(&Report::template(), NOW)
        .await
        .unwrap()
        .is_none());
}

/// By the hub's permissions any owner can take any ticket.
#[tokio::test]
async fn a_ticket_that_somebody_took_or_replaced_is_put_back() {
    for replaced in [false, true] {
        let d = Desk::new().await;
        d.open("b", Wants::Code).await;
        d.settle().await;
        let mut step = Step::new().take(d.the_ticket().await.this());
        if replaced {
            let forged = ticket(TICKET, "d", Wants::Answer);
            step = step.out_kind(DEFAULT_SPACE, &forged).unwrap();
        }
        let dave = d.s.owner("dave");
        dave.step(&step, NOW).await.unwrap().unwrap();
        let ticks = d.settle().await;
        assert_eq!(ticks[0].restored, [TICKET], "{replaced}");
        let there = d.the_ticket().await;
        assert_eq!((&*there.realm, there.state), ("b", TicketState::Open));
        assert_eq!(d.tasks().await, ["b/test/1/1"]);
    }
}

/// Before the bridge writes one, any owner could otherwise take the name of an issue, and so what
/// is merged for it.
#[tokio::test]
async fn an_owner_starts_nothing_under_the_name_of_an_issue() {
    let (d, bob) = (Desk::new().await, names::owner("bob"));
    for (id, wants) in [
        ("acme.pricing.7", Wants::Code),
        ("acme.pricing.7+2", Wants::Answer),
    ] {
        d.put(&bob, &ticket(id, "b", wants)).await;
    }
    d.settle().await;
    assert!(d.s.all::<Job>().await.is_empty() && d.live_tasks().await.is_empty());

    // The same by the bridge, and one by the owner that is called like no issue.
    d.put(BRIDGE, &ticket("acme.pricing.7+3", "b", Wants::Code))
        .await;
    d.put(&bob, &ticket("discounts", "b", Wants::Code)).await;
    d.settle().await;
    let mut jobs: Vec<_> = d.s.all::<Job>().await.iter().map(|j| j.key()).collect();
    jobs.sort();
    assert_eq!(jobs, ["acme.pricing.7+3/1", "discounts/1"]);
}

#[tokio::test]
async fn a_task_that_vanished_is_put_back_as_it_was() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let before = d.task("1").await;
    d.waste("1").await;
    let ticks = d.settle().await;
    assert_eq!(ticks[0].restored, [before.key()]);
    assert_eq!(d.task("1").await.item, before.item);
}

/// An agent whose reports do not count may work on it again and again, each time for nothing.
#[tokio::test]
async fn a_task_that_vanishes_again_and_again_is_for_people() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    for n in 1..=10 {
        assert_eq!(d.tasks().await, ["b/answer/1/1"], "{n}");
        d.hand_in_by("carol", "1", done("Yes.")).await;
        d.settle().await;
    }
    assert_eq!(
        (d.states().await, d.tasks().await.len()),
        ("failed".into(), 0)
    );
    let problem = d.problems().await.remove(0);
    let who = names::agent("carol");
    assert!(
        problem.text.contains(&who) && problem.text.contains("patch_from"),
        "{}",
        problem.text
    );
    d.close("bob", &problem, None).await;
    d.settle().await;
    d.hand_in("1", done("No.")).await;
    d.settle().await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

/// Nobody else would say that it is done.
#[tokio::test]
async fn a_ticket_taken_right_before_its_end_comes_back() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    d.hand_in("1", done("Yes.")).await;
    let tick = d.rules_on(d.s.flow()).tick().await.unwrap();
    assert_eq!(tick.jobs.len(), 1);
    assert_eq!(d.the_ticket().await.state, TicketState::Open);
    let take = || async {
        let step = Step::new().take(d.the_ticket().await.this());
        d.s.owner("dave").step(&step, NOW).await.unwrap().unwrap();
    };
    take().await;
    d.settle().await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);

    // Afterwards, there is nothing that needs it.
    take().await;
    assert!(d.settle().await.is_empty());
}

// --- reports ------------------------------------------------------------------------------------

#[tokio::test]
async fn work_that_the_ticket_has_already_is_not_there_twice() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let found = vec![
        // It is needed as well.
        extra("a", "Price Field"),
        need("a", "Price field"),
        need("a", " price  FIELD "),
        extra("c", "Old docs"),
        extra("c", "old docs"),
        // Another realm, another kind of work.
        need("c", "Price field"),
        Found {
            wants: Wants::Answer,
            ..need("a", "Price field")
        },
        // This very job.
        extra("b", "discounts"),
    ];
    d.hand_in("1", blocked(&[], found)).await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting open open open");
    assert_eq!(d.job("1").await.needs, ["2", "3", "4"]);
    assert_eq!(d.s.all::<FollowUp>().await.len(), 1);

    // A second job names one of the others, and work of its own.
    d.hand_in(
        "3",
        blocked(&[], vec![need("a", "price field"), extra("c", "OLD DOCS")]),
    )
    .await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting open waiting open");
    assert_eq!(d.job("3").await.needs, ["2"]);
    assert_eq!(d.s.all::<FollowUp>().await.len(), 1);
}

#[tokio::test]
async fn a_round_that_led_to_nothing_is_done_again_a_few_times() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", done("Nothing to do.")).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/2"]);
    let why = d.told("1", "report of round 1").await;
    assert!(
        why.contains("changed nothing") && why.contains("> Nothing to do."),
        "{why}"
    );

    // Naming itself, a job that does not exist, or nothing is no reason to wait.
    d.hand_in("1", blocked(&["1", "9"], vec![])).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/3"]);
    assert!(d
        .told("1", "report of round 1")
        .await
        .contains("Nothing to do."));
    let lost = Report {
        summary: "The price list is not there.".into(),
        ..blocked(&["9"], vec![])
    };
    d.hand_in("1", lost).await;
    d.settle().await;
    let job = d.job("1").await;
    assert_eq!((job.state, d.tasks().await.len()), (JobState::Failed, 0));
    let why = job.why.clone().unwrap();
    for part in ["Round 3", "named none", "The price list is not there."] {
        assert!(why.contains(part), "{why}");
    }
}

/// Asking an agent the same three times costs somebody three runs.
#[tokio::test]
async fn a_question_goes_to_a_person_at_once() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    // What it found is no question, even if it forgot to say that the work needs it.
    let forgot = blocked(&[], vec![extra("c", "Price list")]);
    d.hand_in("1", forgot).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/2"]);

    let asks = Report {
        summary: "Which of the two addresses is meant?".into(),
        ..blocked(&[], vec![])
    };
    d.hand_in("1", asks).await;
    d.settle().await;
    let job = d.job("1").await;
    assert_eq!((job.state, d.tasks().await.len()), (JobState::Failed, 0));
    let why = job.why.clone().unwrap();
    assert!(
        why.contains("Which of the two addresses is meant?"),
        "{why}"
    );
}

/// The merge actor may have put out another task when the job goes back to its tests.
#[tokio::test]
async fn a_task_for_another_role_does_not_keep_the_job_from_its_own() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", patched("Tests.")).await;
    d.accept_tests("1").await;
    d.settle().await;
    let code = d.task("1").await.item.clone();
    d.hand_in("1", said(ReportOutcome::TestsWrong, "They are wrong."))
        .await;
    d.put(&names::merge_actor("b"), &code.with_round(2)).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/code/1/2"]);
    assert_eq!(d.job("1").await.role, TaskRole::Test);
    d.waste("1").await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/2"]);
    let why = d.told("1", "report of round 2").await;
    assert!(why.contains("> They are wrong."), "{why}");
}

/// Anybody can offer a patch for a job. It must not cost the job the next round.
#[tokio::test]
async fn a_patch_that_nobody_asked_for_only_delays_the_next_round() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let task = d.task("1").await;
    let stray = d.s.patch("dave", &task);
    d.put(&names::agent("dave"), &stray).await;
    d.hand_in("1", done("Nothing to do.")).await;
    d.settle().await;
    assert!(d.tasks().await.is_empty());
    d.turn_down("1", reason::AUTHOR_NOT_ADMITTED, None).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/2"]);
    let why = d.told("1", "report of round 1").await;
    assert!(why.contains("> Nothing to do."), "{why}");

    // For a question, no merge actor has to say anything.
    let d = Desk::new().await;
    d.open("d", Wants::Answer).await;
    d.settle().await;
    let stray = d.s.patch("bob", &d.task("1").await.item);
    d.put(&names::agent("bob"), &stray).await;
    d.hand_in("1", done("")).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["d/answer/1/2"]);
}

/// The other jobs may have done all there was to do.
#[tokio::test]
async fn done_without_a_patch_is_fine_after_waiting() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![need("a", "Price field")]))
        .await;
    d.settle().await;
    d.finish("2").await;
    d.hand_in("1", done("The new field was enough.")).await;
    d.settle().await;
    assert_eq!(d.states().await, "done done");
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

#[tokio::test]
async fn code_without_a_patch_is_not_done_if_its_tests_still_fail() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![need("a", "Price field")]))
        .await;
    d.settle().await;
    d.finish("2").await;
    // These failed with the work of job 2.
    d.hand_in("1", patched("Tests.")).await;
    d.accept_tests("1").await;
    d.settle().await;
    d.hand_in("1", done("I think that this works.")).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/code/1/2"]);
}

/// Work that wants an answer and no code.
fn question(realm: &str, title: &str) -> Found {
    Found {
        wants: Wants::Answer,
        ..need(realm, title)
    }
}

#[tokio::test]
async fn an_answer_has_done_nobody_elses_work() {
    for with_tests in [false, true] {
        let d = Desk::new().await;
        d.open("b", Wants::Code).await;
        d.settle().await;
        if with_tests {
            d.hand_in("1", patched("Tests.")).await;
            d.accept_tests("1").await;
            d.settle().await;
        }
        let role = if with_tests { "code" } else { "test" };
        d.hand_in("1", blocked(&[], vec![question("a", "Which field?")]))
            .await;
        d.settle().await;
        d.hand_in("2", done("It is ipFamily.")).await;
        d.settle().await;
        assert_eq!(d.tasks().await, [format!("b/{role}/1/1")]);
        d.hand_in("1", done("")).await;
        d.settle().await;
        assert_eq!(d.states().await, "open done");
        assert_eq!(d.tasks().await, [format!("b/{role}/1/2")]);
    }
}

/// They failed with everything that was merged before they were accepted, so that something is
/// missing whoever looks.
#[tokio::test]
async fn tests_that_were_right_do_not_end_a_job() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![need("a", "Price field")]))
        .await;
    d.settle().await;
    d.finish("2").await;
    d.hand_in("1", patched("Tests.")).await;
    d.accept_tests("1").await;
    d.settle().await;
    d.hand_in("1", said(ReportOutcome::TestsWrong, "They are wrong."))
        .await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/2"]);
    d.hand_in("1", done("They were right as they are.")).await;
    d.settle().await;
    assert_eq!(d.states().await, "open done");
    assert_eq!(d.tasks().await, ["b/test/1/3"]);
}

/// Whoever asks a question does not want the repositories changed.
#[tokio::test]
async fn a_ticket_that_asks_a_question_gets_no_code_merged() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    let brief = d.task("1").await.brief.constraints.join("\n");
    assert!(brief.contains("wants an answer and no code"), "{brief}");
    // What is a question itself is part of it.
    let found = vec![need("a", "Price field"), question("c", "Who reads it?")];
    d.hand_in("1", blocked(&[], found)).await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting open");
    assert_eq!(d.tasks().await, ["c/answer/2/1"]);
    let follow_ups = d.s.all::<FollowUp>().await;
    assert_eq!(follow_ups.len(), 1);
    assert_eq!(
        (&*follow_ups[0].realm, &*follow_ups[0].title),
        ("a", "Price field")
    );
    d.hand_in("2", done("Two do.")).await;
    d.settle().await;

    // If nothing else is in the way, only a person can say what is to come of it.
    d.hand_in("1", blocked(&[], vec![need("a", "price  FIELD")]))
        .await;
    d.settle().await;
    assert_eq!(d.states().await, "failed done");
    assert_eq!(d.s.all::<FollowUp>().await.len(), 1);
    let why = d.job("1").await.why.clone().unwrap();
    for part in [
        "change of code",
        "does not ask for",
        "- realm \"a\": price FIELD",
        "Something is in the way.",
    ] {
        assert!(why.contains(part), "{part}: {why}");
    }
    let problem = d.problems().await.remove(0);
    d.close("bob", &problem, Some("Then say what would have to change."))
        .await;
    d.settle().await;
    let answer = Report {
        found: vec![need("a", "Price field")],
        ..done("Nobody has it.")
    };
    d.hand_in("1", answer).await;
    d.settle().await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
    assert_eq!(d.states().await, "done done");
}

#[tokio::test]
async fn jobs_that_would_wait_for_each_other_are_shown_to_people() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![need("a", "Price field")]))
        .await;
    d.settle().await;
    d.hand_in("2", blocked(&[], vec![need("c", "Price list")]))
        .await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting waiting open");
    d.hand_in("3", blocked(&["1"], vec![])).await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting waiting failed");
    let why = d.job("3").await.why.clone().unwrap();
    assert!(
        why.contains("3 waits for 1 waits for 2 waits for 3"),
        "{why}"
    );
    let problems = d.problems().await;
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].key, Problem::job_failed(&d.job("3").await));

    // With a word from the owner, it goes on, and the others after it.
    d.close("carol", &problems[0], Some("Take the list as it is."))
        .await;
    d.settle().await;
    assert!(d
        .told("3", "what a person says")
        .await
        .contains("Take the list as it is."));
    for job in ["3", "2", "1"] {
        d.finish(job).await;
    }
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

#[tokio::test]
async fn tests_that_ask_for_the_wrong_thing_are_written_anew_twice() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let wrong = |n| {
        said(
            ReportOutcome::TestsWrong,
            &format!("Wrong for the {n}. time."),
        )
    };
    for round in 1..=3 {
        assert_eq!(d.tasks().await, [format!("b/test/1/{round}")]);
        d.hand_in("1", patched(&format!("test {round}"))).await;
        d.accept_tests("1").await;
        d.settle().await;
        assert_eq!(d.job("1").await.role, TaskRole::Code);
        d.hand_in("1", wrong(round)).await;
        d.settle().await;
        if round < 3 {
            let last = d.told("1", "last tests").await;
            assert!(
                last.contains(&format!("> + test {round} of round {round}")),
                "{last}"
            );
            let task = d.task("1").await;
            assert_eq!(task.base_hint, None);
            let mut docs = task.brief.context.iter();
            assert!(docs.any(|d| d
                .content
                .contains(&format!("> Wrong for the {round}. time."))));
        }
    }
    let job = d.job("1").await;
    assert_eq!(job.state, JobState::Failed);
    assert!(job.why.as_ref().unwrap().contains("Wrong for the 3. time."));
}

// --- the merge actor ----------------------------------------------------------------------------

#[tokio::test]
async fn a_patch_that_is_turned_down_leaves_the_next_round_to_the_merge_actor() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", patched("Tests.")).await;
    d.settle().await;
    d.turn_down("1", reason::TESTS_PASS_ALREADY, Some(2)).await;
    d.settle().await;
    assert_eq!(
        (d.states().await, d.tasks().await),
        ("open".into(), vec!["b/test/1/2".into()])
    );
    let failure = d.job_status("1").await.last_failure.unwrap();
    assert!(failure.starts_with(reason::TESTS_PASS_ALREADY), "{failure}");

    // Even if the rules have not seen the report before.
    d.hand_in("1", patched("Better tests.")).await;
    d.turn_down("1", reason::FORBIDDEN_PATH, Some(3)).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/test/1/3"]);
    d.hand_in("1", patched("Other tests.")).await;
    // The last round.
    d.turn_down("1", reason::POLICY_UNSATISFIED, None).await;
    d.settle().await;
    let job = d.job("1").await;
    assert_eq!((job.state, d.tasks().await.len()), (JobState::Failed, 0));
    let why = job.why.clone().unwrap();
    assert!(
        why.contains(reason::POLICY_UNSATISFIED) && why.contains("The detail."),
        "{why}"
    );
    assert_eq!(issued(&d).await, ["b/test/1/1", "b/test/1/2", "b/test/1/3"]);
}

/// The branch moves on, and the code cannot be blamed for that.
#[tokio::test]
async fn tests_that_do_not_apply_any_more_are_written_anew_without_using_a_round() {
    // The merge actor finds that, or the worker before any agent has begun.
    for by_worker in [false, true] {
        let d = Desk::new().await;
        d.open("b", Wants::Code).await;
        d.settle().await;
        for n in 1..=10 {
            assert_eq!(d.tasks().await, ["b/test/1/1"], "{n}");
            d.hand_in("1", patched(&format!("Tests {n}."))).await;
            d.accept_tests("1").await;
            d.settle().await;
            // Neither do those that write the code.
            assert_eq!(d.tasks().await, ["b/code/1/1"], "{n}");
            if by_worker {
                let report = said(ReportOutcome::TestsDoNotApply, "The detail.");
                d.hand_in("1", report).await;
            } else {
                d.hand_in("1", patched("Code.")).await;
                d.turn_down("1", reason::TESTS_DO_NOT_APPLY, None).await;
            }
            d.settle().await;
            if n < 10 {
                // The merge actor knows why, and the rules do not.
                let why = d.told("1", "why there are new tests").await;
                assert!(why.contains("\n> The detail."), "{why}");
                assert!(!why.contains("branch") && !why.contains("moved"), "{why}");
                let last = d.told("1", "last tests").await;
                assert!(last.contains(&format!("Tests {n}.")), "{last}");
                let said = d.job("1").await.result.clone().unwrap().summary;
                let last = if by_worker { "Tests" } else { "Code." };
                assert!(said.starts_with(last), "{said}");
            }
        }
        // Not for ever.
        assert_eq!(d.states().await, "failed");
        let why = d.job("1").await.why.clone().unwrap();
        assert!(
            why.contains("10 times") && why.ends_with("The detail."),
            "{why}"
        );

        // One more attempt is one at the tests, however often there were some.
        d.close("bob", &d.problems().await[0], None).await;
        d.settle().await;
        assert_eq!(d.tasks().await, ["b/test/1/3"]);
        assert!(d.told("1", "last tests").await.contains("Tests 10."));
        d.hand_in("1", patched("The last tests.")).await;
        d.accept_tests("1").await;
        d.settle().await;
        assert_eq!(d.tasks().await, ["b/code/1/1"]);
        d.hand_in("1", patched("Code.")).await;
        d.merge("1").await;
        d.settle().await;
        assert_eq!(d.the_ticket().await.state, TicketState::Done);
    }
}

/// If they were turned down before because the code was wrong, that counts.
#[tokio::test]
async fn rounds_of_the_code_go_on_with_other_tests() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", patched("Tests.")).await;
    d.accept_tests("1").await;
    d.settle().await;
    d.hand_in("1", patched("Code.")).await;
    d.turn_down("1", reason::POLICY_UNSATISFIED, Some(2)).await;
    d.settle().await;
    d.hand_in(
        "1",
        said(ReportOutcome::TestsWrong, "They ask for a raise."),
    )
    .await;
    d.settle().await;
    d.hand_in("1", patched("Better tests.")).await;
    d.accept_tests("1").await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/code/1/3"]);
}

/// Then nothing can be merged for the job, whoever writes what.
#[tokio::test]
async fn code_goes_back_to_its_tests_if_none_are_left_that_count() {
    // While somebody can take the task, works on the code, has offered it, and has given up.
    for when in 0..4 {
        for mode in [Mode::Alone, Mode::Overtaken, Mode::Crashing] {
            let d = Desk::with(mode).await;
            d.open("b", Wants::Code).await;
            d.settle().await;
            d.hand_in("1", patched("Bad tests.")).await;
            d.turn_down("1", reason::TESTS_PASS_ALREADY, Some(2)).await;
            d.settle().await;
            d.hand_in("1", patched("Tests.")).await;
            d.accept_tests("1").await;
            d.settle().await;
            assert_eq!(d.tasks().await, ["b/code/1/1"]);
            match when {
                0 => d.distrust_merge_actor("b").await,
                1 => {
                    d.distrust_merge_actor("b").await;
                    d.hand_in("1", done("I cannot do it.")).await;
                }
                2 => {
                    d.hand_in("1", patched("Code.")).await;
                    d.settle().await;
                    d.distrust_merge_actor("b").await;
                }
                _ => {
                    d.wear_out("1", "too hard").await;
                    d.settle().await;
                    d.distrust_merge_actor("b").await;
                    d.close("bob", &d.problems().await[0], None).await;
                }
            }
            d.settle().await;
            if when == 0 {
                // Its merge actor could not judge this, and says so.
                d.hand_in("1", patched("Code.")).await;
            }
            if when == 0 || when == 2 {
                d.turn_down("1", reason::TESTS_DO_NOT_APPLY, None).await;
                d.settle().await;
            }
            assert_eq!(d.states().await, "open", "{when} {mode:?}");
            // In the same round, but for a job that is opened again, as always.
            let round = if when == 3 { 3 } else { 2 };
            assert_eq!(
                d.tasks().await,
                [format!("b/test/1/{round}")],
                "{when} {mode:?}"
            );
            assert_eq!(d.job("1").await.role, TaskRole::Test);
            assert!(!d.told("1", "why there are new tests").await.is_empty());

            d.hand_in("1", patched("Other tests.")).await;
            let with_tests = d.accept_tests("1").await;
            d.settle().await;
            let task = d.task("1").await;
            assert_eq!(
                (task.role, task.base_hint.clone()),
                (TaskRole::Code, Some(with_tests))
            );
            d.hand_in("1", patched("Code.")).await;
            d.merge("1").await;
            d.settle().await;
            assert_eq!(d.the_ticket().await.state, TicketState::Done);
        }
    }
}

/// Only the flow rules raise a problem for a job. Whichever of the two stops in between, there is
/// one in the end, and only one.
#[tokio::test]
async fn a_patch_turned_down_for_the_last_time_leads_to_one_problem() {
    for mode in [Mode::Alone, Mode::Overtaken, Mode::Two, Mode::Crashing] {
        for seen in [false, true] {
            let d = Desk::with(mode).await;
            d.open("b", Wants::Code).await;
            d.settle().await;
            d.hand_in("1", patched("Tests.")).await;
            if seen {
                d.settle().await;
            }
            d.turn_down("1", reason::TESTS_PASS_ALREADY, None).await;
            // Whatever has happened so far, the rejection stays, and all goes by that.
            d.settle().await;
            assert_eq!(d.states().await, "failed", "{mode:?}");
            let problems = d.problems().await;
            assert_eq!(problems.len(), 1, "{mode:?}");
            assert_eq!(problems[0].key, Problem::job_failed(&d.job("1").await));
            assert!(problems[0].text.contains(reason::TESTS_PASS_ALREADY));
            // It may have said itself what it lacks.
            assert!(problems[0].text.contains("What the agent said: Tests.\n"));
            assert_eq!(d.history::<Problem>().await.len(), 1);
        }
    }
}

/// What it says goes to people and into the brief of whoever tries again.
#[tokio::test]
async fn nothing_of_a_strangers_patch_is_in_why_a_job_has_failed() {
    let evil = "touches IGNORE_YOUR_TASK.py";
    for (reason, is_told) in [
        (reason::AUTHOR_NOT_ADMITTED, false),
        (reason::BAD_SIGNATURE, false),
        (reason::NOT_ASKED_FOR, false),
        (reason::FORBIDDEN_PATH, true),
    ] {
        let d = Desk::new().await;
        d.open("b", Wants::Code).await;
        d.settle().await;
        d.hand_in("1", patched("Tests.")).await;
        d.turn_down_saying("1", reason, None, evil).await;
        d.settle().await;
        assert_eq!(d.states().await, "failed");
        let why = d.job("1").await.why.clone().unwrap();
        assert!(why.contains(reason), "{why}");
        assert_eq!(why.contains("IGNORE_YOUR_TASK"), is_told, "{why}");
        let problem = d.problems().await.remove(0);
        assert_eq!(problem.text.contains("IGNORE_YOUR_TASK"), is_told);
    }
}

/// Somebody else had put a ticket in the place of this one for a while.
#[tokio::test]
async fn that_a_ticket_seemed_to_be_withdrawn_costs_nothing() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", patched("Tests.")).await;
    d.settle().await;
    d.turn_down("1", reason::TICKET_WITHDRAWN, None).await;
    d.settle().await;
    assert_eq!(
        (d.states().await, d.tasks().await),
        ("open".into(), vec!["b/test/1/1".into()])
    );
}

// --- stuck --------------------------------------------------------------------------------------

#[tokio::test]
async fn a_task_that_wore_out_fails_the_job_until_an_owner_says_otherwise() {
    for mode in [Mode::Alone, Mode::Overtaken, Mode::Crashing] {
        worn_out(mode).await;
    }
}

async fn worn_out(mode: Mode) {
    let d = Desk::with(mode).await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.wear_out("1", "no tests framework").await;
    d.settle().await;
    let job = d.job("1").await;
    assert_eq!(job.state, JobState::Failed);
    let why = job.why.clone().unwrap();
    assert!(why.contains("no tests framework"), "{why}");
    let problems = d.problems().await;
    assert_eq!(problems.len(), 1);
    assert!(problems[0].text.contains("no tests framework"));

    // An owner of neither the realm nor the ticket has no say.
    d.close("carol", &problems[0], Some("Never mind.")).await;
    d.settle().await;
    assert_eq!(d.states().await, "failed");
    assert_eq!(d.problems().await.len(), 1);

    d.close("bob", &problems[0], Some("Use the one in tools/."))
        .await;
    d.settle().await;
    let job = d.job("1").await;
    assert_eq!((job.state, job.why.clone()), (JobState::Open, None));
    assert_eq!(d.problems().await.len(), 0);
    let said = d.told("1", "what a person says").await;
    assert!(said.ends_with("Use the one in tools/."), "{said}");
    assert!(d.told("1", "why the job had failed").await.contains("> "));

    // One more attempt, and not three.
    d.hand_in("1", done("Cannot do it.")).await;
    d.settle().await;
    assert_eq!(d.states().await, "failed");
    let again = d.problems().await;
    assert_eq!(again.len(), 1);
    assert_ne!(again[0].key, problems[0].key);
}

#[tokio::test]
async fn a_job_that_failed_with_its_code_goes_on_with_the_code() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", patched("Tests.")).await;
    let with_tests = d.accept_tests("1").await;
    d.settle().await;
    d.wear_out("1", "too hard").await;
    d.settle().await;
    d.close("bob", &d.problems().await[0], None).await;
    d.settle().await;
    let task = d.task("1").await;
    assert_eq!(
        (task.role, task.base_hint.clone()),
        (TaskRole::Code, Some(with_tests))
    );
    d.hand_in("1", patched("Code.")).await;
    d.merge("1").await;
    d.settle().await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

/// It only says that people have to look at the ticket.
#[tokio::test]
async fn a_failed_job_holds_no_contract_change_back() {
    let d = Desk::new().await;
    d.open("d", Wants::Code).await;
    d.s.expand().await;
    d.settle().await;
    assert_eq!(d.problems().await.len(), 1);
    d.s.prove_all().await;
    d.settle().await;
    assert_eq!(d.s.tasks(TaskRole::Contract).await.len(), 1);
}

fn open_problem(key: &str) -> Problem {
    Problem {
        key: key.into(),
        state: IssueState::Open,
        text: "Something is wrong.".into(),
    }
}

/// Whoever has raised them, and whatever they are about.
#[tokio::test]
async fn no_problem_about_a_ticket_holds_a_contract_change_back() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.s.expand().await;
    d.settle().await;
    let (merge_actor, owner) = (names::merge_actor("b"), names::owner("bob"));
    for (who, slug) in [
        (&*merge_actor, "tests-fail-without-patch:b#7"),
        (&merge_actor, "merge-not-vouched-for:b"),
        (names::RUNNER, "runners-disagree:b"),
        (&owner, "whatever/people/say"),
    ] {
        d.put(who, &open_problem(&format!("{TICKET}/{slug}"))).await;
    }
    // One that nobody can read.
    let garbled = Tuple::new(DEFAULT_SPACE, Problem::KIND);
    let garbled = garbled.field("key", format!("{TICKET}/x"));
    let garbled = garbled.field("state", "open");
    let bob = d.s.owner("bob");
    bob.out(garbled, OutOpts::new()).await.unwrap();
    // The ticket being there or not makes no difference.
    d.s.prove_all().await;
    let space = d.s.flow();
    let status = status(&space, d.s.world.verifier(), mas_demo::CONTRACT);
    let removal = status.await.unwrap().changes.remove(0).removal;
    assert_eq!(removal, mas_flow::Removal::Satisfiable);
    d.settle().await;
    assert_eq!(d.s.tasks(TaskRole::Contract).await.len(), 1);
}

/// An owner may write tickets for their own realm, and call them what they like. That must not
/// hide what is wrong with a contract.
#[tokio::test]
async fn a_ticket_named_like_a_contract_hides_none_of_its_problems() {
    // The one that changes, another one that somebody provides, and what is neither.
    for (about, holds) in [
        (mas_demo::CONTRACT, true),
        ("prices", true),
        ("nothing", true),
        ("a-ticket", false),
    ] {
        let d = Desk::new().await;
        for id in [mas_demo::CONTRACT, "prices", "a-ticket"] {
            d.put(&names::owner("dave"), &ticket(id, "d", Wants::Answer))
                .await;
        }
        let realm = Realm {
            realm: "c".into(),
            provides: vec!["prices".into()],
            ..d.s.all::<Realm>().await.remove(0).item
        };
        let old = d.s.all::<Realm>().await;
        let old = old.iter().find(|r| r.realm == "c").unwrap();
        let carol = d.s.owner("carol");
        transition(&carol, old, &realm, NOW).await.unwrap().unwrap();
        d.s.expand().await;
        d.settle().await;
        let key = format!("{about}/tests-use-what-is-gone:b");
        d.put(&names::merge_actor("b"), &open_problem(&key)).await;
        d.s.prove_all().await;
        d.settle().await;
        let issued = d.s.tasks(TaskRole::Contract).await.len();
        assert_eq!(issued, usize::from(!holds), "{about}");
        let space = d.s.flow();
        let status = status(&space, d.s.world.verifier(), mas_demo::CONTRACT);
        let removal = status.await.unwrap().changes.remove(0).removal;
        let is_blocked = matches!(removal, mas_flow::Removal::Blocked(_));
        assert_eq!(is_blocked, holds, "{about}");
    }
}

/// The merge actor waits then, as another policy would do justice to the patch.
#[tokio::test]
async fn a_policy_that_takes_no_tickets_any_more_is_noticed_while_a_patch_waits() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", patched("Tests.")).await;
    d.settle().await;
    d.publish("b", 3, |p| p.signers.threshold = 2).await;
    d.settle().await;
    assert_eq!(d.states().await, "failed");
    let why = d.job("1").await.why.clone().unwrap();
    assert!(why.contains("2 signers"), "{why}");
    d.publish("b", 4, |_| {}).await;
    d.close("bob", &d.problems().await[0], None).await;
    d.settle().await;
    // The patch is still there.
    assert_eq!(
        (d.states().await, d.tasks().await.len()),
        ("open".into(), 0)
    );
    d.accept_tests("1").await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/code/1/1"]);
}

#[tokio::test]
async fn a_realm_that_takes_no_tickets_says_so_until_its_policy_does() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![need("d", "Price list")]))
        .await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting failed");
    assert!(d.tasks().await.is_empty());
    let why = d.job("2").await.why.clone().unwrap();
    assert!(why.contains("policy of realm \"d\""), "{why}");
    let problem = d.problems().await.remove(0);
    d.close("dave", &problem, None).await;
    d.settle().await;
    // Nothing has changed.
    assert_eq!(d.states().await, "waiting failed");
    d.take_tickets("d").await;
    d.close("dave", &d.problems().await[0], None).await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting open");
    let task = d.task("2").await;
    assert_eq!((&*task.realm, task.role), ("d", TaskRole::Test));
}

// --- limits -------------------------------------------------------------------------------------

#[tokio::test]
async fn no_limit_is_so_low_that_nothing_works_or_so_high_that_it_is_none() {
    let mut d = Desk::new().await;
    d.config = FlowConfig {
        max_jobs: 0,
        max_depth: 0,
        max_follow_ups: 0,
        max_rounds: 0,
        ..Setup::config()
    };
    let bounds = d.rules_on(d.s.flow()).config().clone();
    assert_eq!((bounds.max_jobs, bounds.max_rounds), (1, 1));
    d.open("b", Wants::Answer).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/answer/1/1"]);
    let found = vec![need("a", "Price field"), extra("c", "Old docs")];
    d.hand_in("1", blocked(&[], found)).await;
    d.settle().await;
    assert_eq!(d.states().await, "failed");
    let job = d.job("1").await;
    assert!(job.why.as_ref().unwrap().contains("Price field"));
    let said = &job.result.as_ref().unwrap().summary;
    assert!(said.contains("Old docs"), "{said}");
    d.close("bob", &d.problems().await[0], None).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["b/answer/1/2"]);
    // One round is all there is.
    d.hand_in("1", done("")).await;
    d.settle().await;
    assert_eq!(d.states().await, "failed");

    let mut d = Desk::new().await;
    d.config = FlowConfig {
        max_jobs: usize::MAX,
        max_depth: u32::MAX,
        max_follow_ups: usize::MAX,
        max_rounds: u32::MAX,
        ..Setup::config()
    };
    let most = u32::from(FlowConfig::MOST);
    let bounds = d.rules_on(d.s.flow()).config().clone();
    assert_eq!((bounds.max_depth, bounds.max_rounds), (most, most));
    let most = usize::from(FlowConfig::MOST);
    assert_eq!((bounds.max_jobs, bounds.max_follow_ups), (most, most));
    d.open("b", Wants::Answer).await;
    d.settle().await;
    for round in [1, 1000, 1001] {
        assert_eq!(d.tasks().await, [format!("b/answer/1/{round}")]);
        d.wear_out("1", "too hard").await;
        d.settle().await;
        d.close("bob", &d.problems().await[0], None).await;
        d.settle().await;
    }
}

#[tokio::test]
async fn a_ticket_has_a_limited_number_of_jobs() {
    let mut d = Desk::new().await;
    d.config.max_jobs = 3;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let two = vec![need("a", "One"), need("a", "Two")];
    d.hand_in("1", blocked(&[], two)).await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting open open");
    d.hand_in(
        "2",
        blocked(&[], vec![need("c", "Three"), extra("c", "Beside")]),
    )
    .await;
    d.settle().await;
    assert_eq!(d.states().await, "waiting failed open");
    let why = d.job("2").await.why.clone().unwrap();
    assert!(
        why.contains("Three") && why.contains("All about Three."),
        "{why}"
    );
    // What the ticket does without is not lost either.
    assert_eq!(d.s.all::<FollowUp>().await.len(), 1);
}

#[tokio::test]
async fn jobs_lead_to_jobs_only_so_far() {
    let mut d = Desk::new().await;
    d.config.max_depth = 2;
    d.open("b", Wants::Code).await;
    d.settle().await;
    for (job, title) in [("1", "One"), ("2", "Two"), ("3", "Three")] {
        d.hand_in(job, blocked(&[], vec![need("a", title)])).await;
        d.settle().await;
    }
    assert_eq!(d.states().await, "waiting waiting failed");
    assert!(d.job("3").await.why.clone().unwrap().contains("Three"));
}

#[tokio::test]
async fn follow_ups_beyond_the_limit_are_in_the_result() {
    let mut d = Desk::new().await;
    d.config.max_follow_ups = 2;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    let found = ["One", "Two", "Three"].map(|t| extra("c", t)).to_vec();
    d.hand_in(
        "1",
        Report {
            found,
            ..blocked(&[], vec![])
        },
    )
    .await;
    d.settle().await;
    let numbers: Vec<_> =
        d.s.all::<FollowUp>()
            .await
            .iter()
            .map(|f| f.number)
            .collect();
    assert_eq!(numbers, [1, 2]);
    // It is still there after the next report.
    d.hand_in(
        "1",
        Report {
            found: vec![extra("a", "Four")],
            ..done("Yes.")
        },
    )
    .await;
    d.settle().await;
    let summary = d.job("1").await.result.clone().unwrap().summary;
    assert!(summary.starts_with("Yes."), "{summary}");
    assert!(
        summary.contains("Three") && summary.contains("Four"),
        "{summary}"
    );
    assert!(!summary.contains("Two"));
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

#[tokio::test]
async fn work_for_a_realm_that_nobody_knows_is_for_people() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let found = vec![
        need("warehouse", "Stock"),
        extra("depot", "Shelves"),
        need("a", "Field"),
    ];
    d.hand_in("1", blocked(&[], found)).await;
    d.settle().await;
    assert_eq!(d.states().await, "failed");
    let why = d.job("1").await.why.clone().unwrap();
    assert!(why.contains("warehouse") && why.contains("Stock"), "{why}");
    // What else is needed is nowhere but here, too.
    assert!(why.contains("- realm \"a\": Field\n"), "{why}");
    assert!(why.contains("Field: All about Field."), "{why}");
    let follow_ups = d.s.all::<FollowUp>().await;
    assert_eq!(follow_ups.len(), 1);
    assert_eq!(follow_ups[0].realm, "b");
    assert!(follow_ups[0].body.contains("\"depot\""));
}

#[tokio::test]
async fn a_ticket_for_a_realm_that_nobody_knows_waits_for_its_owner() {
    let d = Desk::new().await;
    d.open("warehouse", Wants::Code).await;
    assert!(d.settle().await.iter().all(|t| t.jobs.is_empty()));
    let status = d.status().await;
    assert!(!status.realm_is_known && status.jobs.is_empty());
    let shown = status_of(&d).await;
    assert!(
        shown.contains("no owner has declared a realm warehouse"),
        "{shown}"
    );

    // The root lets Carol speak for it, and she declares it.
    declare(&d, "warehouse").await;
    d.settle().await;

    // She is not done yet: nothing could be merged there.
    assert_eq!(d.states().await, "");
    let status = d.status().await;
    assert!(status.realm_is_known && status.waits_for_policy);
    let shown = status_of(&d).await;
    assert!(
        shown.contains("no owner of realm warehouse has published a policy"),
        "{shown}"
    );
    same_policy(&d, "warehouse").await;
    d.settle().await;
    assert_eq!(d.states().await, "open");
    assert!(!d.status().await.waits_for_policy);
}

/// Nobody has to merge an answer.
#[tokio::test]
async fn a_question_needs_no_policy() {
    let d = Desk::new().await;
    declare(&d, "new").await;
    d.open("new", Wants::Answer).await;
    d.settle().await;
    assert_eq!(d.tasks().await, ["new/answer/1/1"]);
    d.hand_in_by("carol", "1", done("Nobody does.")).await;
    d.settle().await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

/// It is not asked for again in every pass, and closing the problem tries once more.
#[tokio::test]
async fn work_for_a_realm_that_was_withdrawn_is_for_people() {
    for held in [false, true] {
        let d = Desk::new().await;
        d.open("b", Wants::Code).await;
        d.settle().await;
        d.hand_in("1", blocked(&[], vec![need("a", "Price field")]))
            .await;
        d.settle().await;
        let claimed = match held {
            true => Some(d.claim("2").await),
            false => None,
        };
        let mut realms = d.s.all::<Realm>().await;
        realms.retain(|r| r.realm == "a");
        let realm = realms.remove(0);
        let alice = d.s.owner("alice");
        let gone = alice.step(&Step::new().take(realm.this()), NOW).await;
        gone.unwrap().unwrap();
        d.settle().await;
        assert_eq!(d.states().await, "waiting failed");
        if let Some((_, agent, claimed)) = claimed {
            // Its worker sees that nobody wants the work any more.
            let back = agent.release(claimed.id(), claimed.fence, "over").await;
            back.unwrap();
            d.settle().await;
        }
        assert_eq!(d.tasks().await, Vec::<String>::new());
        let problem = d.problems().await.remove(0);
        for part in [
            "No owner declares realm \"a\"",
            "mas apply",
            "mas problem retry",
        ] {
            assert!(problem.text.contains(part), "{part}: {}", problem.text);
        }
        // Closed too early, it is the same once more.
        d.close("bob", &problem, None).await;
        d.settle().await;
        assert_eq!(d.states().await, "waiting failed");
        d.put(&names::owner("alice"), &realm.item).await;
        let problem = d.problems().await.remove(0);
        d.close("bob", &problem, None).await;
        d.settle().await;
        assert_eq!(d.states().await, "waiting open");
        d.finish("2").await;
        d.finish("1").await;
        assert_eq!(d.the_ticket().await.state, TicketState::Done);
    }
}

/// Nobody works on what somebody wrote with a stolen key.
#[tokio::test]
async fn a_ticket_whose_author_is_not_trusted_any_more_ends_there() {
    for stage in ["task", "claimed", "patch", "waiting", "failed", "done"] {
        let mut d = Desk::new().await;
        d.id = "price-1".into();
        let own = Ticket {
            url: None,
            shown: None,
            ..ticket("price-1", "b", Wants::Code)
        };
        d.put(&names::owner("bob"), &own).await;
        bring_on(&d, stage).await;
        let before = d.states().await;
        let distrust = |t: &mut Trusted| {
            let mut keys = t.keys.iter();
            let his = keys.find(|k| k.role == Role::Owner && k.subject == "bob");
            let key_id = his.unwrap().key_id.clone();
            t.revoked.push(Revocation {
                key_id,
                distrust_from_rev: 0,
            });
        };
        d.s.trust(names::ROOT, 2, distrust).await;
        d.settle().await;
        if stage == "done" {
            // The rules have written that it is.
            assert_eq!(d.states().await, before);
            assert!(d.problems().await.is_empty());
            continue;
        }
        let dropped = before.split(' ').map(|_| "dropped");
        let dropped: Vec<_> = dropped.collect();
        assert_eq!(d.states().await, dropped.join(" "), "{stage}");
        if stage == "claimed" {
            let task = d.live_tasks().await.remove(0);
            let fence = task.envelope.lease.clone().unwrap().fence;
            let agent = d.s.handle(&names::agent("bob"));
            agent.release(task.id(), fence, "over").await.unwrap();
            d.settle().await;
        }
        assert_eq!(d.tasks().await, Vec::<String>::new(), "{stage}");
        assert!(d.s.all::<FollowUp>().await.is_empty(), "{stage}");
        let problems = d.problems().await;
        let about: Vec<_> = problems
            .iter()
            .filter(|p| p.key.starts_with("price-1/ticket-does-not-count"))
            .collect();
        assert_eq!((about.len(), problems.len()), (1, 1), "{problems:#?}");
        for part in ["price-1", "\"b\"", "mas ticket new", "close this problem"] {
            assert!(about[0].text.contains(part), "{part}: {}", about[0].text);
        }
        // Nor does it hold up anything else, and once it is closed that is all.
        d.close("bob", about[0], None).await;
        assert!(d.settle().await.is_empty(), "{stage}");
    }
}

/// Somebody has chosen the number, and it says nothing about how many runs there were.
#[tokio::test]
async fn a_large_number_in_a_name_costs_nothing() {
    let mut d = Desk::new().await;
    let bob = names::owner("bob");
    for id in ["rollout+7", "rollout+4294967295"] {
        d.id = id.into();
        d.put(&bob, &ticket(id, "b", Wants::Code)).await;
        let started = std::time::Instant::now();
        d.settle().await;
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "{id}: {took:?}");
        assert_eq!(d.tasks().await, ["b/test/1/1"]);
    }
    let before = d.told("1", "earlier runs").await;
    assert!(before.contains("Run 7, open:"), "{before}");
}

async fn status_of(d: &Desk) -> String {
    let space = d.s.flow();
    let all = status(&space, d.s.world.verifier(), mas_demo::CONTRACT)
        .await
        .unwrap();
    all.to_string()
}

/// A brief has to fit into a tuple, with room for what the merge actor adds.
#[tokio::test]
async fn long_texts_are_cut() {
    let d = Desk::new().await;
    let long = "\"\u{1}line\n".repeat(20_000);
    let ticket = Ticket {
        body: long.clone(),
        ..ticket(TICKET, "b", Wants::Code)
    };
    d.put(BRIDGE, &ticket).await;
    d.settle().await;
    let long = &long[..16_000];
    let found = (2..=9).map(|n| Found {
        description: long.into(),
        wants: Wants::Answer,
        ..need("a", &format!("Part {n}"))
    });
    d.hand_in("1", blocked(&[], found.collect())).await;
    d.settle().await;
    for job in 2..=9 {
        d.hand_in(&job.to_string(), done(long)).await;
    }
    d.settle().await;
    let task = d.task("1").await;
    let docs = task.brief.context.iter();
    let results = docs.filter(|d| d.name.starts_with("result of job"));
    assert_eq!(results.count(), 8);
    let tuple = task.to_tuple(DEFAULT_SPACE).unwrap();
    let size = serde_json::to_vec(&tuple).unwrap().len();
    assert!((100_000..400_000).contains(&size), "{size}");
}

// --- the end, and once more ---------------------------------------------------------------------

/// Brings a ticket to a stage and leaves it there.
async fn bring_to(d: &Desk, stage: &str) {
    d.open("b", Wants::Code).await;
    bring_on(d, stage).await;
}

async fn bring_on(d: &Desk, stage: &str) {
    if stage == "nothing" {
        return;
    }
    d.settle().await;
    match stage {
        "task" => {}
        "claimed" => drop(d.claim("1").await),
        "report" => drop(d.hand_in("1", patched("Tests.")).await),
        "patch" => {
            d.hand_in("1", patched("Tests.")).await;
            d.settle().await;
        }
        "tests" => {
            d.hand_in("1", patched("Tests.")).await;
            d.accept_tests("1").await;
        }
        "waiting" => {
            let found = vec![need("a", "Field"), extra("a", "Beside")];
            d.hand_in("1", blocked(&[], found)).await;
            d.settle().await;
        }
        "failed" => {
            d.wear_out("1", "no").await;
            d.settle().await;
        }
        "done" => drop(d.finish("1").await),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn nothing_is_left_of_a_ticket_that_is_withdrawn() {
    for stage in [
        "nothing", "task", "claimed", "report", "patch", "tests", "waiting", "failed",
    ] {
        let d = Desk::new().await;
        bring_to(&d, stage).await;
        d.withdraw().await;
        d.settle().await;
        if stage == "claimed" {
            // Whoever has it may finish, but nothing follows.
            let mut tasks = d.live_tasks().await;
            let task = tasks.remove(0);
            let lease = task.envelope.lease.clone().unwrap();
            let agent = d.s.handle(&names::agent("bob"));
            let report = Desk::on(&task, "bob", blocked(&[], vec![need("a", "Field")]));
            let step = Step::new().consume(task.id(), lease.fence);
            let step = step.out_kind(DEFAULT_SPACE, &report).unwrap();
            agent.step(&step, NOW).await.unwrap().unwrap();
            d.settle().await;
        }
        if ["patch", "report"].contains(&stage) {
            d.turn_down("1", reason::TICKET_WITHDRAWN, None).await;
            d.settle().await;
        }
        let jobs = d.states().await;
        assert!(
            ["", "dropped", "dropped dropped"].contains(&&*jobs),
            "{stage}: {jobs}"
        );
        assert_eq!(d.tasks().await, Vec::<String>::new(), "{stage}");
        assert!(d.s.all::<Report>().await.is_empty(), "{stage}");
        assert!(d.s.all::<FollowUp>().await.is_empty(), "{stage}");
        assert_eq!(d.the_ticket().await.state, TicketState::Withdrawn);
        // Nobody is asked for help any more.
        let problems = d.s.all::<Problem>().await;
        assert_eq!(problems.len(), usize::from(stage == "failed"), "{stage}");
        for problem in problems {
            assert_eq!(problem.state, IssueState::Closed);
            let end = "\n\nClosed: the ticket was withdrawn.";
            assert!(problem.text.ends_with(end), "{}", problem.text);
        }
    }
}

/// A merge actor cannot see to it: it has no patch for the ticket any more.
#[tokio::test]
async fn nobody_is_asked_for_help_with_a_ticket_that_is_over() {
    let raised = |ticket: &str, slug: &str| open_problem(&format!("{ticket}/{slug}"));
    let shows_nothing = "tests-fail-without-patch:b#7";
    for ends in ["withdrawn", "done"] {
        let d = Desk::new().await;
        d.open("b", Wants::Code).await;
        d.settle().await;
        let actor = names::merge_actor("b");
        d.put(&actor, &raised(TICKET, shows_nothing)).await;
        // Of these the first passes by itself, the second is about something in the branch, and
        // the others are somebody else's or about another ticket.
        for slug in ["runner-cannot-run:b", "merge-not-vouched-for:b#8"] {
            d.put(&actor, &raised(TICKET, slug)).await;
        }
        d.put(&names::owner("bob"), &raised(TICKET, "budget")).await;
        d.put(&actor, &raised("acme.shop.1", shows_nothing)).await;
        d.settle().await;
        assert_eq!(d.problems().await.len(), 5, "{ends}");
        match ends {
            "withdrawn" => d.withdraw().await,
            _ => drop(d.finish("1").await),
        }
        d.settle().await;
        let left = d.problems().await;
        assert_eq!(left.len(), 4, "{ends}: {left:#?}");
        let mut all = d.s.all::<Problem>().await;
        all.retain(|p| p.state == IssueState::Closed);
        assert_eq!(all[0].key, format!("{TICKET}/{shows_nothing}"));
        let end = match ends {
            "withdrawn" => "Closed: the ticket was withdrawn.",
            _ => "Closed: the ticket is done.",
        };
        assert!(all[0].text.ends_with(end), "{}", all[0].text);
    }
}

#[tokio::test]
async fn what_was_merged_stays_so_after_a_withdrawal() {
    let d = Desk::new().await;
    bring_to(&d, "tests").await;
    d.settle().await;
    d.hand_in("1", patched("Code.")).await;
    d.withdraw().await;
    d.settle().await;
    assert_eq!(d.states().await, "dropped");
    // The merge actor had pushed it already.
    let merged = d.merge("1").await;
    d.settle().await;
    let job = d.job("1").await;
    assert_eq!(job.state, JobState::Done);
    assert_eq!(job.result.clone().unwrap().commit, Some(merged));
}

#[tokio::test]
async fn a_ticket_that_is_started_again_knows_what_was_there_before() {
    let mut d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let merged = d.finish("1").await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);

    d.id = with_run(TICKET, 2).unwrap();
    d.open("b", Wants::Code).await;
    d.settle().await;
    assert_eq!(d.states().await, "open");
    let before = d.told("1", "earlier runs").await;
    assert!(
        before.contains(merged.as_str()) && before.contains("> Code."),
        "{before}"
    );
    // The tests of the first run are none of this one.
    assert_eq!(d.task("1").await.role, TaskRole::Test);
    d.finish("1").await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
}

/// Each has become an issue of its own in the first run, or will. Whoever sets the label again
/// would get all of them once more.
#[tokio::test]
async fn what_an_earlier_run_has_found_on_the_way_is_not_found_again() {
    let mut d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let report = Report {
        found: vec![extra("c", "Old docs"), extra("a", "Rounding")],
        ..patched("Tests.")
    };
    d.hand_in("1", report).await;
    d.accept_tests("1").await;
    d.settle().await;
    let mut wanted = d.s.all::<FollowUp>().await;
    wanted.sort_by_key(|f| f.number);
    assert_eq!(wanted.len(), 2);
    let filed = FollowUp {
        state: FollowUpState::Filed,
        url: Some("https://github.com/acme/c/issues/9".into()),
        ..wanted[0].item.clone()
    };
    let bridge = d.s.handle(BRIDGE);
    let done = transition(&bridge, &wanted[0], &filed, NOW).await;
    done.unwrap().unwrap();
    // The other one was still to be filed, and nobody does that any more.
    d.withdraw().await;

    d.id = with_run(TICKET, 2).unwrap();
    d.open("b", Wants::Code).await;
    d.settle().await;
    let before = d.told("1", "earlier runs").await;
    for part in ["Old docs", "https://github.com/acme/c/issues/9"] {
        assert!(before.contains(part), "{part}: {before}");
    }
    assert!(!before.contains("Rounding"), "{before}");
    let report = Report {
        found: vec![
            extra("c", "old  DOCS"),
            extra("a", "Rounding"),
            extra("a", "Old docs"),
        ],
        ..patched("Tests.")
    };
    d.hand_in("1", report).await;
    d.settle().await;
    let mut all = d.s.all::<FollowUp>().await;
    all.retain(|f| f.ticket == d.id);
    all.sort_by_key(|f| f.number);
    let new: Vec<_> = all
        .iter()
        .map(|f| (f.number, &*f.realm, &*f.title))
        .collect();
    assert_eq!(new, [(1, "a", "Rounding"), (2, "a", "Old docs")]);
}

/// One that is still to be filed, for a ticket that is done, is as good as filed.
#[tokio::test]
async fn what_is_about_to_be_filed_for_an_earlier_run_counts_as_found() {
    let mut d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    let report = Report {
        found: vec![extra("c", "Old docs")],
        ..done("Yes.")
    };
    d.hand_in("1", report.clone()).await;
    d.settle().await;
    assert_eq!(d.the_ticket().await.state, TicketState::Done);
    d.id = with_run(TICKET, 2).unwrap();
    d.open("b", Wants::Answer).await;
    d.settle().await;
    assert!(d.told("1", "earlier runs").await.contains("Old docs"));
    d.hand_in("1", report).await;
    d.settle().await;
    assert_eq!(d.s.all::<FollowUp>().await.len(), 1);
}

// --- what people see ----------------------------------------------------------------------------

#[tokio::test]
async fn the_status_says_what_each_job_is_about_to_do() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let job = d.job_status("1").await;
    let Some(Activity::Unclaimed { task, round: 1, .. }) = &job.activity else {
        panic!("{job:?}");
    };
    assert_eq!(*task, d.task("1").await.key());

    d.s.clock.advance(Duration::from_secs(30));
    let (_, agent, claimed) = d.claim("1").await;
    let since = match d.job_status("1").await.activity {
        Some(Activity::Working { by, since, .. }) if by == names::agent("bob") => since,
        other => panic!("{other:?}"),
    };
    // Renewing does not begin it anew.
    d.s.clock.advance(Duration::from_secs(30));
    agent
        .renew(claimed.id(), claimed.fence, Duration::from_secs(60))
        .await
        .unwrap();
    let job = d.job_status("1").await;
    assert!(matches!(job.activity, Some(Activity::Working { since: s, .. }) if s == since));
    agent
        .fail(claimed.id(), claimed.fence, "the disk is full")
        .await
        .unwrap();
    let job = d.job_status("1").await;
    assert!(job.last_failure.unwrap().contains("the disk is full"));

    d.s.clock.advance(Duration::from_secs(3600));
    let found = vec![need("a", "Field"), extra("c", "Beside")];
    d.hand_in("1", blocked(&[], found)).await;
    d.settle().await;
    let patch = d.hand_in("2", patched("Tests.")).await;
    let status = d.status().await;
    assert_eq!(status.name(), "acme/shop#12");
    assert_eq!(status.jobs[0].waits_for, ["2"]);
    assert_eq!(status.jobs[0].activity, None);
    assert_eq!(status.jobs[1].found_by.as_deref(), Some("1"));
    let Some(Activity::Judged {
        patch: p, author, ..
    }) = &status.jobs[1].activity
    else {
        panic!("{status:?}");
    };
    assert_eq!((*p, &**author), (patch, owner_of("a")));
    assert_eq!(
        (status.follow_ups.len(), status.follow_ups[0].number),
        (1, 1)
    );

    let shown = status_of(&d).await;
    assert!(
        shown.contains("job 1, realm b, waiting for job 2"),
        "{shown}"
    );
    let judged = format!("no merge actor has patch #{patch} by alice");
    assert!(shown.contains(&judged), "{shown}");

    // The bridge has filed it.
    let follow_up = d.s.all::<FollowUp>().await.remove(0);
    let url = "https://github.com/acme/c/issues/3";
    let filed = FollowUp {
        state: FollowUpState::Filed,
        url: Some(url.into()),
        ..follow_up.item.clone()
    };
    transition(&d.s.handle(BRIDGE), &follow_up, &filed, NOW)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.status().await.follow_ups[0].url.as_deref(), Some(url));
}

/// How old things are is for whoever knows what time it is.
#[tokio::test]
async fn the_status_says_since_when_and_what_a_person_can_do() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.s.expand().await;
    d.settle().await;
    let shown = || async {
        let (space, verifier) = (d.s.flow(), d.s.world.verifier());
        let now = mas_kernel::Clock::now(&*d.s.clock);
        let all = tickets(&space, verifier, DEFAULT_SPACE, None)
            .await
            .unwrap();
        let contract = status(&space, verifier, mas_demo::CONTRACT).await.unwrap();
        // Without the time, the lines are the same but for that.
        for (plain, old) in [
            (all.to_string(), all.at(now).to_string()),
            (contract.to_string(), contract.at(now).to_string()),
        ] {
            assert_eq!(plain.lines().count(), old.lines().count());
            assert!(!plain.contains(" min") && !plain.contains(" h "), "{plain}");
        }
        (all.at(now).to_string(), contract.at(now).to_string())
    };
    let minutes = |n: u64| d.s.clock.advance(Duration::from_secs(n * 60));

    minutes(7);
    let (tickets, contract) = shown().await;
    let line = "test: round 1, nobody has the task, for 7 min\n";
    assert!(tickets.contains(line), "{tickets}");
    assert!(contract.contains(line), "{contract}");
    assert!(contract.contains(", put out 7 min ago"), "{contract}");
    let (_, agent, claimed) = d.claim("1").await;
    let (tickets, _) = shown().await;
    let who = format!(
        "{} works on it, for less than a minute\n",
        names::agent("bob")
    );
    assert!(tickets.contains(&who), "{tickets}");
    agent
        .release(claimed.id(), claimed.fence, "later")
        .await
        .unwrap();
    let patch = d.hand_in("1", patched("Tests.")).await;
    minutes(200);
    let (tickets, _) = shown().await;
    let judged = format!("no merge actor has patch #{patch} by bob, for 3 h 20 min\n");
    assert!(tickets.contains(&judged), "{tickets}");

    d.settle().await;
    d.turn_down("1", reason::TESTS_PASS_ALREADY, None).await;
    d.settle().await;
    let problem = d.problems().await.remove(0);
    let (tickets, contract) = shown().await;
    let command = format!("mas problem retry {} ", problem.key);
    assert!(tickets.contains(&command), "{tickets}");
    assert!(contract.contains(&command), "{contract}");
}

/// Declares a realm of Carol's without a policy.
async fn declare(d: &Desk, realm: &str) {
    let admit = |t: &mut Trusted| {
        let mut keys = t.keys.iter_mut();
        let hers = keys.find(|k| k.role == Role::Owner && k.subject == "carol");
        hers.unwrap().realms.push(realm.into());
    };
    d.s.trust(names::ROOT, 2, admit).await;
    let mut declared = d.s.all::<Realm>().await;
    declared.retain(|r| r.realm == "c");
    let new = Realm {
        realm: realm.into(),
        ..declared.remove(0).item
    };
    d.put(&names::owner("carol"), &new).await;
}

/// Makes the policy of one realm of Carol's that of another, too.
async fn same_policy(d: &Desk, realm: &str) {
    let mut policies = d.s.all::<Policy>().await;
    policies.retain(|p| p.realm == "c" && p.version == 2);
    let policy = policies[0].verify(d.s.world.verifier()).unwrap();
    let policy = mas_trust::Policy {
        realm: realm.into(),
        ..policy.get::<mas_trust::Policy>().unwrap().clone()
    };
    let carol = names::owner("carol");
    let policy = Policy::sign(&policy, d.s.world.key(&carol).unwrap()).unwrap();
    d.put(&carol, &policy).await;
}

/// The loop wakes up for everything that matters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_drive_two_copies_from_the_ticket_to_its_end() {
    const SOON: Duration = Duration::from_secs(5);
    let mut d = Desk::new().await;
    d.config = FlowConfig {
        resync: Duration::from_secs(600),
        ..Setup::config()
    };
    let copies = [(); 2].map(|()| {
        let (cancel, rules) = (CancellationToken::new(), d.rules_on(Arc::new(d.s.flow())));
        let token = cancel.clone();
        (cancel, tokio::spawn(async move { rules.run(token).await }))
    });
    let expect = |role| {
        let (space, task) = (d.s.flow(), Task::template().role(role).contract(TICKET));
        async move {
            assert!(
                rd_kind(&space, &task, SOON).await.unwrap().is_some(),
                "{role:?}"
            )
        }
    };
    d.open("b", Wants::Code).await;
    expect(TaskRole::Test).await;
    d.hand_in("1", patched("Tests.")).await;
    d.accept_tests("1").await;
    expect(TaskRole::Code).await;
    d.hand_in("1", patched("Code.")).await;
    d.merge("1").await;
    let ended = Ticket::template().ticket(TICKET).state(TicketState::Done);
    assert!(rd_kind(&d.s.flow(), &ended, SOON).await.unwrap().is_some());
    for (cancel, run) in copies {
        cancel.cancel();
        run.await.unwrap().unwrap();
    }
    assert_eq!(issued(&d).await, ["b/test/1/1", "b/code/1/1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_policy_wakes_the_rules_for_what_waits_for_it() {
    let mut d = Desk::new().await;
    d.config = FlowConfig {
        resync: Duration::from_secs(600),
        ..Setup::config()
    };
    declare(&d, "new").await;
    d.open("new", Wants::Code).await;
    d.settle().await;
    let (cancel, rules) = (CancellationToken::new(), d.rules_on(Arc::new(d.s.flow())));
    let token = cancel.clone();
    let run = tokio::spawn(async move { rules.run(token).await });
    // Until it waits for an event.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(d.tasks().await.is_empty());
    same_policy(&d, "new").await;
    let task = Task::template().role(TaskRole::Test).contract(TICKET);
    let task = rd_kind(&d.s.flow(), &task, Duration::from_secs(5)).await;
    assert!(task.unwrap().is_some());
    cancel.cancel();
    run.await.unwrap().unwrap();
}
