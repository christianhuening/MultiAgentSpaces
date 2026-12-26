//! `evaluate` for the ticket roles: the tests that a patch brings, and those there were before.
//!
//! `base` is the head of the branch, `with-tests` is that with the new tests, and `with-code` has
//! the code on top.
mod common;
use std::slice;

use common::*;
use mas_trust::*;

const TESTS: &str = "with-tests";
const CODE: &str = "with-code";

/// The lines that `mas init` writes for tickets, beside one for contract changes.
fn ticket_policy() -> Policy {
    let mut p = policy();
    p.require = serde_json::from_str(
        r#"[
        {"phase": "control", "oracle": ["pre-existing"], "subject": "base", "expect": "FAILED",
         "applies_to": ["test", "code"]},
        {"phase": "green", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "min_runs": 2, "applies_to": ["code"]},
        {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "applies_to": ["code"]},
        {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED"}]"#,
    )
    .unwrap();
    p.validate().unwrap();
    p
}

fn ticket_context(role: TaskRole) -> EvaluationContext {
    EvaluationContext {
        role,
        candidate: match role {
            TaskRole::Test => TESTS.into(),
            _ => CODE.into(),
        },
        obligation: None,
        lineage: Lineage {
            contract: "acme.shop.12".into(),
            target: "1".into(),
        },
        fixture: None,
        ..context()
    }
}

/// A run for the ticket with the tests of the commit `tests`, which decides what they are.
fn run(mut e: TestExecution, tests: &str) -> TestExecution {
    e.lineage = ticket_context(TaskRole::Code).lineage;
    e.fixture = None;
    e.discharges = None;
    // The tests of `with-code` are exactly those of `with-tests`.
    let tree = if tests == "base" { "old" } else { "new" };
    e.tests.tree_digest = Digest::of_bytes(tree);
    e.kit.manifest_digest = Digest::of_bytes(format!("kit of {tree}"));
    e.tests.source_commit = Some(tests.into());
    e
}

/// The new tests at the head of the branch: `t2` fails.
fn new_tests_fail() -> TestExecution {
    run(control(), TESTS)
}

fn for_code() -> Vec<VerifiedStatement> {
    vec![
        verified("B", "base", run(control(), CODE)),
        verified("B", CODE, run(green(), CODE)),
        verified("B", CODE, run(regression_without_provider(), "base")),
    ]
}

fn regression_without_provider() -> TestExecution {
    let mut e = green();
    e.phase = Phase::Regression;
    e
}

fn judge(role: TaskRole, evidence: &[VerifiedStatement]) -> Evaluation {
    evaluate(&ticket_policy(), &ticket_context(role), evidence)
}

/// The reasons for the only statement offered to a line.
fn reasons(eval: &Evaluation, line: usize) -> Vec<Reason> {
    assert!(!eval.satisfied);
    match &eval.lines[line].outcome {
        LineOutcome::Unsatisfied { failures } => match failures.as_slice() {
            [LineFailure::Rejected { reasons, .. }] => reasons.clone(),
            other => panic!("line {line}: {other:?}"),
        },
        other => panic!("line {line}: {other:?}"),
    }
}

#[test]
fn roles_of_tickets_have_their_names_in_json() {
    let names = ["expand", "adapt", "contract", "test", "code", "answer"];
    for (role, name) in TaskRole::ALL.into_iter().zip(names) {
        assert_eq!(serde_json::to_value(role).unwrap(), name);
        assert_eq!(
            serde_json::from_value::<TaskRole>(name.into()).unwrap(),
            role
        );
        assert_eq!(
            role.is_for_ticket(),
            ["test", "code", "answer"].contains(&name)
        );
    }
}

#[test]
fn new_tests_are_taken_if_one_of_them_fails() {
    let evidence = [verified("B", "base", new_tests_fail())];
    let eval = judge(TaskRole::Test, &evidence);
    assert!(eval.satisfied, "{}", eval.explain());
    assert_eq!(eval.evidence_digests(), [evidence[0].digest().clone()]);
    let others = [1, 2, 3].map(|line| &eval.lines[line].outcome);
    assert_eq!(others, [&LineOutcome::NotApplicable; 3]);

    // One that failed counts although the run was cut short after that.
    let mut cut = new_tests_fail();
    cut.failed_tests.push(TestExecution::TIMED_OUT.into());
    cut.non_vacuity.declared = 3;
    cut.non_vacuity.executed = 3;
    assert!(judge(TaskRole::Test, &[verified("B", "base", cut)]).satisfied);
}

#[test]
fn new_tests_that_show_nothing_are_not_taken() {
    let refused = |e: TestExecution, want: &[Reason]| {
        let eval = judge(TaskRole::Test, &[verified("B", "base", e)]);
        assert_eq!(reasons(&eval, 0), want);
    };
    // What they ask for is there already.
    let mut passed = new_tests_fail();
    passed.result = TestResult::Passed;
    passed.runs = RunCounts { n: 1, passed: 1 };
    passed.passed_tests.append(&mut passed.failed_tests);
    let want = Reason::Result {
        expected: TestResult::Failed,
        actual: TestResult::Passed,
    };
    refused(passed, &[want]);

    // Nothing but the run as a whole has failed.
    let interrupted = format!("{}t2", TestExecution::INTERRUPTED);
    for failed in [
        vec![TestExecution::TIMED_OUT.to_owned()],
        vec![TestExecution::BROKEN.to_owned()],
        vec![TestExecution::EXITED.to_owned(), interrupted],
    ] {
        let mut e = new_tests_fail();
        let count = 1 + failed.len() as u32;
        (e.non_vacuity.declared, e.non_vacuity.executed) = (count, count);
        e.failed_tests = failed.clone();
        refused(e, &[Reason::NoTestFailed { failed }]);
    }

    // These are the tests that were there before, whatever has made them fail.
    let want = Reason::TestsNotFromCandidate {
        expected: TESTS.into(),
        actual: "base".into(),
    };
    refused(run(control(), "base"), &[want]);

    // A test that fails because of some provider does not say what is missing here.
    let mut e = new_tests_fail();
    e.fixture = control().fixture;
    refused(e, &[Reason::FixtureUnexpected]);

    let eval = judge(TaskRole::Test, &[]);
    assert!(!eval.satisfied && eval.blocked.is_none());
}

#[test]
fn code_is_judged_by_the_new_tests_and_by_the_old() {
    let evidence = for_code();
    let eval = judge(TaskRole::Code, &evidence);
    assert!(eval.satisfied, "{}", eval.explain());
    assert_eq!(eval.lines[3].outcome, LineOutcome::NotApplicable);
    for missing in 0..3 {
        let mut some = for_code();
        some.remove(missing);
        assert!(!judge(TaskRole::Code, &some).satisfied, "{missing}");
    }
}

/// Every way to pass off other tests than those that the policy means.
#[test]
fn code_cannot_choose_its_tests() {
    let with = |line: usize, commit: &str, e: TestExecution| {
        let mut evidence = for_code();
        evidence[line] = verified("B", commit, e);
        judge(TaskRole::Code, &evidence)
    };
    let not_new = |actual: &str| Reason::TestsNotFromCandidate {
        expected: CODE.into(),
        actual: actual.into(),
    };
    // Tests that were there before, or those of an earlier patch.
    for tests in ["base", TESTS] {
        let eval = with(0, "base", run(control(), tests));
        assert_eq!(reasons(&eval, 0), [not_new(tests)]);
        let eval = with(1, CODE, run(green(), tests));
        assert_eq!(reasons(&eval, 1), [not_new(tests)]);
    }
    // The old tests are not what the patch has made of them.
    let eval = with(2, CODE, run(regression_without_provider(), CODE));
    let want = Reason::TestsNotFromBase {
        expected: "base".into(),
        actual: CODE.into(),
    };
    assert_eq!(reasons(&eval, 2), [want]);

    // Green with a test left out, or without the one that failed.
    let mut others = run(green(), CODE);
    others.tests.tree_digest = Digest::of_bytes("fewer");
    let digest = verified("B", CODE, others.clone()).digest().clone();
    let eval = with(1, CODE, others);
    let want = Reason::GreenRanOtherTests { green: digest };
    assert_eq!(reasons(&eval, 0), [want]);
    let mut renamed = run(green(), CODE);
    renamed.passed_tests = vec!["t1".into(), "t3".into()];
    let eval = with(1, CODE, renamed);
    assert!(matches!(
        &reasons(&eval, 0)[..],
        [Reason::FailingTestsNotPassed { tests, .. }] if *tests == ["t2"]
    ));

    // A control without a failed test is paired with nothing either.
    let mut empty = run(control(), CODE);
    empty.failed_tests = vec![TestExecution::EXITED.into()];
    assert!(!with(0, "base", empty).satisfied);
    // Nor is a run of the patched code a control.
    let eval = with(0, CODE, run(control(), CODE));
    assert!(matches!(
        reasons(&eval, 0)[..],
        [Reason::SubjectCommit { .. }]
    ));
}

#[test]
fn evidence_is_for_one_job_of_one_ticket_in_one_space() {
    type Break = fn(&mut TestExecution);
    let elsewhere = |contract: &str, target: &str| Reason::LineageTarget {
        contract: contract.into(),
        target: target.into(),
    };
    let cases: [(Break, Reason); 4] = [
        (
            |e| e.lineage.contract = "acme.shop.12+2".into(),
            elsewhere("acme.shop.12+2", "1"),
        ),
        (
            |e| e.lineage.target = "2".into(),
            elsewhere("acme.shop.12", "2"),
        ),
        (
            |e| e.audience = Audience::new("space-2"),
            Reason::Audience {
                expected: SPACE.into(),
                actual: "space-2".into(),
            },
        ),
        // The branch has moved on since.
        (
            |e| e.base.commit = "older".into(),
            Reason::BaseCommit {
                expected: "base".into(),
                actual: "older".into(),
            },
        ),
    ];
    for (damage, want) in cases {
        let mut e = new_tests_fail();
        damage(&mut e);
        let eval = judge(TaskRole::Test, &[verified("B", "base", e)]);
        assert_eq!(reasons(&eval, 0), slice::from_ref(&want));

        let runs = [
            ("base", run(control(), CODE)),
            (CODE, run(green(), CODE)),
            (CODE, run(regression_without_provider(), "base")),
        ];
        for (line, (commit, mut e)) in runs.into_iter().enumerate() {
            damage(&mut e);
            let mut evidence = for_code();
            evidence[line] = verified("B", commit, e);
            let eval = judge(TaskRole::Code, &evidence);
            assert_eq!(reasons(&eval, line), slice::from_ref(&want), "line {line}");
        }
    }
}

/// An owner who has said nothing about tickets has not agreed to any.
#[test]
fn a_line_without_roles_is_not_about_tickets() {
    let mut p = policy();
    for line in &mut p.require {
        assert_eq!(line.applies_to, None);
        line.fixture_old_path = None;
    }
    p.validate().unwrap();
    for role in TaskRole::ALL {
        let eval = evaluate(&p, &ticket_context(role), &for_code());
        assert!(!eval.satisfied);
        let is_blocked = eval.blocked.is_some_and(|why| why.contains("applies"));
        assert_eq!(is_blocked, role.is_for_ticket(), "{role:?}");
        assert_eq!(p.require[0].applies(role), !role.is_for_ticket());
    }
}

#[test]
fn only_controls_for_tests_go_without_a_green_line() {
    let mut p = ticket_policy();
    p.require.remove(1);
    let why = p.validate().unwrap_err().to_string();
    assert!(why.contains("control line"), "{why}");
    p.require[0].applies_to = Some(vec![TaskRole::Test]);
    p.validate().unwrap();
}

#[test]
fn verdict_and_merge_record_carry_a_ticket() {
    let context = ticket_context(TaskRole::Code);
    let eval = judge(TaskRole::Code, &for_code());
    let signed = |envelope| verifier().verify(&envelope, Observed::default()).unwrap();
    let verdict = verdict_statement(&ticket_policy(), &context, &eval).unwrap();
    let verdict = signed(sign_statement(&verdict, &merge_b()).unwrap());
    let verdict: &Verdict = verdict.get().unwrap();
    assert!(verdict.satisfied && verdict.obligation.is_none());

    let record = merge_record_statement(&context, "refs/heads/main").unwrap();
    let record = signed(sign_statement(&record, &merge_b()).unwrap());
    let record: &MergeRecord = record.get().unwrap();
    assert_eq!(
        (record.role, &record.lineage),
        (TaskRole::Code, &context.lineage)
    );
    assert_eq!(
        (record.base.as_str(), record.candidate.as_str()),
        ("base", CODE)
    );
}
