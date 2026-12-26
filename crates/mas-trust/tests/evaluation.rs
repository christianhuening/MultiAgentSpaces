//! `evaluate`: which evidence satisfies a policy, and the reasons when it does not.
mod common;
use common::*;
use mas_trust::*;

fn complete() -> Vec<VerifiedStatement> {
    vec![
        verified("B", "base", control()),
        verified("B", "cand", green()),
        verified("B", "cand", regression()),
    ]
}

fn failures(eval: &Evaluation, line: usize) -> &[LineFailure] {
    match &eval.lines[line].outcome {
        LineOutcome::Unsatisfied { failures } => failures,
        other => panic!("line {line}: {other:?}"),
    }
}

/// The reasons for the only statement offered to a line.
fn reasons(eval: &Evaluation, line: usize) -> Vec<Reason> {
    match failures(eval, line) {
        [LineFailure::Rejected { reasons, .. }] => reasons.clone(),
        other => panic!("line {line}: {other:?}"),
    }
}

#[test]
fn complete_evidence_satisfies_the_policy() {
    let mut evidence = complete();
    let eval = evaluate(&policy(), &context(), &evidence);
    assert!(eval.satisfied, "{}", eval.explain());
    for (line, statement) in eval.lines.iter().zip(&evidence) {
        assert_eq!(
            line.outcome,
            LineOutcome::Satisfied {
                statements: vec![statement.digest().clone()]
            }
        );
    }
    // Input order does not matter, nor do unrelated or unsuitable extra statements.
    evidence.reverse();
    assert_eq!(evaluate(&policy(), &context(), &evidence), eval);
    let mut bad = green();
    bad.audience.space_id = "x".into();
    evidence.push(verified("B", "cand", bad));
    evidence.push(
        verifier()
            .verify(&sign(delegation(), &owner_b()), Observed::default())
            .unwrap(),
    );
    assert_eq!(evaluate(&policy(), &context(), &evidence), eval);
}

#[test]
fn missing_evidence_is_named_per_line() {
    for missing in 0..3 {
        let mut evidence = complete();
        evidence.remove(missing);
        let eval = evaluate(&policy(), &context(), &evidence);
        assert!(!eval.satisfied);
        for line in 0..3 {
            if line == missing {
                assert_eq!(
                    failures(&eval, line),
                    [LineFailure::NoEvidence { consumer: None }]
                );
            } else {
                assert!(matches!(
                    eval.lines[line].outcome,
                    LineOutcome::Satisfied { .. }
                ));
            }
        }
    }
}

/// For every line, evidence broken in one way must fail that line, and only that line,
/// for exactly that reason.
#[test]
fn each_line_fails_for_each_reason() {
    type Break = fn(&mut TestExecution);
    type Make = fn() -> TestExecution;
    let cases: Vec<(&str, Break, Reason)> = vec![
        (
            "audience",
            |e| e.audience.space_id = "space-2".into(),
            Reason::Audience {
                expected: SPACE.into(),
                actual: "space-2".into(),
            },
        ),
        (
            "target",
            |e| e.lineage.target = "d2".into(),
            Reason::LineageTarget {
                contract: "orders".into(),
                target: "d2".into(),
            },
        ),
        (
            "contract",
            |e| e.lineage.contract = "billing".into(),
            Reason::LineageTarget {
                contract: "billing".into(),
                target: "d1".into(),
            },
        ),
        (
            "obligation",
            |e| e.discharges.as_mut().unwrap().obligation = "ob-2".into(),
            Reason::Obligation {
                actual: "ob-2".into(),
            },
        ),
        (
            "no obligation",
            |e| e.discharges = None,
            Reason::ObligationMissing {
                expected: "ob-1".into(),
            },
        ),
        (
            "base",
            |e| e.base.commit = "older".into(),
            Reason::BaseCommit {
                expected: "base".into(),
                actual: "older".into(),
            },
        ),
        (
            "tests from the candidate",
            |e| e.tests.source_commit = Some("cand".into()),
            Reason::TestsNotFromBase {
                expected: "base".into(),
                actual: "cand".into(),
            },
        ),
        ("no fixture", |e| e.fixture = None, Reason::FixtureMissing),
        (
            "fixture commit",
            |e| e.fixture.as_mut().unwrap().commit = "fork".into(),
            Reason::FixtureCommit {
                expected: FixtureRef {
                    realm: "A".into(),
                    commit: "prov".into(),
                },
                actual: FixtureRef {
                    realm: "A".into(),
                    commit: "fork".into(),
                },
            },
        ),
        (
            "oracle class",
            |e| {
                e.kit.oracle = OracleClass::Provider;
                e.tests.source_commit = None;
            },
            Reason::OracleNotAccepted {
                actual: OracleClass::Provider,
            },
        ),
        (
            "kit author",
            |e| e.kit.author = "bob".into(),
            Reason::KitAuthorIsPatchAuthor {
                author: "bob".into(),
            },
        ),
        (
            "unlisted test",
            |e| {
                e.passed_tests.remove(0);
            },
            Reason::TestIdsDisagree {
                listed: 1,
                entries: 1,
                executed: 2,
            },
        ),
        (
            "test listed twice",
            |e| {
                let again = e.passed_tests[0].clone();
                e.passed_tests.push(again);
            },
            Reason::TestIdsDisagree {
                listed: 2,
                entries: 3,
                executed: 2,
            },
        ),
        (
            "skipped",
            |e| e.non_vacuity.skipped = 1,
            Reason::TooManySkipped {
                allowed: 0,
                actual: 1,
            },
        ),
        (
            "declared",
            |e| e.non_vacuity.declared = 3,
            Reason::DeclaredNotExecuted {
                declared: 3,
                executed: 2,
            },
        ),
    ];
    let lines: [(Make, &str); 3] = [(control, "base"), (green, "cand"), (regression, "cand")];

    for (index, (make, commit)) in lines.iter().enumerate() {
        let check = |name: &str, realm: &str, commit: &str, e: TestExecution, want: Reason| {
            let mut evidence = complete();
            evidence[index] = verified(realm, commit, e);
            let eval = evaluate(&policy(), &context(), &evidence);
            assert!(!eval.satisfied, "line {index}: {name}");
            assert_eq!(reasons(&eval, index), vec![want.clone()], "{index}: {name}");
            assert!(eval.explain().contains(&want.to_string()));
            // The same without the lines in which nothing is missing.
            let missing = eval.explain_missing();
            assert!(missing.contains(&want.to_string()), "{missing}");
            assert!(eval.explain().contains("satisfied by"));
            assert!(!missing.contains("satisfied by"), "{missing}");
            for other in (0..3).filter(|o| *o != index) {
                assert!(matches!(
                    eval.lines[other].outcome,
                    LineOutcome::Satisfied { .. }
                ));
            }
        };
        for (name, damage, want) in &cases {
            let mut e = make();
            damage(&mut e);
            check(name, "B", commit, e, want.clone());
        }

        // Reasons whose content depends on the line.
        check(
            "commit",
            "B",
            "other",
            make(),
            Reason::SubjectCommit {
                expected: commit.to_string(),
                actual: "other".into(),
            },
        );
        check(
            "realm",
            "C",
            commit,
            make(),
            Reason::SubjectRealm {
                expected: "B".into(),
                actual: "C".into(),
            },
        );
        let mut e = make();
        let f = e.fixture.as_mut().unwrap();
        let expected = f.old_path;
        let actual = if expected == OnOff::On {
            OnOff::Off
        } else {
            OnOff::On
        };
        f.old_path = actual;
        check(
            "old path",
            "B",
            commit,
            e,
            Reason::FixtureOldPath { expected, actual },
        );

        // The opposite result, consistently reported.
        let mut e = make();
        let expected = e.result;
        let actual = if expected == TestResult::Passed {
            e.runs.passed = 0;
            e.failed_tests = e.passed_tests.split_off(1);
            TestResult::Failed
        } else {
            e.runs.passed = e.runs.n;
            e.passed_tests.append(&mut e.failed_tests);
            TestResult::Passed
        };
        e.result = actual;
        check(
            "result",
            "B",
            commit,
            e,
            Reason::Result { expected, actual },
        );

        // A flaky run is neither a pass nor a fail.
        let mut e = make();
        e.runs = RunCounts { n: 4, passed: 3 };
        let result = e.result;
        check(
            "flaky",
            "B",
            commit,
            e,
            Reason::InconsistentResult { result },
        );
    }
}

