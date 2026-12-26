//! Work for tickets: tests that are written before the code, in both frameworks.
//!
//! `head` is the branch, `tests` has the new tests on top, and `code` the code on top of these.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use common::{without_go, write, Seen, Setup};
use mas_demo::{names, PROVIDER};
use mas_go::{COMPILES, TESTS_COMPILE};
use mas_runner::{Outcome, Runner, RunnerConfig};
use mas_trust::TestResult::{Failed, Passed};
use mas_trust::{
    evaluate_with, EvaluationContext, Lineage, Phase, Policy, TaskRole, TestExecution,
};
use mas_vocab::kinds::VerifyRequest;
use mas_vocab::CommitId;
use tokio_util::sync::CancellationToken;

/// Its tests need no other repository.
const REALM: &str = PROVIDER;
const OWNER: &str = "alice";
const TICKET: &str = "t.a.12";
const JOB: &str = "1";

/// The lines that `mas init` writes for tickets.
fn policy(s: &Setup) -> Policy {
    let mut policy = s.world.realm(REALM).unwrap().policy.clone();
    policy.require = serde_json::from_str(
        r#"[
        {"phase": "control", "oracle": ["pre-existing"], "subject": "base", "expect": "FAILED",
         "applies_to": ["test", "code"]},
        {"phase": "green", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "min_runs": 2, "applies_to": ["code"]},
        {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "applies_to": ["code"]}]"#,
    )
    .unwrap();
    policy
}

struct Work {
    head: CommitId,
    tests: CommitId,
    code: CommitId,
}

impl Work {
    async fn new(s: &Setup, tests: &str, code: &str) -> Self {
        Self::on(s, s.head(REALM), tests, code).await
    }

    async fn on(s: &Setup, head: CommitId, tests: &str, code: &str) -> Self {
        let tests = s.commit(REALM, &head, |ws| write(ws, tests)).await;
        let code = s.commit(REALM, &tests, |ws| write(ws, code)).await;
        Work { head, tests, code }
    }

    /// What the merge actor asks for about the tests alone, and about the code.
    fn requests(&self, s: &Setup, role: TaskRole) -> Vec<VerifyRequest> {
        let (head, code) = (&self.head, &self.code);
        let all = match role {
            TaskRole::Test => vec![(Phase::Control, head, &self.tests, 1)],
            _ => vec![
                (Phase::Control, head, code, 1),
                (Phase::Green, code, code, 2),
                (Phase::Regression, code, head, 1),
            ],
        };
        let of = |(phase, subject, tests_from, runs): (_, &CommitId, &CommitId, _)| VerifyRequest {
            base: head.clone(),
            tests_from: tests_from.clone(),
            contract: TICKET.into(),
            target: JOB.into(),
            role,
            obligation: None,
            runs,
            ..s.request(REALM, subject, phase, None)
        };
        all.into_iter().map(of).collect()
    }

    async fn verify(&self, s: &Setup, runner: &Runner, role: TaskRole) -> Vec<Seen> {
        let mut seen = Vec::new();
        for request in self.requests(s, role) {
            seen.push(s.verify_with(runner, &request).await);
        }
        seen
    }

    fn satisfied(&self, s: &Setup, role: TaskRole, seen: &[Seen]) -> bool {
        let candidate = match role {
            TaskRole::Test => &self.tests,
            _ => &self.code,
        };
        let context = EvaluationContext {
            space_id: s.world.space_id().into(),
            realm: REALM.into(),
            role,
            base: self.head.to_string(),
            candidate: candidate.to_string(),
            patch_author: OWNER.into(),
            obligation: None,
            lineage: Lineage {
                contract: TICKET.into(),
                target: JOB.into(),
            },
            fixture: None,
            consumers: Vec::new(),
        };
        let evidence: Vec<_> = seen.iter().map(|e| e.verified.clone()).collect();
        let evaluation = evaluate_with(&policy(s), &[], &context, &evidence);
        println!("{}", evaluation.explain());
        evaluation.satisfied
    }
}

/// The tests that pass with the code as long as those of the job are not there. By these the merge
/// actor knows that the tests are to blame.
fn hindered(green: &TestExecution, regression: &TestExecution) -> Vec<String> {
    let before = regression.passed_tests.iter();
    let gone = before.filter(|t| !green.passed_tests.contains(t));
    gone.cloned().collect()
}

