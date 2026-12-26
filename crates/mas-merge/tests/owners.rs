//! What no patch can mend, and an owner can.

mod common;

use common::*;
use mas_core::{Space, Step};
use mas_demo::{names, CONTRACT};
use mas_flow::{FlowConfig, Rules};
use mas_merge::{MergeConfig, Next, Outcome};
use mas_trust::{Phase, TaskRole, TestExecution, TestResult};
use mas_vocab::kinds::{Dependency, IssueState, Obligation, ObligationState, Problem, Rejection};
use mas_vocab::{holds_back, transition, BlobStore, Kind};
use tokio_util::sync::CancellationToken;

const PATCH: &str = "stock_report/x.py";
const COMPILES: &str = mas_go::COMPILES;
const TESTS_COMPILE: &str = mas_go::TESTS_COMPILE;
const GONE: &str = TestExecution::TESTS_USE_WHAT_IS_GONE;
/// Tests of the realm's own.
const SUM: &str = "example.com/b/report.TestSum";
const TABLE: &str = "example.com/b/report.TestTable";
const OTHER: &str = "example.com/b/report.TestOther";

const LOG: &str = "== run 1 of 1: 0 passed, 3 failed, 0 skipped\n\
    # example.com/b/report\n\
    report/report.go:7:3: e.Cents undefined (type Entry has no field or method Cents)\n\
    FAIL\texample.com/b/report [build failed]\n";

fn ran(passed: &[&'static str], failed: &[&'static str]) -> Answer {
    Answer::Ran(passed.to_vec(), failed.to_vec())
}

fn all_passed() -> Answer {
    ran(&[COMPILES, TESTS_COMPILE, SUM, TABLE, OTHER], &[])
}

/// The last rejection of a patch for realm b.
async fn last_rejection(b: &Bench) -> Rejection {
    let mut all = b.all::<Rejection>().await;
    all.retain(|r| r.realm == "b");
    all.pop().unwrap().item.clone()
}

fn next(outcome: &Outcome) -> Next {
    match outcome {
        Outcome::Rejected { next, .. } => *next,
        other => panic!("{other:?}"),
    }
}

async fn close_by(b: &Bench, person: &str, problem: &mas_vocab::Typed<Problem>) {
    let closed = Problem {
        state: IssueState::Closed,
        ..problem.item.clone()
    };
    let owner = b.handle(&names::owner(person));
    transition(&owner, problem, &closed, NOW)
        .await
        .unwrap()
        .unwrap();
}

/// The tests pass without the old behaviour before anybody has changed anything. That ends like
/// it does for a worker whose agent has found nothing to change.
#[tokio::test]
async fn a_patch_where_nothing_was_to_adapt_costs_no_round() {
    let nothing: [(Answer, &str); 3] = [
        (all_passed(), "pass with version"),
        (
            ran(&[COMPILES, TESTS_COMPILE], &[]),
            "there are none, or all were skipped",
        ),
        (
            Answer::Signed(TestResult::Passed),
            "nothing for an agent to adapt",
        ),
    ];
    for (control, says) in nothing {
        let b = Bench::expanded().await;
        let runner = b.runner(move |r| match r.phase {
            Phase::Control => control.clone(),
            // Nobody waits for the others.
            _ => Answer::Silence,
        });
        let base = b.head("b").await;
        let task = b.tasks("b").await.remove(0);
        b.offer("bob", "b", PATCH).await;
        let outcome = one(&b.actor("b")).await;
        assert_eq!(next(&outcome), Next::Reopened { round: 1 });
        let detail = rejected(outcome, "nothing-to-adapt");
        assert_eq!(b.head("b").await, base);
        assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
        assert_eq!(b.tasks("b").await.remove(0).key(), task.key());

        // Whoever works for the owner sees that there is no use in claiming it now.
        let problem = b.problems().await.remove(0);
        assert_eq!(problem.key, Problem::nothing_to_adapt(&task));
        assert!(detail.contains(&problem.key), "{detail}");
        let verifier = b.verifier().await;
        assert!(holds_back(&problem, &task, "bob", Some(&verifier)));
        for part in [says, "mas apply --withdraw", base.as_str()] {
            assert!(problem.text.contains(part), "{part}: {}", problem.text);
        }
        // One that does so all the same is told the same, and people are not told twice.
        let count = b.answered("b").await;
        b.offer("bob", "b", "stock_report/y.py").await;
        rejected(one(&b.actor("b")).await, "nothing-to-adapt");
        assert_eq!(b.answered("b").await, count);
        assert_eq!(b.problems().await.len(), 1);
        drop(runner);

        // The owner sees to it that a test runs and fails, here with other settings.
        close_by(&b, "bob", &problem).await;
        let _runner = b.runner(truth);
        b.offer("bob", "b", PATCH).await;
        b.expect_merge("b").await;
    }
}

