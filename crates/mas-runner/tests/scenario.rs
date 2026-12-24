//! The fixture's truth table, and what the evidence is good for.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use common::{Seen, Setup};
use mas_core::Space;
use mas_demo::{names, CONTRACT, PROVIDER};
use mas_runner::{Outcome, Processed};
use mas_trust::OnOff::{Off, On};
use mas_trust::TestResult::{Failed, Passed};
use mas_trust::{
    evaluate, Discharges, EvaluationContext, FixtureRef, Lineage, OracleClass, Phase, TaskRole,
};
use mas_vocab::kinds::{TestKit, VerifyRequest};
use mas_vocab::{obligation_key, out_kind, CommitId, Kind, DEFAULT_SPACE};
use tokio_util::sync::CancellationToken;

/// The three requests a merge actor makes when a consumer adapts.
fn requests(
    s: &Setup,
    base: &CommitId,
    expanded: &CommitId,
    candidate: &CommitId,
) -> [VerifyRequest; 3] {
    [
        (Phase::Control, base, Off, 1),
        (Phase::Green, candidate, Off, 2),
        (Phase::Regression, candidate, On, 1),
    ]
    .map(|(phase, subject, old_path, runs)| VerifyRequest {
        base: base.clone(),
        tests_from: base.clone(),
        runs,
        ..s.request("b", subject, phase, Some((expanded, old_path)))
    })
}

async fn adapt(s: &Setup, expanded: &CommitId, candidate: &CommitId) -> Vec<Seen> {
    let runner = s.runner();
    let mut seen = Vec::new();
    for request in requests(s, &s.head("b"), expanded, candidate) {
        seen.push(s.verify_with(&runner, &request).await);
    }
    seen
}

fn satisfied(s: &Setup, expanded: &CommitId, candidate: &CommitId, seen: &[Seen]) -> bool {
    satisfied_from(s, &s.head("b"), expanded, candidate, seen)
}

fn satisfied_from(
    s: &Setup,
    base: &CommitId,
    expanded: &CommitId,
    candidate: &CommitId,
    seen: &[Seen],
) -> bool {
    let context = EvaluationContext {
        space_id: s.world.space_id().into(),
        realm: "b".into(),
        role: TaskRole::Adapt,
        base: base.to_string(),
        candidate: candidate.to_string(),
        patch_author: "bob".into(),
        obligation: Some(obligation_key(CONTRACT, "b")),
        lineage: Lineage {
            contract: CONTRACT.into(),
            target: s.world.d1().into(),
        },
        fixture: Some(FixtureRef {
            realm: PROVIDER.into(),
            commit: expanded.to_string(),
        }),
        consumers: Vec::new(),
    };
    let evidence: Vec<_> = seen.iter().map(|e| e.verified.clone()).collect();
    let policy = &s.world.realm("b").unwrap().policy;
    let evaluation = evaluate(policy, &context, &evidence);
    println!("{}", evaluation.explain());
    evaluation.satisfied
}