#[test]
fn min_runs_is_enforced() {
    let mut evidence = complete();
    let mut e = green();
    e.runs = RunCounts { n: 1, passed: 1 };
    evidence[1] = verified("B", "cand", e);
    let eval = evaluate(&policy(), &context(), &evidence);
    assert_eq!(
        reasons(&eval, 1),
        [Reason::TooFewRuns {
            required: 2,
            actual: 1
        }]
    );
}

#[test]
fn a_failure_without_a_failing_test_is_no_control() {
    let mut e = control();
    e.passed_tests.append(&mut e.failed_tests);
    let mut evidence = complete();
    evidence[0] = verified("B", "base", e);
    let eval = evaluate(&policy(), &context(), &evidence);
    assert_eq!(
        reasons(&eval, 0),
        [Reason::InconsistentResult {
            result: TestResult::Failed
        }]
    );
}

#[test]
fn self_authored_oracle_is_excluded_even_if_a_line_lists_it() {
    let mut p = policy();
    p.require[1].oracle.push(OracleClass::SelfAuthored);
    p.independence.kit_author_ne_patch_author = false;
    let mut e = green();
    e.kit.oracle = OracleClass::SelfAuthored;
    e.tests.source_commit = None;
    e.kit.author = "bob".into();
    let mut evidence = complete();
    evidence[1] = verified("B", "cand", e);
    let eval = evaluate(&p, &context(), &evidence);
    assert_eq!(
        reasons(&eval, 1),
        [Reason::OracleExcluded {
            actual: OracleClass::SelfAuthored
        }]
    );
    // The owner can decide otherwise.
    p.independence.exclude_oracles.clear();
    assert!(evaluate(&p, &context(), &evidence).satisfied);
}

#[test]
fn all_reasons_are_reported_together() {
    let mut e = green();
    e.audience.space_id = "x".into();
    e.lineage.target = "d9".into();
    let eval = evaluate(&policy(), &context(), &[verified("B", "nope", e)]);
    assert_eq!(reasons(&eval, 1).len(), 3);
}

#[test]
fn relaxed_non_vacuity_still_needs_one_executed_test() {
    let mut p = policy();
    p.non_vacuity = NonVacuity {
        max_skipped: 5,
        require_declared_equals_executed: false,
    };
    let with = |executed, skipped| {
        let mut e = green();
        e.non_vacuity = NonVacuityCounts {
            declared: 2,
            executed,
            skipped,
        };
        // Leaves t2, the test that failed in the control run.
        e.passed_tests.drain(..2 - executed as usize);
        let mut evidence = complete();
        evidence[1] = verified("B", "cand", e);
        evaluate(&p, &context(), &evidence)
    };
    assert!(with(1, 1).satisfied);
    assert_eq!(reasons(&with(0, 2), 1), [Reason::NothingExecuted]);
}