/// While the owner is still to look at it, something else can use up the round. It is the same
/// cause all the same, and one problem.
#[tokio::test]
async fn that_nothing_is_to_adapt_is_one_problem_in_all_rounds() {
    let b = Bench::expanded().await;
    let runner = b.runner(|r| match r.phase {
        Phase::Control => all_passed(),
        _ => Answer::Silence,
    });
    b.offer("bob", "b", PATCH).await;
    rejected(one(&b.actor("b")).await, "nothing-to-adapt");
    let problem = b.problems().await.remove(0);
    let first = b.tasks("b").await.remove(0);

    b.offer("bob", "b", "tests/test_stock_report.py").await;
    let outcome = one(&b.actor("b")).await;
    assert_eq!(next(&outcome), Next::Reopened { round: 2 });
    let second = b.tasks("b").await.remove(0);
    let verifier = b.verifier().await;
    for task in [&first, &second] {
        assert!(holds_back(&problem, task, "bob", Some(&verifier)));
    }

    b.offer("bob", "b", PATCH).await;
    let detail = rejected(one(&b.actor("b")).await, "nothing-to-adapt");
    let open = b.problems().await;
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].id(), problem.id());
    assert!(detail.contains(&problem.key), "{detail}");
    drop(runner);

    close_by(&b, "bob", &problem).await;
    let _runner = b.runner(truth);
    b.offer("bob", "b", PATCH).await;
    b.expect_merge("b").await;
}

/// Nothing leaves out what the provider has forgotten to leave out. Its first patch is mended by
/// another one for the same change, and then the consumer has something to adapt.
#[tokio::test]
async fn the_provider_may_be_why_nothing_is_to_adapt() {
    let b = Bench::expanded().await;
    let forgetful = b.head("a").await.to_string();
    let provider = forgetful.clone();
    let _runner = b.runner(move |r| {
        let commit = r.fixture.as_ref().map(|f| f.commit.clone());
        match r.phase {
            Phase::Control if commit.as_ref() == Some(&provider) => all_passed(),
            _ => truth(r),
        }
    });
    b.offer("bob", "b", PATCH).await;
    rejected(one(&b.actor("b")).await, "nothing-to-adapt");
    let problem = b.problems().await.remove(0);
    for part in [
        "\"alice\"",
        &forgetful,
        "MAS_OLD_PATH=off",
        mas_go::OLD_PATH_OFF_TAG,
    ] {
        assert!(problem.text.contains(part), "{part}: {}", problem.text);
    }
    // First whether it uses that at all, then whether a test shows it.
    let at = |part: &str| problem.text.find(part).expect(part);
    let order = [at("--withdraw"), at("fails without"), at("MAS_OLD_PATH")];
    assert!(order.is_sorted(), "{}", problem.text);

    b.task("a", TaskRole::Expand, None).await;
    b.offer("alice", "a", "inventory_api/mended.py").await;
    assert!(matches!(one(&b.actor("a")).await, Outcome::Merged { .. }));
    close_by(&b, "bob", &problem).await;
    b.offer("bob", "b", PATCH).await;
    b.expect_merge("b").await;
}

