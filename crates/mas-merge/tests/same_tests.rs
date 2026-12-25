//! Runs that belong together have to be about the same tests. Which tests a realm has depends on
//! its settings and on the runner, never on the patch.

mod common;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;

use common::*;
use mas_demo::{names, CONTRACT};
use mas_merge::reason;
use mas_trust::{Phase, TestResult};
use mas_vocab::kinds::{Evidence, IssueState, ObligationState, Problem, Rejection, VerifyRequest};
use mas_vocab::{out_kind, DEFAULT_SPACE as DEV};
use tokio_util::sync::CancellationToken;

const PATCH: &str = "stock_report/x.py";

fn about(list: &'static str, answer: Answer) -> Answer {
    Answer::About(list, Box::new(answer))
}

/// The phases that the runner was asked for about realm b, in order.
async fn phases(b: &Bench) -> Vec<Phase> {
    let all = b.all::<Evidence>().await;
    let own = all.iter().filter(|e| e.request.realm == "b");
    own.map(|e| e.request.phase).collect()
}

/// The owner turns a test off while the patch is being judged.
#[tokio::test]
async fn settings_that_change_between_two_runs_cost_no_round() {
    let b = Bench::expanded().await;
    let changed = AtomicBool::new(false);
    let _runner = b.runner(move |r| match r.phase {
        // The first of all.
        Phase::Control if !changed.swap(true, SeqCst) => about("old", truth(r)),
        _ => about("new", truth(r)),
    });
    b.offer("bob", "b", PATCH).await;
    b.expect_merge("b").await;
    let mut phases = phases(&b).await;
    phases.sort();
    let once_more = [
        Phase::Control,
        Phase::Control,
        Phase::Green,
        Phase::Regression,
    ];
    assert_eq!(phases, once_more);
    assert!(b.all::<Rejection>().await.is_empty());
    assert_eq!(b.obligation("b").await, (ObligationState::Proven, 1));
}

/// A test that cannot pass on the runner is turned off after the patch has failed it, and before
/// the same was run without the patch. That it passes there is no longer the patch's fault.
#[tokio::test]
async fn settings_that_change_before_the_run_without_the_patch_cost_no_round() {
    let b = Bench::expanded().await;
    let base = b.head("b").await;
    let changed = AtomicBool::new(false);
    let _runner = b.runner(move |r| {
        if r.phase == Phase::Regression && r.subject == base {
            changed.store(true, SeqCst);
        }
        match changed.load(SeqCst) {
            true => about("new", truth(r)),
            false => about("old", Answer::Signed(TestResult::Failed)),
        }
    });
    b.offer("bob", "b", PATCH).await;
    b.expect_merge("b").await;
    assert!(b.all::<Rejection>().await.is_empty());
    assert_eq!(b.obligation("b").await, (ObligationState::Proven, 1));
}

/// One runner has another version of the language than the other, and with it other tests.
#[tokio::test]
async fn runners_that_disagree_are_a_problem_for_people() {
    let b = Bench::expanded().await;
    let runner = b.runner(|r| {
        let control = r.phase == Phase::Control;
        let (list, tests) = match control {
            true => (
                "one",
                vec!["example.com/b.TestNew", "example.com/b.TestSum"],
            ),
            false => ("two", vec!["example.com/b.TestSum"]),
        };
        about(
            list,
            match control {
                true => Answer::Ran(vec![], tests),
                false => Answer::Ran(tests, vec![]),
            },
        )
    });
    b.offer("bob", "b", PATCH).await;
    let why = deferred(one(&b.actor("b")).await);
    let problem = b.problems().await.remove(0);
    let key = format!("{CONTRACT}/runners-disagree:b#");
    assert!(problem.key.starts_with(&key), "{}", problem.key);
    assert!(why.contains(&problem.key), "{why}");
    for part in [
        "realm \"b\"",
        "example.com/b.TestNew",
        names::RUNNER,
        "version of Go",
        "space.toml",
        "close this problem",
    ] {
        assert!(problem.text.contains(part), "{part}: {}", problem.text);
    }
    assert!(!problem.text.contains("TestSum"), "{}", problem.text);
    assert!(b.all::<Rejection>().await.is_empty());
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    // That is enough to know, and it goes on when somebody has seen to it.
    let count = b.answered("b").await;
    assert!(count <= 12, "{count}");
    deferred(one(&b.actor("b")).await);
    assert_eq!(b.answered("b").await, count);
    assert_eq!(b.problems().await.len(), 1);
    drop(runner);
    close(&b, &problem).await;
    let _runner = b.runner(|r| about("two", truth(r)));
    b.expect_merge("b").await;
}