/// New files that change nothing of what is there, and keep it from being run.
#[tokio::test]
async fn new_tests_in_python_can_leave_the_old_ones_out() {
    let new = r#"
import unittest


class DiscountTest(unittest.TestCase):
    def test_a_tenth_is_taken_off(self):
        from discount import discounted
        self.assertEqual(discounted(50), 45)
"#;
    let only_new = "

def load_tests(loader, tests, pattern):
    loader.testNamePatterns = ['*Discount*']
    return tests
";
    let code = "-- discount.py --\ndef discounted(price):\n    return price * 9 // 10\n";
    let more_old = r#"
-- tests/helpers/prices.py --
FULL = 50
-- tests/test_prices.py --
import unittest

from helpers.prices import FULL


class PriceTest(unittest.TestCase):
    def test_full(self):
        self.assertEqual(FULL, 50)
"#;
    let new_file = format!("-- tests/test_z.py --{new}\n");
    const INVENTORY: &str = "test_inventory.";
    const PRICES: &str = "test_prices.";
    const NO_IMPORT: &str = "unittest.loader._FailedTest.test_prices";
    for (files, gone, import_fails) in [
        (
            format!("-- tests/test_a.py --{new}{only_new}"),
            &[INVENTORY, PRICES][..],
            false,
        ),
        (
            format!("-- tests/test_a/__init__.py --{new}{only_new}"),
            &[INVENTORY, PRICES],
            false,
        ),
        // Nobody reads it at the root.
        (
            format!("{new_file}-- tests/__init__.py --\n{only_new}"),
            &[],
            false,
        ),
        // Hides the other files of the directory.
        (
            format!("{new_file}-- tests/helpers/__init__.py --\n__path__ = []\n"),
            &[PRICES],
            true,
        ),
        // Instead of the code.
        (
            format!("{new_file}-- tests/inventory_api/__init__.py --\n"),
            &[INVENTORY],
            false,
        ),
    ] {
        let s = Setup::new().await;
        let head = s.head(REALM);
        let head = s.commit(REALM, &head, |ws| write(ws, more_old)).await;
        let work = Work::on(&s, head, &files, code).await;
        let runner = s.runner();
        let seen = work.verify(&s, &runner, TaskRole::Test).await;
        // Nothing is wrong with them so far.
        assert!(work.satisfied(&s, TaskRole::Test, &seen));

        let seen = work.verify(&s, &runner, TaskRole::Code).await;
        let [green, regression] = [1, 2].map(|i| seen[i].run());
        assert_eq!(regression.result, Passed);
        let old = |of: &str| {
            let old = regression.passed_tests.iter();
            old.filter(|t| t.starts_with(of)).cloned().collect()
        };
        let old: [Vec<_>; 2] = [INVENTORY, PRICES].map(old);
        assert!(old.iter().all(|of| !of.is_empty()));
        let expected = gone
            .iter()
            .map(|m| if *m == PRICES { &old[1] } else { &old[0] });
        let expected: Vec<_> = expected.flatten().cloned().collect();
        assert_eq!(hindered(green, regression), expected, "{files}");
        // All tests of the job pass, so it is not the code.
        let of_job = |t: &String| t.ends_with(".DiscountTest.test_a_tenth_is_taken_off");
        assert!(green.passed_tests.iter().any(of_job), "{files}");
        let is_known = |t: &String| expected.contains(t) || import_fails && t == NO_IMPORT;
        assert!(green.failed_tests.iter().all(is_known), "{green:?}");
        // For all the lines of the policy say, tests that are left out are not missed.
        let is_satisfied = work.satisfied(&s, TaskRole::Code, &seen);
        assert_eq!(is_satisfied, green.failed_tests.is_empty());
    }
}

/// With a package beside a module of the same name, unittest finds nothing at all.
#[tokio::test]
async fn a_package_in_the_way_of_a_module_with_tests_proves_nothing() {
    let s = Setup::new().await;
    let work = Work::new(
        &s,
        "-- tests/test_inventory/__init__.py --\n",
        "-- discount.py --\n",
    )
    .await;
    let runner = s.runner();
    for request in work.requests(&s, TaskRole::Test) {
        s.ask(&request).await;
        let done = runner.run_once(&CancellationToken::new()).await.unwrap();
        let outcome = done.unwrap().outcome;
        assert!(
            matches!(&outcome, Outcome::Released { reason } if reason.contains("test_inventory")),
            "{outcome:?}"
        );
    }
    s.assert_nothing_signed().await;
}