/// Only the tests keep the realm from compiling without the old behaviour, or its code does as
/// well. What the patch does with the old behaviour there says nothing about that.
#[tokio::test]
async fn tests_that_use_what_is_gone_are_for_the_owner() {
    let without = ran(&[COMPILES], &[TESTS_COMPILE, SUM, GONE]);
    let code_too = ran(&[], &[COMPILES, TESTS_COMPILE, SUM]);
    let cases = [
        (code_too.clone(), all_passed(), false),
        (code_too, ran(&[COMPILES], &[TESTS_COMPILE, SUM]), false),
        (without.clone(), all_passed(), true),
    ];
    for (control, regression, only_tests) in cases {
        let b = Bench::expanded().await;
        let green = without.clone();
        let _runner = b.runner(move |r| match r.phase {
            Phase::Control => control.clone(),
            Phase::Green => green.clone(),
            _ => regression.clone(),
        });
        b.offer("bob", "b", PATCH).await;
        let why = deferred(one(&b.actor("b")).await);
        assert!(why.contains("tests of realm b use the old"), "{why}");
        assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
        assert!(b.all::<Rejection>().await.is_empty());
        let problem = b.problems().await.remove(0);
        let key = Problem::tests_use_what_is_gone(CONTRACT, "b", b.world.d1());
        assert_eq!(problem.key, key);
        assert!(why.contains(&key), "{why}");
        let text = &problem.text;
        for part in [
            "\"bob\"",
            "go.mod",
            "branch main",
            "Log: mas blob get sha256:",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(text.contains("--withdraw"), only_tests, "{text}");
        assert!(!text.contains("no patch can help"), "{text}");
        let count = b.answered("b").await;
        deferred(one(&b.actor("b")).await);
        assert_eq!(b.answered("b").await, count);
        assert_eq!(b.all::<Problem>().await.len(), 1);

        // Whoever says that it is settled gets another look, even if the branch is where it was.
        close_by(&b, "bob", &problem).await;
        deferred(one(&b.actor("b")).await);
        assert!(b.answered("b").await > count);
        assert_eq!(b.problems().await.remove(0).key, key);
    }
}

/// It is said once it is clear whether it is only the tests, and that is up to another run.
#[tokio::test]
async fn whether_only_the_tests_use_it_is_waited_for() {
    let b = Bench::expanded().await;
    let _runner = b.runner(|r| match r.phase {
        Phase::Control => Answer::Silence,
        Phase::Green => ran(&[COMPILES], &[TESTS_COMPILE, SUM, GONE]),
        _ => all_passed(),
    });
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(MergeConfig {
        evidence_timeout: std::time::Duration::from_millis(500),
        ..b.config("b")
    });
    let why = deferred(one(&actor).await);
    assert!(why.contains("Control of b"), "{why}");
    assert!(b.all::<Problem>().await.is_empty());
}

/// Without the runner's word that it is the tests, it may as well be the patch, and whoever
/// tries again needs to know what the compiler said.
#[tokio::test]
async fn what_does_not_compile_is_told_to_the_next_round() {
    let b = Bench::expanded().await;
    let base = b.head("b").await;
    let log = b.world.blobs().put(LOG.as_bytes()).await.unwrap();
    let _runner = b.runner_with_log(log, move |r| match r.phase {
        Phase::Control => ran(&[], &[COMPILES, TESTS_COMPILE, SUM]),
        Phase::Green => ran(&[COMPILES], &[TESTS_COMPILE, SUM]),
        _ if r.subject == base => all_passed(),
        _ => all_passed(),
    });
    b.offer("bob", "b", PATCH).await;
    let outcome = one(&b.actor("b")).await;
    assert_eq!(next(&outcome), Next::Reopened { round: 2 });
    let detail = rejected(outcome, mas_merge::reason::POLICY_UNSATISFIED);
    assert!(detail.contains("e.Cents undefined"), "{detail}");
    assert!(detail.contains(SUM), "{detail}");
    assert!(b.all::<Problem>().await.is_empty());
}

/// Fails these tests with the patch, in both runs with it.
fn breaks(tests: &'static [&'static str]) -> Answer {
    let passed = [COMPILES, TESTS_COMPILE, SUM, TABLE, OTHER];
    let passed: Vec<_> = passed.into_iter().filter(|t| !tests.contains(t)).collect();
    ran(&passed, tests)
}

