//! The worker with tasks for tickets (section 14.5), in alice's realm, which needs no provider.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use mas_core::{EventKind, Space, Step};
use mas_demo::names;
use mas_harness::{HarnessEvent, LimitKind, MockHarness};
use mas_trust::TaskRole;
use mas_vocab::kinds::{OpenTo, Patch, Report, ReportOutcome, Task, Usage, Wants};
use mas_vocab::{answered_task, out_kind, Kind, Typed, DEFAULT_SPACE};
use mas_worker::{Outcome, WorkerConfig};

const NOW: Duration = Duration::ZERO;

/// Asks for a function that the repository does not have.
const NEW_TEST: &str = "cat > tests/test_count.py <<'END'
import unittest

import _bootstrap  # noqa: F401
import inventory_api


class CountTest(unittest.TestCase):
    def test_counts_the_items(self):
        self.assertEqual(inventory_api.count(), len(inventory_api.list_items()))
END
";
const NEW_CODE: &str = "cat >> inventory_api/__init__.py <<'END'


def count():
    return len(list_items())
END
";

async fn out(s: &Setup, job: &str, role: TaskRole) -> Task {
    let task = ticket_task("a", job, role, None);
    s.out(&task).await;
    task
}

/// Runs a script as alice's agent on the next task.
async fn work(s: &Setup, script: &str) -> Outcome {
    work_with(s, s.config("alice", agent(script))).await
}

async fn work_with(s: &Setup, config: WorkerConfig) -> Outcome {
    let worker = s.worker_with("alice", config);
    worker.work_one(NOW, &token()).await.unwrap()
}

fn agent(script: &str) -> MockHarness {
    MockHarness::command("/bin/sh", ["-euc", script])
}

fn is_patched(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Patched { .. })
}

/// The reason why there is neither a patch nor a report.
fn failure(outcome: Outcome) -> String {
    match outcome {
        Outcome::Failed { reason, .. } => reason,
        other => panic!("{other:?}"),
    }
}

async fn only<T: Kind>(s: &Setup) -> Typed<T> {
    let mut all = s.all::<T>().await;
    assert_eq!(all.len(), 1);
    all.remove(0)
}

/// Whether the report counts, by the rules that the flow goes by.
async fn counts(s: &Setup, report: &Typed<Report>) -> bool {
    let flow = s.handle(names::FLOW);
    let task = answered_task(&flow, s.world.verifier(), report).await;
    task.unwrap().is_some()
}