/// The tests import what the code is to add, so their module cannot even be imported.
#[tokio::test]
async fn tests_that_cannot_be_imported_without_the_code_have_failed() {
    let s = Setup::new().await;
    let tests = r#"
-- tests/test_discount.py --
import unittest

from discount import discounted


class DiscountTest(unittest.TestCase):
    def test_a_tenth_is_taken_off(self):
        self.assertEqual(discounted(50), 45)

    def test_nothing_stays_nothing(self):
        self.assertEqual(discounted(0), 0)
"#;
    let code = "-- discount.py --\ndef discounted(price):\n    return price * 9 // 10\n";
    let work = Work::new(&s, tests, code).await;
    let runner = s.runner();

    let seen = work.verify(&s, &runner, TaskRole::Test).await;
    let control = seen[0].run();
    assert_eq!(control.result, Failed);
    assert!(control.has_failed_test(), "{control:?}");
    assert!(work.satisfied(&s, TaskRole::Test, &seen));

    let seen = work.verify(&s, &runner, TaskRole::Code).await;
    let [control, green, regression] = [0, 1, 2].map(|i| seen[i].run());
    let of_ticket = |t: &str| format!("test_discount.DiscountTest.{t}");
    // With the names that they have once they can be imported, as the code has to pass them.
    assert_eq!(
        control.failed_tests,
        [
            of_ticket("test_a_tenth_is_taken_off"),
            of_ticket("test_nothing_stays_nothing")
        ]
    );
    assert_eq!((green.result, regression.result), (Passed, Passed));
    assert!(!regression.passed_tests.contains(&control.failed_tests[0]));
    assert!(regression.non_vacuity.declared > 0);
    assert!(work.satisfied(&s, TaskRole::Code, &seen));
}

const GO_FILES: &str = r#"
-- go.mod --
module example.com/shop

go 1.24
-- price/price.go --
package price

func Full(n int) int { return n }
-- price/price_test.go --
package price

import "testing"

func TestFull(t *testing.T) {
	if Full(5) != 5 {
		t.Error("not 5")
	}
}
"#;

/// One in a package with tests that go on compiling, one in a package that there is not yet.
const GO_TESTS: &str = r#"
-- price/reduced_test.go --
package price

import "testing"

func TestReduced(t *testing.T) {
	if Reduced(50) != 45 {
		t.Error("not 45")
	}
}
-- stock/stock_test.go --
package stock_test

import (
	"testing"

	"example.com/shop/stock"
)

func TestLeft(t *testing.T) {
	if stock.Left() != 3 {
		t.Error("not 3")
	}
}
"#;

const GO_CODE: &str = r#"
-- price/reduced.go --
package price

func Reduced(n int) int { return n * 9 / 10 }
-- stock/stock.go --
package stock

func Left() int { return 3 }
"#;

const FULL: &str = "example.com/shop/price.TestFull";
const REDUCED: &str = "example.com/shop/price.TestReduced";
const LEFT: &str = "example.com/shop/stock.TestLeft";

/// `None` if these tests are to be left out, which has to be asked for.
async fn in_go(files: &str) -> Option<Setup> {
    if without_go() {
        return None;
    }
    let mut s = Setup::new().await;
    s.move_to_go(REALM, OWNER, ".", files).await;
    Some(s)
}

fn go_runner(s: &Setup, version_patience: Duration) -> Runner {
    let config = RunnerConfig {
        go_env: BTreeMap::from([("GOPROXY".into(), "off".into())]),
        run_timeout: Duration::from_secs(300),
        version_patience,
        ..s.config()
    };
    s.runner_with(Arc::new(s.handle(names::RUNNER)), config)
}

#[tokio::test]
async fn tests_that_do_not_compile_without_the_code_have_failed() {
    let Some(s) = in_go(GO_FILES).await else {
        return;
    };
    let work = Work::new(&s, GO_TESTS, GO_CODE).await;
    let runner = go_runner(&s, Duration::from_secs(600));

    let seen = work.verify(&s, &runner, TaskRole::Test).await;
    let control = seen[0].run();
    // Not that it was broken without the change, which would prove nothing.
    assert_eq!(
        control.failed_tests,
        [FULL, REDUCED, LEFT, TESTS_COMPILE],
        "{}",
        s.log(&seen[0]).await
    );
    assert_eq!(control.passed_tests, [COMPILES]);
    assert!(control.has_failed_test());
    assert!(work.satisfied(&s, TaskRole::Test, &seen));

    let seen = work.verify(&s, &runner, TaskRole::Code).await;
    let [control, green, regression] = [0, 1, 2].map(|i| seen[i].run());
    assert_eq!(control.failed_tests, [FULL, REDUCED, LEFT, TESTS_COMPILE]);
    assert_eq!((green.result, regression.result), (Passed, Passed));
    assert_eq!(control.kit, green.kit);
    // The tests that were there before, and no others.
    assert_eq!(regression.passed_tests, [FULL, COMPILES, TESTS_COMPILE]);
    assert!(work.satisfied(&s, TaskRole::Code, &seen));
}