/// Offers a patch for each of these answers, and returns what came of them. Without the patch,
/// all tests pass with the old behaviour and fail without it.
async fn rounds(b: &Bench, answers: Vec<(Answer, Answer)>) -> Vec<Outcome> {
    let mut outcomes = Vec::new();
    for (green, regression) in answers {
        let base = b.head("b").await;
        let _runner = b.runner(move |r| match r.phase {
            Phase::Control => ran(&[COMPILES, TESTS_COMPILE, OTHER], &[SUM, TABLE]),
            _ if r.subject == base => all_passed(),
            Phase::Green => green.clone(),
            _ => regression.clone(),
        });
        b.offer("bob", "b", PATCH).await;
        outcomes.push(one(&b.actor("b")).await);
    }
    outcomes
}

/// A table of test data in the old form: the code reads the new, and no patch may change data
/// that belongs to a test.
#[tokio::test]
async fn the_same_tests_failing_twice_is_enough() {
    let b = Bench::expanded().await;
    let one_test = || breaks(&[TABLE]);
    let two = || breaks(&[SUM, TABLE]);
    let mut outcomes = rounds(&b, vec![(two(), one_test()), (one_test(), two())]).await;
    let last = outcomes.pop().unwrap();
    let first = outcomes.pop().unwrap();
    assert_eq!(next(&first), Next::Reopened { round: 2 });
    let detail = rejected(first, mas_merge::reason::POLICY_UNSATISFIED);
    let says = "pass without the patch";
    let line = detail.lines().find(|l| l.contains(says)).expect(&detail);
    assert!(line.contains(TABLE) && !line.contains(SUM), "{line}");

    assert_eq!(next(&last), Next::Exhausted);
    assert_eq!(b.obligation("b").await, (ObligationState::Exhausted, 2));
    assert!(b.tasks("b").await.is_empty());
    let problem = b.problems().await.remove(0);
    let key = format!("exhausted:b/adapt/{CONTRACT}/{}/2", b.world.d1());
    assert_eq!(problem.key, Problem::key_for(CONTRACT, &key));
    let expanded = b.records("a").await.remove(0).candidate.clone();
    for part in [
        TABLE,
        "\"bob\"",
        "branch main",
        "test data",
        "mas problem retry",
        expanded.as_str(),
    ] {
        assert!(problem.text.contains(part), "{part}: {}", problem.text);
    }
}

/// Anything else may be the agent's fault, and there are rounds for that.
#[tokio::test]
async fn other_failures_use_up_their_rounds() {
    let table = || breaks(&[TABLE]);
    let no_build = || ran(&[], &[COMPILES, TESTS_COMPILE, SUM, TABLE, OTHER]);
    let cases = [
        // Not the same test.
        vec![(table(), table()), (breaks(&[SUM]), breaks(&[SUM]))],
        // Only without the old behaviour, which the patch has to do without.
        vec![(table(), all_passed()), (table(), all_passed())],
        // It has not been run at all.
        vec![(no_build(), no_build()), (no_build(), no_build())],
        vec![(table(), table()), (no_build(), no_build())],
    ];
    for answers in cases {
        let b = Bench::expanded().await;
        let outcomes = rounds(&b, answers).await;
        let next: Vec<_> = outcomes.iter().map(next).collect();
        let want = [Next::Reopened { round: 2 }, Next::Reopened { round: 3 }];
        assert_eq!(next, want);
        assert!(b.problems().await.is_empty());
    }
}

/// What was said about patches for the branch as it was before its tests were corrected does not
/// count.
#[tokio::test]
async fn corrected_tests_get_their_rounds() {
    let b = Bench::expanded().await;
    let table = || breaks(&[TABLE]);
    let outcomes = rounds(&b, vec![(table(), table())]).await;
    assert_eq!(next(&outcomes[0]), Next::Reopened { round: 2 });
    move_on(&b, "b").await;
    let outcomes = rounds(&b, vec![(table(), table())]).await;
    assert_eq!(next(&outcomes[0]), Next::Reopened { round: 3 });
}