#[test]
fn signer_roles_and_threshold() {
    let mut p = policy();
    p.require.truncate(1);
    // On its own, so without expecting a failure that a green line would have to answer.
    p.require[0].phase = Phase::Regression;
    p.require[0].expect = TestResult::Passed;
    let control = || {
        let mut e = regression();
        e.fixture.as_mut().unwrap().old_path = OnOff::Off;
        e
    };
    p.signers.roles = vec![Role::Owner];
    let one = [verified("B", "base", control())];
    let eval = evaluate(&p, &context(), &one);
    assert_eq!(reasons(&eval, 0), [Reason::SignerRole]);

    p.signers = SignerRule {
        threshold: 2,
        roles: vec![Role::Runner],
    };
    let short = |present| {
        [LineFailure::SignerThreshold {
            consumer: None,
            required: 2,
            present,
        }]
    };
    let eval = evaluate(&p, &context(), &one);
    assert_eq!(failures(&eval, 0), short(1));

    let by = |keys: &[KeyPair], identity: &str| {
        let mut e = control();
        e.runner.identity = identity.into();
        let mut env = run_envelope("B", "base", e, &keys[0]);
        for k in &keys[1..] {
            env.add_signature(k).unwrap();
        }
        verifier().verify(&env, Observed::default()).unwrap()
    };
    // Two keys of the same runner are one signer.
    let same = [by(&[runner(), runner_spare()], "runner-1")];
    assert_eq!(
        failures(&evaluate(&p, &context(), &same), 0),
        short(1),
        "one identity with two keys"
    );
    // Two runners on one statement, or on two statements about the same kit.
    let co_signed = [by(&[runner(), runner2()], "runner-1")];
    assert!(evaluate(&p, &context(), &co_signed).satisfied);
    let separate = [by(&[runner()], "runner-1"), by(&[runner2()], "runner-2")];
    let eval = evaluate(&p, &context(), &separate);
    assert!(eval.satisfied);
    assert_eq!(eval.evidence_digests().len(), 2);
    // Different kits do not add up.
    let mut e = control();
    e.kit.manifest_digest = Digest::of_bytes("another kit");
    e.runner.identity = "runner-2".into();
    let env = run_envelope("B", "base", e, &runner2());
    let other = verifier().verify(&env, Observed::default()).unwrap();
    let eval = evaluate(&p, &context(), &[one[0].clone(), other]);
    assert_eq!(failures(&eval, 0), short(1));
    // Nor do different test trees under the same manifest.
    let mut e = control();
    e.tests.tree_digest = Digest::of_bytes("other tests");
    e.runner.identity = "runner-2".into();
    let env = run_envelope("B", "base", e, &runner2());
    let other = verifier().verify(&env, Observed::default()).unwrap();
    let eval = evaluate(&p, &context(), &[one[0].clone(), other]);
    assert_eq!(failures(&eval, 0), short(1));
}

fn provider_policy() -> Policy {
    serde_json::from_str(
        r#"{"audience": {"space_id": "space-1"}, "realm": "A", "version": 1, "require": [
            {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate", "expect": "PASSED"},
            {"phase": "provider-verify", "oracle": ["pre-existing"], "subject": "candidate",
             "fixture_old_path": "off", "expect": "PASSED", "applies_to": ["contract"]}
        ]}"#,
    )
    .unwrap()
}

#[test]
fn provider_verify_needs_every_consumer_against_the_candidate() {
    let consumer = |realm: &str| ConsumerRef {
        realm: realm.into(),
        commit: format!("{realm}-merged"),
    };
    let mut c = context();
    c.realm = "A".into();
    c.patch_author = "alice".into();
    c.role = TaskRole::Contract;
    c.obligation = None;
    c.fixture = None;
    c.consumers = vec![consumer("B"), consumer("C")];

    let mut own = regression();
    own.fixture = None;
    own.discharges = None;
    let own = verified("A", "cand", own);
    let run = |realm: &str, provider_commit: &str| {
        let mut e = green();
        e.phase = Phase::ProviderVerify;
        e.base.commit = "consumer-base".into();
        e.tests.source_commit = Some(format!("{realm}-merged"));
        e.discharges = None;
        e.fixture = Some(FixtureRun {
            realm: "A".into(),
            commit: provider_commit.into(),
            old_path: OnOff::Off,
        });
        e
    };
    let run = |realm: &str, provider_commit: &str| {
        verified(
            realm,
            &format!("{realm}-merged"),
            run(realm, provider_commit),
        )
    };
    let p = provider_policy();

    let all = [own.clone(), run("B", "cand"), run("C", "cand")];
    let eval = evaluate(&p, &c, &all);
    assert!(eval.satisfied, "{}", eval.explain());
    assert_eq!(eval.evidence_digests().len(), 3);

    // C verified against another provider commit.
    let eval = evaluate(&p, &c, &[own.clone(), run("B", "cand"), run("C", "old")]);
    assert!(!eval.satisfied);
    assert!(failures(&eval, 1).iter().any(|f| matches!(f,
        LineFailure::Rejected { consumer: Some(c), reasons, .. }
            if c.realm == "C" && matches!(reasons[..], [Reason::FixtureCommit { .. }]))));
    assert!(eval.explain().contains("consumer C at C-merged"));

    // No consumer named: refused, not vacuously true.
    let mut none = c.clone();
    none.consumers.clear();
    let eval = evaluate(&p, &none, &all);
    assert_eq!(failures(&eval, 1), [LineFailure::NoConsumers]);

    // The expand patch does not need it.
    c.role = TaskRole::Expand;
    let eval = evaluate(&p, &c, &[own]);
    assert!(eval.satisfied);
    assert_eq!(eval.lines[1].outcome, LineOutcome::NotApplicable);
}

#[test]
fn unusable_policies_fail_closed() {
    let blocked = |p: &Policy| {
        let eval = evaluate(p, &context(), &complete());
        assert!(!eval.satisfied);
        eval.blocked.expect("blocked")
    };
    let mut p = policy();
    p.require.clear();
    assert!(blocked(&p).contains("no evidence is required"));
    let mut p = policy();
    p.signers.threshold = 0;
    assert!(blocked(&p).contains("threshold"));
    let mut p = policy();
    p.realm = "C".into();
    assert!(blocked(&p).contains("realm"));
    let mut p = policy();
    p.audience = Audience::new("space-2");
    assert_eq!(
        blocked(&p),
        "policy is for space \"space-2\", this is space \"space-1\""
    );
    let mut p = policy();
    for l in &mut p.require {
        l.applies_to = Some(vec![TaskRole::Expand]);
    }
    assert!(blocked(&p).contains("applies"));
}

