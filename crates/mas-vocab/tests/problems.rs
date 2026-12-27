//! What several actors have to agree on about problems, against a real kernel.

use std::time::Duration;

use mas_core::{Principal, Space};
use mas_kernel::{Config, Handle, Kernel};
use mas_trust::TaskRole;
use mas_vocab::kinds::{IssueState, OpenTo, Problem, Question, Task, TaskBrief};
use mas_vocab::{
    holds_back, is_passing, out_kind, roles, standard_rules, CommitId, Kind, NothingToAdapt,
    Returned, TestsUseWhatIsGone, Typed, DEFAULT_SPACE as DEV,
};

const NOW: Duration = Duration::ZERO;

fn kernel() -> Kernel {
    let person = |name: &str, role: &str, person: &str| Principal {
        owner: Some(person.into()),
        ..Principal::new(name, role)
    };
    let config = Config {
        space_id: "hub".into(),
        principals: vec![
            person("agent-bob", roles::AGENT, "bob"),
            person("agent-eve", roles::AGENT, "eve"),
            Principal::new("merge-b", roles::MERGE_ACTOR),
            Principal::new("flow", roles::FLOW),
        ],
        rules: standard_rules(DEV),
        ..Config::default()
    };
    Kernel::in_memory(config).unwrap()
}

fn task() -> Task {
    Task {
        realm: "b".into(),
        contract: "price".into(),
        target: "v2".into(),
        role: TaskRole::Adapt,
        round: 1,
        open_to: OpenTo::Owner,
        obligation: None,
        brief: TaskBrief::default(),
        base_hint: None,
        fixture: None,
    }
}

async fn raised(who: &Handle, key: String, state: IssueState) -> Typed<Problem> {
    let problem = Problem {
        key,
        state,
        text: "?".into(),
    };
    let out = who.out(problem.to_tuple(DEV).unwrap(), Default::default());
    Typed::try_from(out.await.unwrap().tuple).unwrap()
}

/// Everybody may write a problem, and must not be able to keep others from working by that.
#[tokio::test]
async fn who_can_say_that_there_is_nothing_to_do() {
    let k = kernel();
    let task = task();
    let later = Task {
        round: 2,
        ..task.clone()
    };
    let nothing = Problem::nothing_to_adapt(&task);
    assert_eq!(nothing, "price/nothing-to-adapt:b/adapt/price/v2/1");
    let tests = Problem::tests_use_what_is_gone("price", "b", "v2");
    let open = IssueState::Open;
    for (who, key, state, held, held_later) in [
        ("agent-bob", &nothing, open, true, true),
        ("agent-bob", &tests, open, true, true),
        ("merge-b", &nothing, open, true, true),
        ("merge-b", &tests, open, true, true),
        ("merge-b", &tests, IssueState::Closed, false, false),
        ("agent-eve", &nothing, open, false, false),
        // Of another realm, or for another version.
        (
            "merge-b",
            &nothing.replace("b/adapt", "bb/adapt"),
            open,
            false,
            false,
        ),
        (
            "merge-b",
            &nothing.replace("/v2/", "/v3/"),
            open,
            false,
            false,
        ),
        ("flow", &tests, open, false, false),
        ("agent-bob", &"price/x".to_owned(), open, false, false),
    ] {
        let problem = raised(&k.handle(who).unwrap(), key.clone(), state).await;
        let holds = |task: &Task| holds_back(&problem, task, "bob", None);
        assert_eq!(
            (holds(&task), holds(&later)),
            (held, held_later),
            "{who} {key}"
        );
    }
}