/// A run that did not compile names no tests. Then the lists that the runners have published say
/// which differ.
#[tokio::test]
async fn the_published_lists_say_which_tests_differ() {
    for published in [true, false] {
        let b = Bench::expanded().await;
        let _runner = b.runner(|r| match r.phase {
            Phase::Control => about("one", Answer::Ran(vec![], vec!["go build ./..."])),
            _ => about("two", Answer::Ran(vec!["go build ./..."], vec![])),
        });
        if published {
            let runner = b.handle(names::RUNNER);
            for list in ["one", "two"] {
                let kit = own_tests(&b.world, "b", list);
                out_kind(&runner, DEV, &kit).await.unwrap();
            }
        }
        b.offer("bob", "b", PATCH).await;
        deferred(one(&b.actor("b")).await);
        let text = b.problems().await.remove(0).text.clone();
        for list in ["one", "two"] {
            let test = format!("test_it.T.only_{list}");
            assert_eq!(text.contains(&test), published, "{text}");
        }
        assert!(!text.contains("test_it.T.a"), "{text}");
        assert!(!text.contains("go build"), "{text}");
    }
}

/// The same for a consumer whose tests prove a removal, and for the provider's own.
#[tokio::test]
async fn a_consumer_that_changes_its_settings_holds_no_removal_up() {
    let b = Bench::all_adapted().await;
    let failed = Arc::new(AtomicBool::new(false));
    let _runner = b.runner(move |r: &VerifyRequest| {
        let own = r.phase == Phase::ProviderVerify && r.realm == "c";
        if !own {
            return truth(r);
        }
        // Fails once with the patch. When the same is run without it, the tests are others.
        match failed.swap(true, SeqCst) {
            false => about("old", Answer::Signed(TestResult::Failed)),
            true => about("new", truth(r)),
        }
    });
    b.offer("alice", "a", "inventory_api/x.py").await;
    b.expect_merge("a").await;
    assert!(b.all::<Rejection>().await.is_empty());
}

/// Evidence is signed for good, so an old one can be there whenever a merge is judged again.
#[tokio::test]
async fn a_merge_is_vouched_for_again_with_runs_about_the_same_tests() {
    let b = Bench::expanded().await;
    let before = b.rev().await;
    let runner = b.runner(truth);
    stop_when_pushed(&b).await;
    let cancel = CancellationToken::new();
    drop(runner);
    let new = rotate(&b, "b", before).await;
    // Meanwhile one run was done anew, about other tests.
    let green = b.all::<Evidence>().await.into_iter();
    let green = green.map(|e| e.item.request);
    let green = green
        .filter(|r| r.realm == "b" && r.phase == Phase::Green)
        .collect::<Vec<_>>();
    let later = evidence(&b.world, &green[0], &about("new", truth(&green[0])));
    let runner = b.handle(names::RUNNER);
    out_kind(&runner, DEV, &later).await.unwrap();

    let actor = || b.actor_with_key(b.config("b"), new.clone());
    let judge = || async {
        let reports = actor().reconcile(&cancel).await.unwrap();
        let outcomes: Vec<_> = reports.into_iter().map(|r| r.outcome).collect();
        outcomes
    };
    let first = judge().await;
    let _runner = b.runner(|r| about("new", truth(r)));
    for _ in 0..500 {
        if b.records("b").await.iter().any(|r| r.envelope.rev > before) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        judge().await;
        let _ = actor().process_one(NOW, &cancel).await;
    }
    assert!(
        b.problems().await.is_empty(),
        "nothing speaks against it: {first:?}"
    );
    let manifests: BTreeSet<String> = b
        .all::<Evidence>()
        .await
        .iter()
        .filter(|e| e.request.realm == "b")
        .map(|e| e.kit_manifest.to_string())
        .collect();
    assert_eq!(manifests.len(), 2);
    assert_eq!(b.records("b").await.len(), 1);
}

/// Whoever is not concerned dismisses nothing by closing such a problem.
#[tokio::test]
async fn strangers_do_not_talk_a_quarrel_away() {
    let b = Bench::expanded().await;
    let forged = Problem {
        key: format!("{CONTRACT}/runners-disagree:b#{}", u64::MAX),
        state: IssueState::Closed,
        text: String::new(),
    };
    let carol = b.handle(&names::agent("carol"));
    out_kind(&carol, DEV, &forged).await.unwrap();
    let _runner = b.runner(|r| match r.phase {
        Phase::Green => Answer::Signed(TestResult::Failed),
        _ => truth(r),
    });
    b.offer("bob", "b", PATCH).await;
    rejected(one(&b.actor("b")).await, reason::POLICY_UNSATISFIED);
}