#[test]
fn policy_json_is_strict_and_defaults_are_strict() {
    let minimal: Policy = serde_json::from_str(
        r#"{"audience":{"space_id":"space-1"},"realm":"B","version":1,"require":[
            {"phase":"green","oracle":["pre-existing"],"subject":"candidate","expect":"PASSED"}]}"#,
    )
    .unwrap();
    assert_eq!(minimal.signers, policy().signers);
    assert_eq!(minimal.non_vacuity, policy().non_vacuity);
    assert_eq!(minimal.independence, policy().independence);
    assert_eq!(minimal.require[0].min_runs, 1);

    let json = serde_json::to_value(policy()).unwrap();
    assert_eq!(
        serde_json::from_value::<Policy>(json.clone()).unwrap(),
        policy()
    );
    let mut typo = json.clone();
    typo["forbid_path"] = serde_json::json!([]);
    assert!(serde_json::from_value::<Policy>(typo).is_err());
    let mut approval = json.clone();
    approval["human_approval"] = "owner".into();
    assert!(serde_json::from_value::<Policy>(approval).is_err());
    let mut anywhere = json;
    anywhere.as_object_mut().unwrap().remove("audience");
    assert!(serde_json::from_value::<Policy>(anywhere).is_err());
}

#[test]
fn bundle_digest_is_over_the_sorted_set() {
    let (a, b) = (Digest::of_bytes("a"), Digest::of_bytes("b"));
    let want = {
        let mut v = [a.clone(), b.clone()];
        v.sort();
        Digest::of_json(&v).unwrap()
    };
    assert_eq!(bundle_digest(&[a.clone(), b.clone()]), want);
    assert_eq!(bundle_digest(&[b.clone(), a.clone(), b.clone()]), want);
    assert_ne!(bundle_digest(&[a]), want);
}

#[test]
fn verdict_binds_policy_candidate_and_evidence() {
    let (p, c, evidence) = (policy(), context(), complete());
    let eval = evaluate(&p, &c, &evidence);
    let v = verdict_statement(&p, &c, &eval).unwrap().predicate;
    assert!(v.satisfied);
    assert_eq!(v.candidate, "cand");
    assert_eq!(v.obligation.as_deref(), Some("ob-1"));
    assert_eq!(v.policy_digest, p.digest().unwrap());
    let digests: Vec<_> = evidence.iter().map(|e| e.digest().clone()).collect();
    assert_eq!(v.bundle_digest, bundle_digest(&digests));
    let eval = evaluate(&p, &c, &evidence[..2]);
    assert!(
        !verdict_statement(&p, &c, &eval)
            .unwrap()
            .predicate
            .satisfied
    );
}

/// Evaluates the section 4.4 policy with the control and green runs replaced.
fn with_control_and_green(controls: Vec<TestExecution>, greens: Vec<TestExecution>) -> Evaluation {
    let mut evidence = vec![verified("B", "cand", regression())];
    evidence.extend(controls.into_iter().map(|e| verified("B", "base", e)));
    evidence.extend(greens.into_iter().map(|e| verified("B", "cand", e)));
    evaluate(&policy(), &context(), &evidence)
}

#[test]
fn green_must_run_the_kit_that_failed_in_control() {
    for change in [
        (|e| e.kit.manifest_digest = Digest::of_bytes("trivial")) as fn(&mut TestExecution),
        |e| e.tests.tree_digest = Digest::of_bytes("trivial"),
    ] {
        let mut other = green();
        change(&mut other);
        let digest = verified("B", "cand", other.clone()).digest().clone();
        let eval = with_control_and_green(vec![control()], vec![other.clone()]);
        assert!(!eval.satisfied);
        assert_eq!(
            reasons(&eval, 0),
            [Reason::GreenRanOtherTests { green: digest }]
        );
        assert!(eval.explain().contains("another kit"));

        // Order and unrelated runs do not matter as long as one pair belongs together.
        let mut other_control = control();
        change(&mut other_control);
        for greens in [vec![green(), other.clone()], vec![other.clone(), green()]] {
            let eval = with_control_and_green(vec![control()], greens);
            assert!(eval.satisfied, "{}", eval.explain());
            // The decision relies on the pair, not on the unrelated green run.
            let used = eval.evidence_digests();
            assert!(used.contains(verified("B", "cand", green()).digest()));
            assert_eq!(used.len(), 3);
        }
        let eval = with_control_and_green(vec![control(), other_control], vec![other]);
        assert!(eval.satisfied, "{}", eval.explain());
    }
}

#[test]
fn green_must_pass_the_tests_that_failed_in_control() {
    let mut e = green();
    e.passed_tests = vec!["t1".into()];
    e.non_vacuity.declared = 1;
    e.non_vacuity.executed = 1;
    let digest = verified("B", "cand", e.clone()).digest().clone();
    let eval = with_control_and_green(vec![control()], vec![e.clone()]);
    assert!(!eval.satisfied);
    assert_eq!(
        reasons(&eval, 0),
        [Reason::FailingTestsNotPassed {
            green: digest,
            tests: vec!["t2".into()]
        }]
    );
    assert!(with_control_and_green(vec![control()], vec![e, green()]).satisfied);
}

/// What did not compile before the change either proves nothing, whatever a policy tolerates.
#[test]
fn a_realm_that_was_broken_anyway_is_no_control() {
    let mut p = policy();
    p.non_vacuity.require_declared_equals_executed = false;
    let mut broken = control();
    broken.failed_tests.push(TestExecution::BROKEN.into());
    broken.non_vacuity.executed += 1;
    assert!(broken.was_broken() && !broken.was_cut_short());
    let evidence = [
        verified("B", "base", broken.clone()),
        verified("B", "cand", green()),
        verified("B", "cand", regression()),
    ];
    let eval = evaluate(&p, &context(), &evidence);
    assert!(!eval.satisfied);
    assert_eq!(
        reasons(&eval, 0),
        [Reason::FailingTestsNotPassed {
            green: evidence[1].digest().clone(),
            tests: vec![TestExecution::BROKEN.into()]
        }]
    );

    // Nor is there any use in asking again, even if it was cut short as well.
    assert!(!broken.leaves_open(TestResult::Failed));
    broken.failed_tests.push(TestExecution::TIMED_OUT.into());
    assert!(!broken.leaves_open(TestResult::Failed) && !broken.leaves_open(TestResult::Passed));
}