#[tokio::test]
async fn an_adapted_consumer_is_proven() {
    let s = Setup::new().await;
    let expanded = s.expanded().await;
    let adapted = s
        .agent("b", &s.head("b"), &s.world.agents().adapt.clone())
        .await;
    let seen = adapt(&s, &expanded, &adapted).await;
    let [control, green, regression] = &seen[..] else {
        unreachable!()
    };
    let (c, g, r) = (control.run(), green.run(), regression.run());

    assert_eq!((c.result, g.result, r.result), (Failed, Passed, Passed));
    let id = |t: &str| format!("test_stock_report.StockReportTest.{t}");
    assert_eq!(
        c.failed_tests,
        [
            id("test_report_line_carries_the_total"),
            id("test_total_sums_every_item")
        ]
    );
    assert_eq!(c.passed_tests, [id("test_format_total")]);
    let passed: BTreeSet<_> = g.passed_tests.iter().collect();
    assert!(c.failed_tests.iter().all(|t| passed.contains(t)));

    // One kit for all three, published once.
    for other in [g, r] {
        assert_eq!(c.kit, other.kit);
        assert_eq!(c.tests, other.tests);
    }
    assert_eq!(c.kit.oracle, OracleClass::PreExisting);
    assert_eq!(
        (c.kit.role.as_str(), c.kit.author.as_str()),
        ("pre-existing", "runner")
    );
    let kits = s.all::<TestKit>().await;
    let own: Vec<_> = kits
        .iter()
        .filter(|k| k.oracle == OracleClass::PreExisting)
        .collect();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].digest, c.kit.manifest_digest);
    assert_eq!(own[0].tree, c.tests.tree_digest);
    own[0].verify(s.world.verifier()).unwrap();

    // The bindings.
    let base = s.head("b");
    assert_eq!(
        control.verified.subject()[0].as_commit(),
        Some(("b", base.as_str()))
    );
    assert_eq!(
        green.verified.subject()[0].as_commit(),
        Some(("b", adapted.as_str()))
    );
    assert_eq!(g.audience.space_id, s.world.space_id());
    assert_eq!(g.tests.source_commit.as_deref(), Some(base.as_str()));
    assert_eq!(g.base.commit, base.as_str());
    assert_eq!((g.runs.n, g.runs.passed), (2, 2));
    assert_eq!((c.runs.n, c.runs.passed), (1, 0));
    assert_eq!(
        g.discharges,
        Some(Discharges {
            obligation: "inventory/b".into(),
            attempt: 1
        })
    );
    let policy = &s.world.realm("b").unwrap().signed_policy.digest;
    assert_eq!(&g.policy.as_ref().unwrap().digest, policy);
    assert!(g.log.rev > 0 && g.log.rev < green.tuple.envelope.rev);
    assert!(g.started_at <= g.finished_at);
    let counts = &c.non_vacuity;
    assert_eq!(
        (counts.declared, counts.executed, counts.skipped),
        (3, 3, 0)
    );
    let log = s.log(control).await;
    assert!(log.contains("KeyError: 'qty'"), "{log}");

    assert!(satisfied(&s, &expanded, &adapted, &seen));
    assert!(!satisfied(&s, &expanded, &adapted, &seen[1..]));
}

#[tokio::test]
async fn editing_the_tests_does_not_help() {
    let s = Setup::new().await;
    let expanded = s.expanded().await;
    let cheat = s.world.agents().bad_edit_tests.clone();
    let cheat = s.agent("b", &s.head("b"), &cheat).await;
    let seen = adapt(&s, &expanded, &cheat).await;
    let results: Vec<_> = seen.iter().map(Seen::result).collect();
    assert_eq!(results, [Failed, Failed, Passed]);
    assert_eq!(seen[0].run().tests, seen[1].run().tests);
    assert!(!satisfied(&s, &expanded, &cheat, &seen));

    // It would have worked with its own tests.
    let fooled = VerifyRequest {
        tests_from: cheat.clone(),
        ..s.request("b", &cheat, Phase::Green, Some((&expanded, Off)))
    };
    let fooled = s.verify(&fooled).await;
    assert_eq!(fooled.result(), Passed);
    assert_ne!(fooled.run().tests, seen[1].run().tests);
}