/// Nobody waits for the end of a problem like that, so not everybody can make one.
#[tokio::test]
async fn only_a_merge_actor_says_that_something_passes_by_itself() {
    let k = kernel();
    for (who, key, passing) in [
        ("merge-b", "price/runner-cannot-run:b", true),
        ("merge-b", "price/no-runner:b", true),
        ("agent-bob", "price/runner-cannot-run:b", false),
        ("agent-bob", "price/no-runner:b", false),
        ("flow", "price/runner-cannot-run:b", false),
        ("merge-b", "price/tests-use-what-is-gone:b/v2", false),
        ("merge-b", "runner-cannot-run:b", false),
    ] {
        let who = k.handle(who).unwrap();
        let problem = raised(&who, key.to_owned(), IssueState::Open).await;
        assert_eq!(is_passing(&problem), passing, "{key}");
    }
}

/// How often and since when, read bit by bit.
#[tokio::test]
async fn what_was_given_back_is_counted() {
    let k = kernel();
    let (flow, bob) = (k.handle("flow").unwrap(), k.handle("agent-bob").unwrap());
    let out = out_kind(&flow, DEV, &task()).await.unwrap().tuple;
    let mut returned = Returned::default();
    let lease = Duration::from_secs(60);
    for times in 1..4 {
        let claimed = bob.claim(&Task::template().into(), lease, NOW).await;
        let claimed = claimed.unwrap().unwrap();
        let reason = format!("no {times}");
        bob.release(claimed.id(), claimed.fence, &reason)
            .await
            .unwrap();
        // About something else.
        let question = Question {
            contract: "price".into(),
            locus: format!("{times}"),
            state: IssueState::Open,
            text: "?".into(),
            answer: None,
        };
        out_kind(&bob, DEV, &question).await.unwrap();
        returned
            .read::<Task>(&flow, DEV, "price", out.envelope.rev)
            .await
            .unwrap();
        let back = returned.of(out.id()).unwrap();
        assert_eq!(
            (back.times, &*back.by, &back.reason),
            (times, "agent-bob", &reason)
        );
        assert!(back.first <= back.last);
    }
    // Read at once it is the same.
    let mut again = Returned::default();
    again
        .read::<Task>(&flow, DEV, "price", out.envelope.rev)
        .await
        .unwrap();
    assert_eq!(again.of(out.id()), returned.of(out.id()));
    // What is gone will not be done any more.
    let task = Typed::<Task>::try_from(out.clone()).unwrap();
    let step = mas_core::Step::new().take(task.this());
    flow.step(&step, NOW).await.unwrap().unwrap();
    returned.read::<Task>(&flow, DEV, "price", 0).await.unwrap();
    assert_eq!(returned.of(out.id()), None);
}

#[test]
fn the_texts_say_what_to_do() {
    let base = CommitId::new("b".repeat(40)).unwrap();
    let nothing = NothingToAdapt {
        contract: "price",
        target: "v2",
        realm: "b",
        base: &base,
        provider: "a",
        provider_commit: "abc",
        tested: true,
    };
    let unknown = NothingToAdapt {
        tested: false,
        ..nothing
    };
    assert_ne!(nothing.reason(), unknown.reason());
    assert!(nothing.text().contains("pass with version v2"));
    assert!(unknown
        .text()
        .contains("there are none, or all were skipped"));
    for text in [nothing.text(), unknown.text()] {
        for part in [
            base.as_str(),
            "abc of \"a\"",
            "mas apply --withdraw",
            "with MAS_OLD_PATH=off",
            "mas_old_path_off",
            "lose this problem",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }

    let tests = TestsUseWhatIsGone {
        contract: "price",
        realm: "b",
        owner: Some("bob"),
        branch: "main",
        provider: "a",
        provider_commit: "abc",
        only_tests: true,
    };
    let code_too = TestsUseWhatIsGone {
        only_tests: false,
        ..tests
    };
    for text in [tests.text(), code_too.text()] {
        for part in ["\"bob\"", "branch main", "go get MODULE@abc", "problem"] {
            assert!(text.contains(part), "{part}: {text}");
        }
    }
    // Only there it is known that no patch will be left to make.
    assert!(tests.text().contains("--withdraw"));
    assert!(!code_too.text().contains("--withdraw"));
}