/// The runner says of a control why its tests did not compile. A patch can mend that all the
/// same, for example by returning another type, and then no run has such a test to pass.
#[test]
fn why_tests_did_not_compile_is_not_a_test_to_pass() {
    let mut because = control();
    let why = TestExecution::TESTS_USE_WHAT_IS_GONE.to_owned();
    because.failed_tests.push(why.clone());
    because.non_vacuity.declared += 1;
    because.non_vacuity.executed += 1;
    let eval = with_control_and_green(vec![because.clone()], vec![green()]);
    assert!(eval.satisfied, "{}", eval.explain());

    // By itself it shows nothing.
    because.failed_tests = vec![why.clone()];
    let eval = with_control_and_green(vec![because.clone()], vec![green()]);
    assert!(!eval.satisfied);
    // Nor does it make up for what else was wrong.
    for other in [TestExecution::BROKEN, TestExecution::TIMED_OUT] {
        because.failed_tests = vec![why.clone(), other.into()];
        assert!(!with_control_and_green(vec![because.clone()], vec![green()]).satisfied);
    }
    // And a green run that has failed it has failed.
    let mut bad = green();
    bad.failed_tests.push(why);
    bad.result = TestResult::Failed;
    bad.runs.passed = 0;
    assert!(!with_control_and_green(vec![control()], vec![bad]).satisfied);
}

/// The runner may check more than the kit has, where only the change is judged.
#[test]
fn a_green_run_may_have_a_test_that_the_control_did_not() {
    let mut more = green();
    more.passed_tests.push("builds by itself".into());
    more.non_vacuity.declared += 1;
    more.non_vacuity.executed += 1;
    let eval = with_control_and_green(vec![control()], vec![more.clone()]);
    assert!(eval.satisfied, "{}", eval.explain());

    more.failed_tests.push(more.passed_tests.pop().unwrap());
    more.result = TestResult::Failed;
    more.runs.passed = 0;
    assert!(!with_control_and_green(vec![control()], vec![more]).satisfied);
}

/// With a threshold above one, every run that counts must take part in the proof.
#[test]
fn control_and_green_are_paired_for_every_counted_signer() {
    let mut p = policy();
    p.require.truncate(2);
    p.signers.threshold = 2;
    let second = |commit: &str, mut e: TestExecution| {
        e.runner.identity = "runner-2".into();
        let env = run_envelope("B", commit, e, &runner2());
        verifier().verify(&env, Observed::default()).unwrap()
    };
    let mut evidence = vec![
        verified("B", "base", control()),
        second("base", control()),
        verified("B", "cand", green()),
        second("cand", green()),
    ];
    let eval = evaluate(&p, &context(), &evidence);
    assert!(eval.satisfied, "{}", eval.explain());
    assert_eq!(eval.evidence_digests().len(), 4);

    let mut short = green();
    short.passed_tests = vec!["t1".into()];
    short.non_vacuity.declared = 1;
    short.non_vacuity.executed = 1;
    evidence[3] = second("cand", short);
    assert!(!evaluate(&p, &context(), &evidence).satisfied);
}

/// Two control lines may be answered by two green lines about different kits.
#[test]
fn every_control_line_needs_its_own_answer() {
    let mut p = policy();
    p.require.truncate(2);
    for i in 0..2 {
        let mut line = p.require[i].clone();
        line.oracle = vec![OracleClass::Provider];
        p.require.push(line);
    }
    let provider = |mut e: TestExecution| {
        e.kit.oracle = OracleClass::Provider;
        e.tests.source_commit = None;
        e.kit.author = "alice".into();
        e.kit.manifest_digest = Digest::of_bytes("provider kit");
        e.tests.tree_digest = Digest::of_bytes("provider tests");
        e
    };
    let mut evidence = vec![
        verified("B", "base", control()),
        verified("B", "cand", green()),
        verified("B", "base", provider(control())),
        verified("B", "cand", provider(green())),
    ];
    let eval = evaluate(&p, &context(), &evidence);
    assert!(eval.satisfied, "{}", eval.explain());

    let mut e = provider(green());
    e.kit.manifest_digest = Digest::of_bytes("third kit");
    evidence[3] = verified("B", "cand", e);
    let eval = evaluate(&p, &context(), &evidence);
    assert!(!eval.satisfied);
    assert!(matches!(
        eval.lines[0].outcome,
        LineOutcome::Satisfied { .. }
    ));
    assert!(matches!(
        eval.lines[2].outcome,
        LineOutcome::Unsatisfied { .. }
    ));
}

#[test]
fn an_unpinned_fixture_is_refused_where_the_line_needs_one() {
    let mut c = context();
    c.fixture = None;
    let mut fork = green();
    fork.fixture = Some(FixtureRun {
        realm: "evil".into(),
        commit: "fork".into(),
        old_path: OnOff::Off,
    });
    let mut evidence = complete();
    evidence[1] = verified("B", "cand", fork);
    let eval = evaluate(&policy(), &c, &evidence);
    assert!(!eval.satisfied);
    for line in 0..3 {
        assert_eq!(reasons(&eval, line), [Reason::FixtureUnpinned]);
    }
    // Lines that ask for no fixture do not need the context to name one.
    let mut p = policy();
    for l in &mut p.require {
        l.fixture_old_path = None;
    }
    assert!(evaluate(&p, &c, &complete()).satisfied);
}

#[test]
fn an_unknown_patch_author_blocks() {
    let mut c = context();
    c.patch_author.clear();
    let eval = evaluate(&policy(), &c, &complete());
    assert!(!eval.satisfied);
    assert!(eval.blocked.unwrap().contains("author"));
}

#[test]
fn evidence_for_an_obligation_serves_a_context_without_one() {
    let mut c = context();
    c.obligation = None;
    assert!(evaluate(&policy(), &c, &complete()).satisfied);
}