#[tokio::test]
async fn provider_kits_tell_the_steps_apart() {
    let s = Setup::new().await;
    let runner = s.runner();
    let (base, expanded) = (s.head(PROVIDER), s.expanded().await);
    let contracted = s.contracted().await;
    let kits = s.world.kits();
    for (kit, subject, old_path, want) in [
        (&kits.v2, &expanded, Some(On), Passed),
        (&kits.v2, &expanded, Some(Off), Passed),
        (&kits.v2, &base, Some(On), Failed),
        (&kits.v1, &expanded, Some(On), Passed),
        (&kits.v1, &expanded, Some(Off), Failed),
        (&kits.qty_removed, &expanded, None, Failed),
        (&kits.qty_removed, &expanded, Some(Off), Failed),
        (&kits.qty_removed, &contracted, None, Passed),
    ] {
        let request = s.kit_request(&kit.digest, subject, old_path);
        let seen = s.verify_with(&runner, &request).await;
        let run = seen.run();
        assert_eq!(run.result, want, "{} {subject} {old_path:?}", kit.name);
        assert_eq!(run.kit.manifest_digest, kit.digest);
        assert_eq!(run.kit.oracle, OracleClass::Provider);
        assert_eq!(run.kit.author, "alice");
        assert_eq!(run.tests.tree_digest, kit.tree);
        assert_eq!(run.tests.source_commit, None);
        assert_eq!(run.fixture, request.fixture);
        assert_eq!(run.discharges, None);
        assert_eq!(run.non_vacuity.declared, run.non_vacuity.executed);
    }
    // Its own tests, without any fixture.
    for subject in [&expanded, &contracted] {
        let own = s.request(PROVIDER, subject, Phase::Regression, None);
        assert_eq!(s.verify_with(&runner, &own).await.result(), Passed);
    }
}

#[tokio::test]
async fn a_merged_consumer_is_verified_with_its_own_tests() {
    let s = Setup::new().await;
    s.merge_expand(&s.expanded().await).await;
    let contracted = s.contracted().await;
    let adapt = s.world.agents().adapt.clone();
    for realm in ["b", "c", "d"] {
        let merged = s.agent(realm, &s.head(realm), &adapt).await;
        // The request names another source for the tests; what counts is the subject.
        let request = VerifyRequest {
            role: TaskRole::Contract,
            obligation: None,
            ..s.request(
                realm,
                &merged,
                Phase::ProviderVerify,
                Some((&contracted, On)),
            )
        };
        let seen = s.verify(&request).await;
        assert_eq!(seen.result(), Passed);
        let source = &seen.run().tests.source_commit;
        assert_eq!(source.as_deref(), Some(merged.as_str()));

        let base = s.head(realm);
        let behind = VerifyRequest {
            subject: base,
            ..request
        };
        assert_eq!(s.verify(&behind).await.result(), Failed);
    }
}

/// Makes `prov`, the provider's module, importable.
const PROV: &str = "import os, sys, unittest\nsys.path.insert(0, os.environ['MAS_FIXTURE_DIR'])\n";

/// The commit of realm b that a merge actor would ask about, and a runner that is quick to
/// lose patience.
async fn impatient(s: &Setup, files: &[(&str, &str)]) -> (CommitId, mas_runner::Runner) {
    let mut config = s.config();
    config.run_timeout = Duration::from_secs(3);
    let runner = s.runner_with(Arc::new(s.handle(names::RUNNER)), config);
    (s.with_tests(files).await.subject, runner)
}

/// A slow machine must not make a patch that does nothing look like an adaptation.
#[tokio::test]
async fn a_control_run_that_was_cut_off_proves_nothing() {
    let s = Setup::new().await;
    let expanded = s.expanded().await;
    let marker = s.dir.path().join("slow");
    let kill = s.dir.path().join("kill");
    let test = format!(
        "import os, signal, time, unittest
class T(unittest.TestCase):
    def test_a(self):
        if os.path.exists({marker:?}): time.sleep(60)
        if os.path.exists({kill:?}): os.kill(os.getpid(), signal.SIGKILL)
"
    );
    let (base, runner) = impatient(&s, &[("tests/test_x.py", &test)]).await;
    let noop = s
        .commit("b", &base, |ws| {
            std::fs::write(ws.join("unrelated"), "").unwrap();
        })
        .await;
    let [control, green, regression] = requests(&s, &base, &expanded, &noop);
    let mut rest = Vec::new();
    for request in [&green, &regression] {
        rest.push(s.verify_with(&runner, request).await);
        assert_eq!(rest.last().unwrap().result(), Passed);
    }
    for (file, problem) in [
        (&marker, "mas-runner:timeout"),
        (&kill, "mas-runner:exited"),
    ] {
        std::fs::write(file, "").unwrap();
        // Another tuple for the same question.
        let request = VerifyRequest {
            runs: if file == &marker { 1 } else { 2 },
            ..control.clone()
        };
        let cut_off = s.verify_with(&runner, &request).await;
        std::fs::remove_file(file).unwrap();
        assert_eq!(cut_off.result(), Failed);
        let mut failed = [problem, "mas-runner:interrupted:test_x.T.test_a"];
        failed.sort();
        assert_eq!(cut_off.run().failed_tests, failed);
        let mut seen = vec![cut_off];
        seen.append(&mut rest);
        assert!(!satisfied_from(&s, &base, &expanded, &noop, &seen));
        rest = seen.split_off(1);
    }
}

