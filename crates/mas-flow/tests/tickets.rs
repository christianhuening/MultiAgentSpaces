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
use mas_flow::{status, Activity, FlowConfig};
use mas_trust::{Role, TaskRole, TrustPolicy as Trusted};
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

/// Owners may write tasks, but for tickets the rules do.
#[tokio::test]
async fn a_task_by_an_owner_leads_to_nothing() {
    let d = Desk::new().await;
    d.open("b", Wants::Answer).await;
    d.settle().await;
    d.hand_in("1", blocked(&[], vec![need("c", "Look at the logs")]))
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
    assert_eq!(d.tasks().await, ["c/test/2/1"]);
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

// --- reports ------------------------------------------------------------------------------------

#[tokio::test]
async fn work_that_the_ticket_has_already_is_not_there_twice() {
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    let found = vec![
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
    d.hand_in("1", blocked(&[], vec![])).await;
    d.settle().await;
    let job = d.job("1").await;
    assert_eq!((job.state, d.tasks().await.len()), (JobState::Failed, 0));
    let why = job.why.clone().unwrap();
    assert!(
        why.contains("Round 3") && why.contains("named none"),
        "{why}"
    );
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
    let d = Desk::new().await;
    d.open("b", Wants::Code).await;
    d.settle().await;
    for n in 1..=10 {
        assert_eq!(d.tasks().await, ["b/test/1/1"], "{n}");
        d.hand_in("1", patched(&format!("Tests {n}."))).await;
        d.accept_tests("1").await;
        d.settle().await;
        assert_eq!(d.tasks().await, [format!("b/code/1/{n}")]);
        d.hand_in("1", patched("Code.")).await;
        d.turn_down("1", reason::TESTS_DO_NOT_APPLY, None).await;
        d.settle().await;
    }
    // Not for ever.
    assert_eq!(d.states().await, "failed");
    assert_eq!(d.problems().await.len(), 1);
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

    // The root lets Alice speak for it, and she declares it.
    let alice = names::owner("alice");
    let admit = |t: &mut Trusted| {
        let mut keys = t.keys.iter_mut();
        let hers = keys.find(|k| k.role == Role::Owner && k.subject == "alice");
        let hers = hers.unwrap();
        hers.realms.push("warehouse".into());
    };
    d.s.trust(names::ROOT, 2, admit).await;
    let mut realms = d.s.all::<Realm>().await;
    realms.retain(|r| r.realm == "a");
    let realm = Realm {
        realm: "warehouse".into(),
        ..realms.remove(0).item
    };
    d.put(&alice, &realm).await;
    d.settle().await;
    assert_eq!(d.states().await, "open");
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
    assert!(shown.contains("by alice is being judged"), "{shown}");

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