#[test]
fn provider_verify_binds_consumer_commit_tests_and_fixture() {
    let mut c = context();
    c.realm = "A".into();
    c.patch_author = "alice".into();
    c.role = TaskRole::Contract;
    c.obligation = None;
    c.fixture = None;
    c.consumers = vec![ConsumerRef {
        realm: "B".into(),
        commit: "merged".into(),
    }];
    let mut p = provider_policy();
    p.require.remove(0);
    // Also when the line itself does not mention the fixture.
    p.require[0].fixture_old_path = None;

    let judge = |commit: &str, change: fn(&mut TestExecution)| {
        let mut e = green();
        e.phase = Phase::ProviderVerify;
        e.discharges = None;
        e.base.commit = "older".into();
        e.tests.source_commit = Some("merged".into());
        e.fixture = Some(FixtureRun {
            realm: "A".into(),
            commit: "cand".into(),
            old_path: OnOff::Off,
        });
        change(&mut e);
        evaluate(&p, &c, &[verified("B", commit, e)])
    };
    assert!(judge("merged", |_| {}).satisfied);
    assert_eq!(
        reasons(&judge("unmerged", |_| {}), 0),
        [Reason::SubjectCommit {
            expected: "merged".into(),
            actual: "unmerged".into()
        }]
    );
    assert_eq!(
        reasons(&judge("merged", |e| e.fixture = None), 0),
        [Reason::FixtureMissing]
    );
    let fixture = |realm: &str| FixtureRef {
        realm: realm.into(),
        commit: "cand".into(),
    };
    assert_eq!(
        reasons(
            &judge("merged", |e| e.fixture.as_mut().unwrap().realm = "X".into()),
            0
        ),
        [Reason::FixtureCommit {
            expected: fixture("A"),
            actual: fixture("X")
        }]
    );
    assert_eq!(
        reasons(
            &judge("merged", |e| e.tests.source_commit = Some("junk".into())),
            0
        ),
        [Reason::TestsNotFromConsumer {
            expected: "merged".into(),
            actual: "junk".into()
        }]
    );
}

/// A run of the provider kit called `name`, written by the provider's owner.
fn of_kit(name: &str, mut e: TestExecution) -> TestExecution {
    e.kit.oracle = OracleClass::Provider;
    e.tests.source_commit = None;
    e.kit.author = "alice".into();
    e.kit.manifest_digest = Digest::of_bytes(name);
    e.tests.tree_digest = Digest::of_bytes(format!("{name} tests"));
    e
}

/// `line` of the section 4.4 policy, but pinned to the provider kit called `name`.
fn pinned(line: usize, name: &str) -> RequireLine {
    let mut l = policy().require[line].clone();
    l.oracle = vec![OracleClass::Provider];
    l.kit = Some(Digest::of_bytes(name));
    l
}

fn is_satisfied(line: &LineResult) -> bool {
    matches!(line.outcome, LineOutcome::Satisfied { .. })
}

#[test]
fn a_pinned_policy_line_accepts_only_that_kit() {
    let mut p = policy();
    p.require[2].kit = Some(Digest::of_bytes("kit"));
    p.validate().unwrap();
    assert!(evaluate(&p, &context(), &complete()).satisfied);

    p.require[2].kit = Some(Digest::of_bytes("another kit"));
    let eval = evaluate(&p, &context(), &complete());
    assert!(!eval.satisfied);
    let want = Reason::KitNotPinned {
        expected: Digest::of_bytes("another kit"),
        actual: Digest::of_bytes("kit"),
    };
    assert_eq!(reasons(&eval, 2), [want]);
    assert!(eval.explain().contains("pinned to"));

    // The pin travels in JSON, and lines without one read and digest as before.
    let json = serde_json::to_value(&p).unwrap();
    assert_eq!(
        json["require"][2]["kit"],
        Digest::of_bytes("another kit").as_str()
    );
    assert!(json["require"][0].get("kit").is_none());
    assert_eq!(serde_json::from_value::<Policy>(json).unwrap(), p);
}

#[test]
fn provider_kits_do_not_satisfy_each_others_pinned_lines() {
    let extra = [pinned(2, "old shape"), pinned(2, "new shape")];
    let old = verified("B", "cand", of_kit("old shape", regression()));
    let new = verified("B", "cand", of_kit("new shape", regression()));

    let mut evidence = complete();
    evidence.push(old.clone());
    let eval = evaluate_with(&policy(), &extra, &context(), &evidence);
    assert!(!eval.satisfied);
    assert!(is_satisfied(&eval.extra_lines[0]));
    assert!(!is_satisfied(&eval.extra_lines[1]));
    assert!(eval.explain().contains("[extra 1] Regression: not"));

    // Unpinned, the one run would have done for both.
    let unpinned = extra.clone().map(|l| RequireLine { kit: None, ..l });
    assert!(evaluate_with(&policy(), &unpinned, &context(), &evidence).satisfied);

    evidence.push(new.clone());
    let eval = evaluate_with(&policy(), &extra, &context(), &evidence);
    assert!(eval.satisfied, "{}", eval.explain());
    for (line, statement) in eval.extra_lines.iter().zip([old, new]) {
        let statements = vec![statement.digest().clone()];
        assert_eq!(line.outcome, LineOutcome::Satisfied { statements });
    }
    assert_eq!(eval.evidence_digests().len(), 5);
}

#[test]
fn extra_lines_only_ever_add_demands() {
    let (p, c) = (policy(), context());
    let met = pinned(2, "k");
    let unmet = pinned(2, "missing");
    let mut evidence = complete();
    evidence.push(verified("B", "cand", of_kit("k", regression())));

    let alone = evaluate(&p, &c, &evidence);
    assert!(alone.satisfied && alone.extra_lines.is_empty());
    assert_eq!(evaluate_with(&p, &[], &c, &evidence), alone);
    assert!(evaluate_with(&p, std::slice::from_ref(&met), &c, &evidence).satisfied);
    let eval = evaluate_with(&p, &[met.clone(), unmet], &c, &evidence);
    assert!(!eval.satisfied);
    assert_eq!(eval.lines, alone.lines);

    // Whatever the policy lacks, satisfied extra lines do not make up for it.
    for missing in 0..3 {
        let mut evidence = evidence.clone();
        evidence.remove(missing);
        let eval = evaluate_with(&p, std::slice::from_ref(&met), &c, &evidence);
        assert!(!eval.satisfied);
        assert!(is_satisfied(&eval.extra_lines[0]));
        assert_eq!(eval.lines, evaluate(&p, &c, &evidence).lines);
    }
    let mut elsewhere = p.clone();
    for l in &mut elsewhere.require {
        l.applies_to = Some(vec![TaskRole::Contract]);
    }
    let eval = evaluate_with(&elsewhere, &[met], &c, &evidence);
    assert!(!eval.satisfied && is_satisfied(&eval.extra_lines[0]));
    assert!(eval.blocked.unwrap().contains("applies"));
}