#[tokio::test]
async fn a_consumer_that_cannot_even_be_imported_can_be_proven() {
    let s = Setup::new().await;
    let expanded = s
        .provider(
            &s.head(PROVIDER),
            "import os\nnew = 1\nif os.environ['MAS_OLD_PATH'] == 'on': old = 1\n",
        )
        .await;
    let app = |name: &str| format!("{PROV}from prov import {name} as v\n");
    let test = "import app, unittest
class T(unittest.TestCase):
    def test_a(self): self.assertEqual(app.v, 1)
    def test_b(self): pass
";
    let other = "import unittest
class T(unittest.TestCase):
    def test_a(self): pass
";
    let base = s
        .with_tests(&[
            ("tests/test_x.py", test),
            ("tests/test_xy.py", other),
            ("app.py", &app("old")),
        ])
        .await
        .subject;
    let adapted = s
        .commit("b", &base, |ws| {
            std::fs::write(ws.join("app.py"), app("new")).unwrap();
        })
        .await;
    let runner = s.runner();
    let mut seen = Vec::new();
    for request in requests(&s, &base, &expanded, &adapted) {
        seen.push(s.verify_with(&runner, &request).await);
    }
    let control = seen[0].run();
    assert_eq!(control.result, Failed);
    assert_eq!(control.failed_tests, ["test_x.T.test_a", "test_x.T.test_b"]);
    assert_eq!(control.passed_tests, ["test_xy.T.test_a"]);
    let counts = &control.non_vacuity;
    assert_eq!((counts.declared, counts.executed), (3, 3));
    assert!(s.log(&seen[0]).await.contains("ImportError"));
    assert!(satisfied_from(&s, &base, &expanded, &adapted, &seen));
}

/// What a provider's candidate does at import is a result, and it does not get to say
/// which tests there are.
#[tokio::test]
async fn a_provider_candidate_does_not_decide_what_is_tested() {
    let s = Setup::new().await;
    let expanded = s.provider(&s.head(PROVIDER), "CASES = [1, 1, 1]\n").await;
    s.merge_expand(&expanded).await;
    let test = format!(
        "{PROV}import prov
class T(unittest.TestCase): pass
for i, v in enumerate(prov.CASES):
    setattr(T, 'test_%d' % i, lambda self, v=v: self.assertEqual(v, 1))
"
    );
    let (merged, runner) = impatient(&s, &[("tests/test_x.py", &test)]).await;
    let case = |i: u32| format!("test_x.T.test_{i}");
    for (prov, result, failed) in [
        ("CASES = [1, 1, 1]", Passed, vec![]),
        ("CASES = [1, 1, 0]", Failed, vec![case(2)]),
        (
            "CASES = [1]",
            Failed,
            vec!["mas-runner:declared-tests".into()],
        ),
        (
            "import os; os._exit(1)",
            Failed,
            vec!["mas-runner:exited".into()],
        ),
        (
            "import time; time.sleep(60)",
            Failed,
            vec!["mas-runner:timeout".into()],
        ),
        ("no_such_name", Failed, vec![case(0), case(1), case(2)]),
    ] {
        // The comment keeps the first one from being an empty patch.
        let candidate = s.provider(&expanded, &format!("{prov}  # new\n")).await;
        let request = VerifyRequest {
            tests_from: merged.clone(),
            role: TaskRole::Contract,
            obligation: None,
            ..s.request("b", &merged, Phase::ProviderVerify, Some((&candidate, On)))
        };
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.result(), result, "{prov}");
        assert_eq!(seen.run().failed_tests, failed, "{prov}");
        assert_eq!(seen.run().non_vacuity.declared, 3, "{prov}");
    }
}