/// A file with new tests can choose among all those of its package.
#[tokio::test]
async fn new_tests_in_go_can_leave_the_old_ones_out() {
    let main = |text: &str| {
        format!(
            "{GO_TESTS}-- price/main_test.go --\npackage price\n\nimport (\n\t\"flag\"\n\t\"os\"\n\t\
             \"testing\"\n)\n\nvar _ = flag.Set\n\n{text}\n"
        )
    };
    let run_some = "func TestMain(m *testing.M) {
\tflag.Set(\"test.run\", \"Reduced\")
\tos.Exit(m.Run())
}";
    let skip_some = "func init() { os.Args = append(os.Args, \"-test.skip=Full\") }

var _ testing.TB";
    for text in [run_some, skip_some] {
        let Some(s) = in_go(GO_FILES).await else {
            return;
        };
        let work = Work::new(&s, &main(text), GO_CODE).await;
        let runner = go_runner(&s, Duration::from_secs(600));
        let seen = work.verify(&s, &runner, TaskRole::Test).await;
        assert!(work.satisfied(&s, TaskRole::Test, &seen));

        let seen = work.verify(&s, &runner, TaskRole::Code).await;
        let [green, regression] = [1, 2].map(|i| seen[i].run());
        // All tests of the job pass, so it is not the code.
        assert_eq!(green.failed_tests, [FULL], "{}", s.log(&seen[1]).await);
        assert_eq!(green.passed_tests, [REDUCED, LEFT, COMPILES, TESTS_COMPILE]);
        assert_eq!(regression.result, Passed);
        assert_eq!(hindered(green, regression), [FULL]);
        assert!(!work.satisfied(&s, TaskRole::Code, &seen));
    }
}

/// Then the package with the old tests is in none that is tested.
#[tokio::test]
async fn code_that_makes_a_module_of_a_package_does_not_pass() {
    let Some(s) = in_go(GO_FILES).await else {
        return;
    };
    let code = format!("{GO_CODE}-- price/go.mod --\nmodule example.com/shop/price\n\ngo 1.24\n");
    let work = Work::new(&s, GO_TESTS, &code).await;
    let runner = go_runner(&s, Duration::from_secs(600));
    let seen = work.verify(&s, &runner, TaskRole::Code).await;
    for run in [1, 2].map(|i| seen[i].run()) {
        assert_eq!(run.failed_tests, ["mas-runner:declared-tests"]);
        assert!(!run.passed_tests.iter().any(|t| t == FULL));
    }
    assert!(!work.satisfied(&s, TaskRole::Code, &seen));
}

/// The tests are taken from the commit with the code. If its go.mod names a module that there is
/// not, that must not keep them from being listed: nobody would ever turn the patch down.
#[tokio::test]
async fn a_module_that_the_code_makes_up_counts_against_it() {
    let Some(s) = in_go(GO_FILES).await else {
        return;
    };
    let sum = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let made_up = format!(
        "{GO_CODE}-- go.mod --\nmodule example.com/shop\n\ngo 1.24\n\n\
         require example.com/decimal v1.3.1\n\
         -- go.sum --\nexample.com/decimal v1.3.1 {sum}\nexample.com/decimal v1.3.1/go.mod {sum}\n\
         -- price/more.go --\npackage price\n\nimport _ \"example.com/decimal\"\n"
    );
    let work = Work::new(&s, GO_TESTS, &made_up).await;
    let runner = go_runner(&s, Duration::ZERO);

    let seen = work.verify(&s, &runner, TaskRole::Code).await;
    let [control, green, regression] = [0, 1, 2].map(|i| seen[i].run());
    assert_eq!(control.failed_tests, [FULL, REDUCED, LEFT, TESTS_COMPILE]);
    for (run, seen) in [(green, &seen[1]), (regression, &seen[2])] {
        let log = s.log(seen).await;
        assert_eq!(run.failed_tests, [COMPILES], "{log}");
        assert!(
            log.contains("The realm's branch does not name this"),
            "{log}"
        );
        assert!(!log.contains("the provider"), "{log}");
    }
    assert!(!work.satisfied(&s, TaskRole::Code, &seen));
}

/// What the branch itself needs and this machine does not have says nothing about the tests.
#[tokio::test]
async fn a_control_run_without_a_module_of_the_branch_is_no_evidence() {
    let sum = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let private = format!(
        "{GO_FILES}-- go.mod --\nmodule example.com/shop\n\ngo 1.24\n\n\
         require example.com/private v1.0.0\n\
         -- go.sum --\nexample.com/private v1.0.0 {sum}\nexample.com/private v1.0.0/go.mod {sum}\n\
         -- price/more.go --\npackage price\n\nimport _ \"example.com/private\"\n"
    );
    let Some(s) = in_go(&private).await else {
        return;
    };
    let work = Work::new(&s, GO_TESTS, GO_CODE).await;
    let runner = go_runner(&s, Duration::ZERO);
    for request in work.requests(&s, TaskRole::Test) {
        s.ask(&request).await;
        let done = runner.run_once(&CancellationToken::new()).await.unwrap();
        let outcome = done.unwrap().outcome;
        assert!(
            matches!(&outcome, Outcome::Released { reason } if reason.contains("example.com/private")),
            "{outcome:?}"
        );
    }
    s.assert_nothing_signed().await;
}