/// The policy's control run fails a provider kit that its own green line wants to see pass
/// more often; an extra green line for that kit must not supply the missing answer.
#[test]
fn an_extra_green_line_does_not_answer_a_policy_control_line() {
    let mut p = policy();
    p.require[0].oracle = vec![OracleClass::Provider];
    p.require[1].oracle.push(OracleClass::Provider);
    p.require[1].min_runs = 3;
    let mut evidence = complete();
    evidence[0] = verified("B", "base", of_kit("k", control()));
    let mut thrice = green();
    thrice.runs = RunCounts { n: 3, passed: 3 };
    evidence[1] = verified("B", "cand", thrice);
    evidence.push(verified("B", "cand", of_kit("k", green())));
    assert!(!evaluate(&p, &context(), &evidence).satisfied);
    let eval = evaluate_with(&p, &[pinned(1, "k")], &context(), &evidence);
    assert!(is_satisfied(&eval.extra_lines[0]) && is_satisfied(&eval.lines[1]));
    assert!(!is_satisfied(&eval.lines[0]));
    assert!(!eval.satisfied);
}

/// A control run alone shows that some test can fail, not that the patch made a difference.
#[test]
fn a_control_line_without_a_green_line_cannot_be_satisfied() {
    use TaskRole::{Adapt, Contract, Expand};
    let refused = |p: &Policy| {
        let eval = evaluate(p, &context(), &complete());
        assert!(!eval.satisfied);
        assert!(p.validate().is_err());
        assert!(eval.blocked.unwrap().contains("control line"));
    };
    let mut p = policy();
    p.require.remove(1);
    refused(&p);
    // A green line that is to fail is no answer.
    let mut p = policy();
    p.require[1].expect = TestResult::Failed;
    refused(&p);
    // Nor is one for other work, whatever is being judged.
    let mut p = policy();
    p.require[1].applies_to = Some(vec![Adapt, Expand]);
    refused(&p);
    p.require[0].applies_to = Some(vec![Contract]);
    refused(&p);
    for roles in [vec![Adapt], vec![Expand, Adapt], vec![]] {
        p.require[0].applies_to = Some(roles);
        p.validate().unwrap();
    }
    p.require[0].applies_to = None;
    p.require[0].expect = TestResult::Passed;
    p.validate().unwrap();

    // Extra lines are known only when they are judged.
    let mut p = policy();
    p.require.drain(..2);
    let mut evidence = complete();
    let judge = |extra: &[RequireLine], evidence: &[VerifiedStatement]| {
        let eval = evaluate_with(&p, extra, &context(), evidence);
        (eval.satisfied, eval.extra_lines[0].outcome.clone())
    };
    let nothing_there = LineFailure::NoEvidence { consumer: None };
    let failures = vec![nothing_there, LineFailure::NoGreenLine];
    let unsatisfied = |failures| (false, LineOutcome::Unsatisfied { failures });
    evidence.remove(0);
    assert_eq!(judge(&[pinned(0, "k")], &evidence), unsatisfied(failures));
    evidence.push(verified("B", "base", of_kit("k", control())));
    evidence.push(verified("B", "cand", of_kit("k", green())));
    let failures = vec![LineFailure::NoGreenLine];
    assert_eq!(judge(&[pinned(0, "k")], &evidence), unsatisfied(failures));
    assert!(judge(&[pinned(0, "k"), pinned(1, "k")], &evidence).0);
}

/// The two runs must differ in the patch alone. A green line about the unpatched commit, or
/// one that turns the old behaviour back on, passes the failing tests without any patch.
#[test]
fn control_and_green_differ_in_the_patch_alone() {
    let refused = |edit: fn(&mut Policy)| {
        let mut p = policy();
        edit(&mut p);
        let why = p.validate().unwrap_err().to_string();
        assert!(why.contains("control line"), "{why}");
        assert!(!evaluate(&p, &context(), &complete()).satisfied);
    };
    refused(|p| p.require[1].subject = SubjectSelector::Base);
    refused(|p| p.require[1].fixture_old_path = Some(OnOff::On));
    refused(|p| {
        p.require[0].fixture_old_path = Some(OnOff::On);
    });
    refused(|p| {
        p.require[0].kit = Some(Digest::of_bytes("k"));
        p.require[1].kit = Some(Digest::of_bytes("other"));
    });
    refused(|p| p.require[0].oracle = vec![OracleClass::Provider]);
    // Another green line beside it makes up for each of these.
    let mut p = policy();
    let mut on = p.require[1].clone();
    on.fixture_old_path = Some(OnOff::On);
    p.require.push(on);
    p.validate().unwrap();

    // Lines that leave the setting open are held to what the runs had.
    for line in 0..2 {
        let mut p = policy();
        p.require[line].fixture_old_path = None;
        p.validate().unwrap();
        assert!(evaluate(&p, &context(), &complete()).satisfied);
        let mut evidence = complete();
        let (commit, mut run) = [("base", control()), ("cand", green())][line].clone();
        run.fixture.as_mut().unwrap().old_path = OnOff::On;
        evidence[line] = verified("B", commit, run);
        let green = evidence[1].digest().clone();
        let eval = evaluate(&p, &context(), &evidence);
        assert!(!eval.satisfied);
        assert_eq!(reasons(&eval, 0), [Reason::GreenOldPath { green }]);
        assert!(is_satisfied(&eval.lines[1]));
    }

    // The same for extra lines, which no policy has been checked against.
    let mut evidence = complete();
    let mut on_base = of_kit("k", green());
    on_base.fixture.as_mut().unwrap().old_path = OnOff::On;
    evidence.push(verified("B", "base", of_kit("k", control())));
    evidence.push(verified("B", "base", of_kit("k", green())));
    evidence.push(verified("B", "cand", on_base));
    let mut base = pinned(1, "k");
    base.subject = SubjectSelector::Base;
    let mut old_path = pinned(1, "k");
    old_path.fixture_old_path = Some(OnOff::On);
    for answer in [base, old_path] {
        let extra = [pinned(0, "k"), answer];
        let eval = evaluate_with(&policy(), &extra, &context(), &evidence);
        assert!(!eval.satisfied);
        assert!(is_satisfied(&eval.extra_lines[1]), "{}", eval.explain());
        let failures = vec![LineFailure::NoGreenLine];
        assert_eq!(
            eval.extra_lines[0].outcome,
            LineOutcome::Unsatisfied { failures }
        );
    }
}