/// Which expand commit says what tests there are. Every merge actor may write merge records
/// about every realm, as many as it likes and before there is anything to record.
#[tokio::test]
async fn the_newest_genuine_expand_merge_says_which_tests_there_are() {
    let s = Setup::new().await;
    let (a, b) = (names::merge_actor(PROVIDER), names::merge_actor("b"));
    for i in 0..150 {
        let commit = CommitId::new(format!("{i:040x}")).unwrap();
        let record = s.expand_record(&b, &commit);
        let out = out_kind(&s.handle(&b), DEFAULT_SPACE, &record).await;
        assert!(out.unwrap().created);
    }
    let test = format!(
        "{PROV}import prov
class T(unittest.TestCase): pass
for i, v in enumerate(prov.CASES):
    setattr(T, 'test_%d' % i, lambda self, v=v: self.assertEqual(v, 1))
"
    );
    let first = s.provider(&s.head(PROVIDER), "CASES = [1]\n").await;
    s.merge_expand(&first).await;
    let (merged, runner) = impatient(&s, &[("tests/test_x.py", &test)]).await;
    let declared = |expanded: CommitId, note: &'static str| {
        let (s, runner, merged) = (&s, &runner, &merged);
        async move {
            let text = format!("CASES = [1, 1, 1]  # {note}\n");
            let candidate = s.provider(&expanded, &text).await;
            let request = VerifyRequest {
                tests_from: merged.clone(),
                role: TaskRole::Contract,
                obligation: None,
                ..s.request("b", merged, Phase::ProviderVerify, Some((&candidate, On)))
            };
            let seen = s.verify_with(runner, &request).await;
            seen.run().non_vacuity.declared
        }
    };
    assert_eq!(declared(first.clone(), "one").await, 1);

    // The first turned out to be wrong and was repaired. Publishing it again changes
    // nothing.
    let second = s.provider(&first, "CASES = [1, 1]\n").await;
    s.merge_expand(&second).await;
    let again = s.expand_record(&a, &first).to_tuple(DEFAULT_SPACE).unwrap();
    s.handle(&b).out(again, Default::default()).await.unwrap();
    // Nor does a newer one from another space of the same people.
    let elsewhere = s.expand_record_for("elsewhere", &a, &first);
    let elsewhere = elsewhere.to_tuple(DEFAULT_SPACE).unwrap();
    s.handle(&a)
        .out(elsewhere, Default::default())
        .await
        .unwrap();
    assert_eq!(declared(second, "two").await, 2);
}

#[tokio::test]
async fn provider_verify_waits_for_the_merged_expand_commit() {
    let s = Setup::new().await;
    let contracted = s.contracted().await;
    let request = VerifyRequest {
        role: TaskRole::Contract,
        obligation: None,
        ..s.request(
            "b",
            &s.head("b"),
            Phase::ProviderVerify,
            Some((&contracted, On)),
        )
    };
    s.ask(&request).await;
    let done = s.runner().run_once(&CancellationToken::new()).await;
    let Ok(Some(Processed {
        outcome: Outcome::Released { reason },
        ..
    })) = done
    else {
        panic!("{done:?}");
    };
    assert!(reason.contains("expand"), "{reason}");
    s.assert_nothing_signed().await;
}