/// Whatever the reason, whoever is asked to look sees which tests failed.
#[tokio::test]
async fn the_last_rejection_names_the_failed_tests() {
    let b = Bench::expanded().await;
    let only = |test: &'static str| {
        let failed = match test {
            SUM => breaks(&[SUM]),
            _ => breaks(&[OTHER]),
        };
        (failed, all_passed())
    };
    let outcomes = rounds(&b, vec![only(SUM), only(SUM), only(OTHER)]).await;
    assert_eq!(next(&outcomes[2]), Next::Exhausted);
    let text = b.problems().await.remove(0).text.clone();
    assert!(text.contains(&format!("failed: {OTHER}")), "{text}");
    assert!(!text.contains("test data"), "{text}");
}

/// The owner says that the realm does not use the contract. Nobody has to decide on the patch
/// any more.
#[tokio::test]
async fn a_withdrawn_dependency_frees_the_realm_of_its_patch() {
    for waiting in [false, true] {
        let b = Bench::expanded().await;
        let runner = waiting.then(|| {
            b.runner(|r| match r.phase {
                Phase::Control => ran(&[COMPILES], &[TESTS_COMPILE, SUM, GONE]),
                Phase::Green => ran(&[COMPILES], &[TESTS_COMPILE, SUM, GONE]),
                _ => all_passed(),
            })
        });
        b.offer("bob", "b", PATCH).await;
        let actor = b.actor("b");
        let job = match waiting {
            true => {
                deferred(one(&actor).await);
                close_by(&b, "bob", &b.problems().await.remove(0)).await;
                None
            }
            false => {
                let job = tokio::spawn(async move { one(&actor).await });
                b.requested().await;
                Some(job)
            }
        };

        // Carol's as well, which is not up to him.
        let bob = b.handle(&names::owner("bob"));
        for realm in ["c", "b"] {
            let gone = Step::new().take(Dependency::template().realm(realm).into());
            bob.step(&gone, NOW).await.unwrap().unwrap();
        }
        let outcome = match job {
            Some(job) => job.await.unwrap(),
            None => one(&b.actor("b")).await,
        };
        assert_eq!(next(&outcome), Next::Nothing);
        let detail = rejected(outcome, "dependency-withdrawn");
        assert!(detail.contains(CONTRACT), "{detail}");
        assert_eq!(last_rejection(&b).await.reason, "dependency-withdrawn");
        assert!(b.tasks("b").await.is_empty());
        assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));

        // The rules do the rest, and nothing is left that waits for the realm.
        let rules = Rules::new(
            b.handle(names::FLOW),
            b.world.verifier().clone(),
            FlowConfig::default(),
        );
        let tick = rules.tick().await.unwrap();
        assert_eq!(tick.withdrawn, [format!("{CONTRACT}/b")]);
        let left = b.all::<Obligation>().await;
        assert!(left.iter().all(|o| o.realm != "b"));

        // Carol has withdrawn nothing.
        drop(runner);
        let _runner = b.runner(truth);
        b.offer("carol", "c", PATCH).await;
        b.expect_merge("c").await;
    }
}

/// The merge is in the branch already. That the realm is not a consumer any more does not undo
/// it.
#[tokio::test]
async fn a_dependency_withdrawn_after_the_merge_changes_nothing() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    stop_when_pushed(&b).await;
    let cancel = CancellationToken::new();
    let gone = Step::new().take(Dependency::template().realm("b").into());
    let bob = b.handle(&names::owner("bob"));
    bob.step(&gone, NOW).await.unwrap().unwrap();
    for _ in 0..500 {
        b.actor("b").reconcile(&cancel).await.unwrap();
        if !b.records("b").await.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _ = b.actor("b").process_one(NOW, &cancel).await;
    }
    assert_eq!(b.records("b").await.len(), 1);
    assert!(b.all::<Rejection>().await.is_empty());
}