#[test]
fn an_extra_control_line_needs_an_answer() {
    let (p, c) = (policy(), context());
    let mut evidence = complete();
    evidence.push(verified("B", "base", of_kit("k", control())));
    let control_only = [pinned(0, "k")];
    let eval = evaluate_with(&p, &control_only, &c, &evidence);
    assert!(!eval.satisfied);
    assert!(!is_satisfied(&eval.extra_lines[0]));

    // By an extra green line, or by one of the policy that accepts the kit.
    evidence.push(verified("B", "cand", of_kit("k", green())));
    let both = [pinned(0, "k"), pinned(1, "k")];
    let eval = evaluate_with(&p, &both, &c, &evidence);
    assert!(eval.satisfied, "{}", eval.explain());
    let mut wide = p.clone();
    wide.require[1].oracle.push(OracleClass::Provider);
    let eval = evaluate_with(&wide, &control_only, &c, &evidence);
    assert!(eval.satisfied, "{}", eval.explain());
    assert_eq!(eval.lines, evaluate(&wide, &c, &evidence).lines);
    // The green run that answered is part of the evidence relied on.
    assert!(eval.evidence_digests().contains(evidence[4].digest()));
}

#[test]
fn extra_lines_obey_the_rules_of_the_policy() {
    let judge = |p: &Policy, line: RequireLine, e: TestExecution| {
        let mut evidence = complete();
        evidence.push(verified("B", "cand", e));
        evaluate_with(p, &[line], &context(), &evidence)
    };
    type Break = fn(&mut TestExecution);
    type Expected = fn(&Reason) -> bool;
    let cases: [(Break, Expected); 5] = [
        (
            |e| e.non_vacuity.skipped = 1,
            |r| matches!(r, Reason::TooManySkipped { .. }),
        ),
        (
            |e| e.kit.author = "bob".into(),
            |r| matches!(r, Reason::KitAuthorIsPatchAuthor { .. }),
        ),
        (
            |e| e.lineage.target = "d2".into(),
            |r| matches!(r, Reason::LineageTarget { .. }),
        ),
        (
            |e| e.base.commit = "older".into(),
            |r| matches!(r, Reason::BaseCommit { .. }),
        ),
        (
            |e| e.kit.oracle = OracleClass::SelfAuthored,
            |r| matches!(r, Reason::OracleExcluded { .. }),
        ),
    ];
    for (i, (damage, expected)) in cases.into_iter().enumerate() {
        let mut e = of_kit("k", regression());
        damage(&mut e);
        let mut line = pinned(2, "k");
        line.oracle.push(OracleClass::SelfAuthored);
        let eval = judge(&policy(), line, e);
        assert!(!eval.satisfied, "case {i}");
        let LineOutcome::Unsatisfied { failures } = &eval.extra_lines[0].outcome else {
            panic!("case {i}");
        };
        assert!(
            failures.iter().any(|f| matches!(f,
                LineFailure::Rejected { reasons, .. }
                    if reasons.len() == 1 && expected(&reasons[0]))),
            "case {i}: {failures:?}"
        );
    }

    let mut p = policy();
    p.signers.threshold = 2;
    let eval = judge(&p, pinned(2, "k"), of_kit("k", regression()));
    let LineOutcome::Unsatisfied { failures } = &eval.extra_lines[0].outcome else {
        panic!("{}", eval.explain());
    };
    assert!(failures.contains(&LineFailure::SignerThreshold {
        consumer: None,
        required: 2,
        present: 1
    }));

    // Lines no policy may contain are refused here too, and still show in the verdict.
    let mut no_runs = pinned(2, "k");
    no_runs.min_runs = 0;
    let mut no_oracle = pinned(2, "k");
    no_oracle.oracle.clear();
    for line in [no_runs, no_oracle] {
        let eval = judge(&policy(), line.clone(), of_kit("k", regression()));
        assert!(!eval.satisfied);
        assert!(eval.blocked.unwrap().contains("extra line 0"));
        assert_eq!(
            eval.extra_lines_digest,
            extra_lines_digest(&[line]).unwrap()
        );
    }
}

#[test]
fn the_verdict_names_the_extra_lines() {
    let (p, c, evidence) = (policy(), context(), complete());
    let verdict = |extra: &[RequireLine]| {
        let eval = evaluate_with(&p, extra, &c, &evidence);
        verdict_statement(&p, &c, &eval).unwrap().predicate
    };
    let none = verdict(&[]);
    assert_eq!(none.extra_lines_digest, None);
    let json = serde_json::to_value(&none).unwrap();
    assert!(json.get("extra_lines_digest").is_none());

    let one = [pinned(2, "a")];
    let v = verdict(&one);
    assert_eq!(v.extra_lines_digest, Some(Digest::of_json(&one).unwrap()));
    assert_eq!(v.policy_digest, none.policy_digest);
    let other = verdict(&[pinned(2, "b")]);
    assert_ne!(other.extra_lines_digest, v.extra_lines_digest);
    let two = verdict(&[pinned(2, "a"), pinned(2, "b")]);
    assert_ne!(two.extra_lines_digest, v.extra_lines_digest);

    // It survives signing and verification.
    let signed = verifier()
        .verify(&sign(v.clone(), &merge_b()), Observed::default())
        .unwrap();
    assert_eq!(signed.get::<Verdict>(), Some(&v));
}