/// The agent sees its tests fail with the program it is told to use, and what it reports comes in
/// the same step as its patch, without the file.
#[tokio::test(flavor = "multi_thread")]
async fn tests_that_fail_are_offered_together_with_a_report() {
    let s = Setup::new().await;
    let task = out(&s, "1", TaskRole::Test).await;
    let head = s.world.realm("a").unwrap().head.clone();
    let script = format!(
        "test \"$(git rev-parse HEAD)\" = {head}; test ! -e ../fixture
         python3 ../check.py > /dev/null
         {NEW_TEST}
         if python3 ../check.py > ../said; then exit 1; fi
         grep -q 'test_counts_the_items' ../said; grep -q 'some tests failed' ../said
         cat > MAS_REPORT.json <<'END'
         {{\"summary\": \"One test.\", \"found\": [
            {{\"title\": \"Show the count\", \"realm\": \"b\", \"needed\": true}},
            {{\"title\": \"Who counts?\", \"wants\": \"answer\"}}]}}
END
         echo 'the last message'"
    );
    let outcome = work(&s, &script).await;
    let Outcome::Patched { patch, rev, .. } = &outcome else {
        panic!("{outcome:?}")
    };

    let offered = only::<Patch>(&s).await;
    assert_eq!(offered.id(), *patch);
    assert_eq!(offered.touched, ["tests/test_count.py"]);
    assert_eq!((&offered.base, offered.role), (&head, TaskRole::Test));
    assert_eq!((&*offered.contract, &*offered.target), (TICKET, "1"));
    assert_eq!(offered.summary, "One test.");
    offered.verify(s.world.verifier()).unwrap();
    let report = only::<Report>(&s).await;
    assert_eq!((&*report.ticket, &*report.job), (TICKET, "1"));
    assert_eq!((&*report.author, &report.task), ("alice", &task.key()));
    assert_eq!(report.outcome, ReportOutcome::Done);
    assert!(report.offers);
    assert_eq!(report.summary, "One test.");
    let found = &report.found;
    assert_eq!(
        (found[0].realm.as_deref(), found[0].needed),
        (Some("b"), true)
    );
    assert_eq!((found[1].wants, found[1].needed), (Wants::Answer, false));
    assert!(counts(&s, &report).await);

    let log = s.kernel.log(rev - 1, 1).await.unwrap();
    let events = log[0].events();
    let events: Vec<_> = events
        .map(|e| (e.kind, e.tuple.tuple.kind.clone()))
        .collect();
    let one_step = [
        (EventKind::Taken, "task"),
        (EventKind::Out, "patch"),
        (EventKind::Out, "report"),
        (EventKind::Out, "usage"),
    ];
    assert_eq!(events, one_step.map(|(what, kind)| (what, kind.to_owned())));
    assert!(s.runs("alice").is_empty());
}

/// The tests are in a commit that no branch has.
#[tokio::test(flavor = "multi_thread")]
async fn code_is_written_on_top_of_its_tests() {
    let s = Setup::new().await;
    out(&s, "1", TaskRole::Test).await;
    assert!(is_patched(&work(&s, NEW_TEST).await));
    let tests = only::<Patch>(&s).await;
    let with_tests = s.publish_tests(&tests).await;

    let task = ticket_task("a", "1", TaskRole::Code, Some(with_tests.clone()));
    s.out(&task).await;
    let script = format!(
        "if python3 ../check.py > /dev/null; then exit 1; fi
         {NEW_CODE}
         python3 ../check.py > ../said; grep -q 'all passed' ../said
         echo 'It counts.'"
    );
    // The first patch is still undecided.
    assert!(is_patched(&work(&s, &script).await));
    let patches = s.all::<Patch>().await;
    let code = patches.iter().find(|p| p.role == TaskRole::Code).unwrap();
    assert_eq!(code.base, with_tests);
    assert_eq!(code.touched, ["inventory_api/__init__.py"]);
    let reports = s.all::<Report>().await;
    let report = reports.iter().find(|r| r.role == TaskRole::Code).unwrap();
    // It has left no file, so its last message is all there is.
    assert_eq!(
        (&*report.summary, report.outcome),
        ("It counts.", ReportOutcome::Done)
    );
    assert!(report.offers && report.found.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_patch_there_is_still_a_report() {
    use ReportOutcome::{Blocked, Done, TestsWrong};
    let s = Setup::new().await;
    let changes = "echo x >> inventory_api/__init__.py; echo x > tests/test_x.py";
    let blocked = "echo '{\"outcome\": \"blocked\", \"needs\": [\"7\"]}' > MAS_REPORT.json
        echo 'I need the prices.'";
    let wrong =
        "echo '{\"outcome\": \"tests-wrong\", \"summary\": \"3 is not 4.\"}' > MAS_REPORT.json";
    for (job, role, script, outcome, summary) in [
        (
            "1",
            TaskRole::Test,
            format!("{changes}; {blocked}"),
            Blocked,
            "I need the prices.",
        ),
        (
            "2",
            TaskRole::Code,
            format!("{changes}; {wrong}"),
            TestsWrong,
            "3 is not 4.",
        ),
        (
            "3",
            TaskRole::Code,
            "echo 'All there.'".into(),
            Done,
            "All there.",
        ),
        (
            "4",
            TaskRole::Answer,
            format!("{changes}; echo 'It is 42.'"),
            Done,
            "It is 42.",
        ),
    ] {
        let task = out(&s, job, role).await;
        let ended = work(&s, &script).await;
        let reports = s.all::<Report>().await;
        let report = reports.iter().find(|r| r.job == job).unwrap();
        let Outcome::Reported {
            task: key,
            outcome: said,
            report: id,
            ..
        } = ended
        else {
            panic!("{ended:?}")
        };
        assert_eq!((key, said, id), (task.key(), outcome, report.id()));
        assert_eq!((report.outcome, &*report.summary), (outcome, summary));
        assert!(!report.offers);
        assert_eq!(report.needs.len(), usize::from(outcome == Blocked));
        assert!(counts(&s, report).await);
    }
    assert!(s.all::<Patch>().await.is_empty() && s.all::<Task>().await.is_empty());
    assert_eq!(s.all::<Usage>().await.len(), 4);
    assert!(s.fail_reasons().await.is_empty());
}

/// Nothing of it gets into the space but the reason. Which files are no report, the tests beside the
/// code say.
#[tokio::test(flavor = "multi_thread")]
async fn work_that_nobody_could_use_counts_as_a_failed_attempt() {
    let s = Setup::new().await;
    let report = |json: &str| format!("{NEW_TEST}\necho '{json}' > MAS_REPORT.json");
    let title = |title: &str| report(&format!("{{\"found\": [{{\"title\": \"{title}\"}}]}}"));
    let many = vec!["{\"title\": \"x\"}"; Report::MAX_FOUND + 1].join(", ");
    let (test, code) = (TaskRole::Test, TaskRole::Code);
    let cases = [
        (test, report("{"), "not as it was described"),
        (
            test,
            format!("{NEW_TEST}\nln -s /etc/passwd MAS_REPORT.json"),
            "no plain file",
        ),
        (
            test,
            report(&format!("{{\"found\": [{many}]}}")),
            "at most 20",
        ),
        (
            test,
            title(&"x".repeat(Report::MAX_TITLE_CHARS + 1)),
            "at most 200",
        ),
        (
            test,
            report("{\"needs\": [\"the other\"]}"),
            "not the number of a job",
        ),
        (
            test,
            report("{\"outcome\": \"tests-wrong\"}"),
            "only role code",
        ),
        (
            test,
            format!("{NEW_TEST}\n{NEW_CODE}"),
            "changed inventory_api/__init__.py",
        ),
        (
            code,
            format!("{NEW_TEST}\n{NEW_CODE}"),
            "changed tests/test_count.py",
        ),
        (
            code,
            "echo '{}' > inventory_api/MAS_REPORT.json".into(),
            "not at the root",
        ),
        (TaskRole::Answer, "true".into(), "no answer"),
    ];
    let count = cases.len();
    for (at, (role, script, why)) in cases.into_iter().enumerate() {
        let task = out(&s, &(at + 1).to_string(), role).await;
        let reason = failure(work(&s, &script).await);
        assert!(reason.contains(why), "{reason}");
        assert_eq!(s.fail_reasons().await.last(), Some(&reason));
        let left = only::<Task>(&s).await;
        assert_eq!((left.key(), left.envelope.attempt), (task.key(), 1));
        // Out of the way of the next, whatever its pause.
        let flow = s.handle(names::FLOW);
        let gone = Step::new().take(left.this());
        let gone = flow.step(&gone, Duration::from_secs(10)).await;
        gone.unwrap().unwrap();
    }
    assert!(s.all::<Report>().await.is_empty() && s.all::<Patch>().await.is_empty());
    assert_eq!(s.all::<Usage>().await.len(), count);
}

/// No agent can do anything about it, so none is paid for it, and the space does not try for ever.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_with_a_report_of_its_own_uses_up_the_task() {
    let s = Setup::new().await;
    s.push_script("a", "echo '{}' > MAS_REPORT.json");
    out(&s, "1", TaskRole::Answer).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let counting = runs.clone();
    let harness = MockHarness::from_fn(move |_, _| {
        counting.fetch_add(1, Ordering::SeqCst);
        Vec::new()
    });
    for _ in 0..s.kernel.config().default_max_attempts {
        let worker = s.worker("alice", harness.clone());
        let outcome = worker.work_one(Duration::from_secs(10), &token()).await;
        let reason = failure(outcome.unwrap());
        assert!(
            reason.contains("the repository has MAS_REPORT.json"),
            "{reason}"
        );
    }
    assert_eq!(s.events_of(EventKind::Dead, "task").await.len(), 1);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert!(s.all::<Usage>().await.is_empty());
}

/// As the file is JSON, a secret can be written in it in other ways than elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn no_text_of_a_report_gives_a_secret_away() {
    const SECRET: &str = "planted-value-4712";
    let s = Setup::new().await;
    out(&s, "1", TaskRole::Answer).await;
    out(&s, "2", TaskRole::Answer).await;
    let escaped = SECRET.replacen('p', "\\u0070", 1);
    let script = format!(
        "cat > MAS_REPORT.json <<'END'
{{\"summary\": \"It is {escaped}.\",
 \"found\": [{{\"title\": \"Change {SECRET}\", \"description\": \"{escaped}\"}}]}}
END"
    );
    let config = |script: &str| WorkerConfig {
        secrets: vec![SECRET.into()],
        ..s.config("alice", agent(script))
    };
    for script in [script, format!("echo 'It is {SECRET}.'")] {
        let outcome = work_with(&s, config(&script)).await;
        assert!(matches!(outcome, Outcome::Reported { .. }), "{outcome:?}");
    }
    let reports = s.all::<Report>().await;
    for report in &reports {
        assert_eq!(report.summary, "It is [redacted].");
    }
    assert_eq!(reports[0].found[0].title, "Change [redacted]");
    assert_eq!(reports[0].found[0].description, "[redacted]");
    let log = format!("{:?}", s.kernel.log(0, 10_000).await.unwrap());
    assert!(!log.contains("planted-value"));
}

/// The step is made, but the worker does not hear of it: once, and never.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_whose_confirmation_is_lost_is_written_once() {
    let s = Setup::new().await;
    let answer = || WorkerConfig {
        finish_timeout: Duration::from_millis(1200),
        ..s.config("alice", agent("echo 'It is 42.'"))
    };
    let space = || Faulty::new(s.handle(&names::agent("alice")), Renewals::Work);
    out(&s, "1", TaskRole::Answer).await;
    let once = space();
    once.lose_steps.store(1, Ordering::SeqCst);
    let outcome = s.worker_on(answer(), once).work_one(NOW, &token()).await;
    let outcome = outcome.unwrap();
    assert!(matches!(outcome, Outcome::Reported { .. }), "{outcome:?}");
    assert!(s.all::<Task>().await.is_empty());

    out(&s, "2", TaskRole::Answer).await;
    let never = space();
    never.lose_steps.store(usize::MAX, Ordering::SeqCst);
    let outcome = s.worker_on(answer(), never).work_one(NOW, &token()).await;
    let reason = failure(outcome.unwrap());
    assert!(
        reason.contains("reporting, with unknown result"),
        "{reason}"
    );
    assert!(s.all::<Task>().await.is_empty());
    assert_eq!(s.all::<Report>().await.len(), 2);
    assert_eq!(s.all::<Usage>().await.len(), 2);
}

/// Patches for tickets are put on top of whatever is there by then, those for a contract are not.
#[tokio::test(flavor = "multi_thread")]
async fn work_for_tickets_goes_on_side_by_side() {
    let s = Setup::new().await;
    let expand = Task {
        role: TaskRole::Expand,
        obligation: None,
        fixture: None,
        ..s.task("a", OpenTo::Owner)
    };
    s.out(&expand).await;
    for job in ["1", "2", "3"] {
        out(&s, job, TaskRole::Test).await;
    }
    let done = |outcome: Outcome| match outcome {
        Outcome::Patched { task, .. } => task,
        other => panic!("{other:?}"),
    };
    let key = |job| ticket_task("a", job, TaskRole::Test, None).key();

    // Both look while all are free, and the other worker is faster. So this one gives back what it
    // takes first, which is for the contract, and goes on with a ticket.
    let space = Faulty::new(s.handle(&names::agent("alice")), Renewals::Work);
    let its = Task::template().target("3");
    *space.rival.lock().unwrap() = Some(its.into());
    let config = s.config("alice", agent("echo 1 > tests/a.json"));
    let outcome = s.worker_on(config, space).work_one(NOW, &token()).await;
    assert_eq!(done(outcome.unwrap()), key("1"));
    let reasons = s.release_reasons().await;
    assert!(
        matches!(&reasons[..], [r] if r.contains("another worker")),
        "{reasons:?}"
    );

    // Now there is an undecided patch as well.
    let outcome = work(&s, "echo 2 > tests/a.json").await;
    assert_eq!(done(outcome), key("2"));
    assert_eq!(work(&s, "echo 3 > x").await, Outcome::Idle);
    let left: Vec<_> = s.all::<Task>().await.iter().map(|t| t.key()).collect();
    assert_eq!(left, [expand.key(), key("3")]);
}

/// Nobody would take the report on them.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_flow_and_the_merge_actor_give_work_for_tickets() {
    let s = Setup::new().await;
    let config = || WorkerConfig {
        verifier: Some(s.world.verifier().clone()),
        ..s.config("alice", agent("echo 'It is 42.'"))
    };
    let task = |job| ticket_task("a", job, TaskRole::Answer, None);
    for (job, author) in [("1", names::owner("alice")), ("2", names::merge_actor("b"))] {
        let author = s.handle(&author);
        out_kind(&author, DEFAULT_SPACE, &task(job)).await.unwrap();
        assert_eq!(work_with(&s, config()).await, Outcome::Idle);
    }
    let merge = s.handle(&names::merge_actor("a"));
    out_kind(&merge, DEFAULT_SPACE, &task("3")).await.unwrap();
    let outcome = work_with(&s, config()).await;
    assert!(matches!(outcome, Outcome::Reported { .. }), "{outcome:?}");
    assert!(counts(&s, &only::<Report>(&s).await).await);
}

/// What the agent has left by then says nothing about how far it would have come.
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_leaves_the_task_and_no_report() {
    let s = Setup::new().await;
    out(&s, "1", TaskRole::Answer).await;
    let harness = MockHarness::from_fn(|_, workspace| {
        std::fs::write(workspace.join("MAS_REPORT.json"), "{\"summary\": \"x\"}").unwrap();
        vec![HarnessEvent::LimitHit {
            resets_at: None,
            kind: LimitKind::UsageLimit,
        }]
    });
    let outcome = work_with(&s, s.config("alice", harness)).await;
    assert!(matches!(outcome, Outcome::LimitHit { .. }), "{outcome:?}");
    assert!(s.all::<Report>().await.is_empty());
    assert_eq!(only::<Task>(&s).await.envelope.attempt, 0);
}

/// Each role is told its own part, and none about a provider or an old behaviour that it has not.
#[tokio::test(flavor = "multi_thread")]
async fn agents_are_told_what_their_role_asks() {
    let s = Setup::new().await;
    let told = Arc::new(Mutex::new(String::new()));
    let harness = {
        let told = told.clone();
        MockHarness::from_fn(move |brief, _| {
            *told.lock().unwrap() = brief.render_prompt();
            vec![HarnessEvent::Done {
                summary: "Done.".into(),
            }]
        })
    };
    for (job, role, part) in [
        (
            "1",
            TaskRole::Test,
            "Change, add or delete only test files, which are those that match `tests/**`",
        ),
        (
            "2",
            TaskRole::Code,
            "Do not change, add or delete test files, which are those that match `tests/**`",
        ),
        ("3", TaskRole::Answer, "no change is kept"),
    ] {
        out(&s, job, role).await;
        let outcome = work_with(&s, s.config("alice", harness.clone())).await;
        assert!(matches!(outcome, Outcome::Reported { .. }), "{outcome:?}");
        let told = told.lock().unwrap();
        for part in [
            "Count the items.",
            part,
            "MAS_REPORT.json",
            "run `python3 ../check.py`",
        ] {
            assert!(told.contains(part), "{part:?} is not in {told}");
        }
        for other in ["provider", "MAS_OLD_PATH", "MAS_FIXTURE_DIR"] {
            assert!(!told.contains(other), "{other:?} is in {told}");
        }
    }
}
