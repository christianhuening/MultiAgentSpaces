//! Requests about repositories in Go, whose provider takes effect when they are compiled.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use common::{served_in, without_go, write, Log, Seen, Setup, SERVES};
use mas_core::Space;
use mas_demo::{names, PROVIDER};
use mas_go::{COMPILES, OWN_GO_MOD, TESTS_COMPILE};
use mas_runner::{Outcome, Processed, Runner, RunnerConfig, RunnerError};
use mas_trust::OnOff::{Off, On};
use mas_trust::TestResult::{Failed, Passed};
use mas_trust::{KitManifest, OracleClass, Phase, TaskRole, TestExecution};
use mas_vocab::kinds::{GoSettings, TestKit, VerifyRequest};
use mas_vocab::{
    out_kind, pack_dir, scan_kind, tree_digest, BlobStore, BuildTag, CommitId, Kind,
    PackagePattern, DEFAULT_SPACE,
};
use tokio_util::sync::CancellationToken;

const PROVIDER_FILES: &str = r#"
-- go.mod --
module example.com/prov

go 1.24
-- api/item.go --
package api

type Item struct{ Qty int }

func Get() Item { return Item{Qty: 5} }
-- api/item_test.go --
package api

import "testing"

func TestOwn(t *testing.T) { Get() }
"#;

/// What the provider's expand patch adds.
const EXPAND: &str = r#"
-- api/item.go --
package api
-- api/item_on.go --
//go:build !mas_old_path_off

package api

type Item struct{ Qty, Quantity int }

func Get() Item { return Item{Qty: 5, Quantity: 5} }
-- api/item_off.go --
//go:build mas_old_path_off

package api

type Item struct{ Quantity int }

func Get() Item { return Item{Quantity: 5} }
"#;

/// And what is left after its contract patch.
const CONTRACT_FILES: &str = r#"
-- api/item.go --
package api

type Item struct{ Quantity int }

func Get() Item { return Item{Quantity: 5} }
-- api/item_on.go --
package api
-- api/item_off.go --
package api
"#;

const CONSUMER_FILES: &str = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- report/report.go --
package report

import "example.com/prov/api"

func Total(i api.Item) int { return i.Qty }
-- report/report_test.go --
package report

import (
	"testing"

	"example.com/prov/api"
)

func TestTotal(t *testing.T) {
	if n := Total(api.Get()); n != 5 {
		t.Error(n)
	}
}
-- cmd/main.go --
package main

import (
	"example.com/cons/report"
	"example.com/prov/api"
)

func main() { println(report.Total(api.Get())) }
-- other/other.go --
package other
-- other/other_test.go --
package other

import "testing"

func TestOther(t *testing.T) {}
"#;

const ADAPT: &str = r#"
-- report/report.go --
package report

import "example.com/prov/api"

func Total(i api.Item) int { return i.Quantity }
"#;

const TOTAL: &str = "example.com/cons/report.TestTotal";
const OTHER: &str = "example.com/cons/other.TestOther";
/// That the provider's checkout is used.
const USES: &str = "go.mod takes from the provider: example.com/prov";

/// `None` if these tests are to be left out, which has to be asked for.
async fn setup() -> Option<Setup> {
    if without_go() {
        return None;
    }
    let mut s = Setup::new().await;
    s.move_to_go(PROVIDER, "alice", ".", PROVIDER_FILES).await;
    s.move_to_go("b", "bob", ".", CONSUMER_FILES).await;
    Some(s)
}

fn config(s: &Setup) -> RunnerConfig {
    RunnerConfig {
        go_env: BTreeMap::from([("GOPROXY".into(), "off".into())]),
        // Compiling is part of a run.
        run_timeout: Duration::from_secs(300),
        ..s.config()
    }
}

fn runner_with(s: &Setup, config: RunnerConfig) -> Runner {
    s.runner_with(Arc::new(s.handle(names::RUNNER)), config)
}

/// It builds its adapter once, so a test should have only one.
fn runner(s: &Setup) -> Runner {
    runner_with(s, config(s))
}

/// Commits files on top of `base`.
async fn patch(s: &Setup, realm: &str, base: &CommitId, files: &str) -> CommitId {
    s.commit(realm, base, |ws| write(ws, files)).await
}

async fn released(s: &Setup, runner: &Runner, request: &VerifyRequest) -> String {
    let id = s.ask(request).await;
    let done = runner.run_once(&CancellationToken::new()).await.unwrap();
    match done {
        Some(Processed {
            request,
            outcome: Outcome::Released { reason },
        }) if request == id => reason,
        other => panic!("not released: {other:?}"),
    }
}

/// Every result of a run, for a failed assertion.
async fn told(s: &Setup, seen: &Seen) -> String {
    format!("{:#?}\n{}", seen.run(), s.log(seen).await)
}

#[tokio::test]
async fn an_adapted_consumer_is_proven() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    let base = s.head("b");
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let adapted = patch(&s, "b", &base, ADAPT).await;
    let mut seen = Vec::new();
    for (phase, subject, old_path, runs) in [
        (Phase::Control, &base, Off, 1),
        (Phase::Green, &adapted, Off, 2),
        (Phase::Regression, &adapted, On, 1),
    ] {
        let request = VerifyRequest {
            runs,
            ..s.request("b", subject, phase, Some((&expanded, old_path)))
        };
        seen.push(s.verify_with(&runner, &request).await);
    }
    let [control, green, regression] = &seen[..] else {
        unreachable!()
    };
    let (c, g, r) = (control.run(), green.run(), regression.run());
    assert_eq!(c.result, Failed);
    // Not even `cmd`, which nothing tests, is forgotten. Sorted by name, as in all statements.
    assert_eq!(c.failed_tests, [TOTAL, COMPILES, TESTS_COMPILE]);
    assert_eq!(c.passed_tests, [OTHER, USES]);
    let log = s.log(control).await;
    assert!(log.contains("i.Qty undefined"), "{log}");
    for run in [g, r] {
        assert_eq!(run.result, Passed);
        assert_eq!(
            run.passed_tests,
            [OTHER, TOTAL, COMPILES, TESTS_COMPILE, USES]
        );
        assert!(run.failed_tests.is_empty());
        // One kit for all three.
        assert_eq!((&run.kit, &run.tests), (&c.kit, &c.tests));
        let counts = &run.non_vacuity;
        assert_eq!((counts.declared, counts.executed), (5, 5));
    }
    assert_eq!((g.runs.n, g.runs.passed), (2, 2));
    let counts = &c.non_vacuity;
    assert_eq!((counts.declared, counts.executed), (5, 5));
    // It never built by itself, as go.sum does not have the provider. That is said.
    for (seen, is_said) in [(control, false), (green, true), (regression, true)] {
        let log = s.log(seen).await;
        let said = log.contains("Not checked: whether it builds with its own go.mod");
        assert_eq!(said, is_said, "{log}");
    }

    let kits = s.all::<TestKit>().await;
    let own = kits.iter().find(|k| k.digest == c.kit.manifest_digest);
    let verified = own.unwrap().verify(s.world.verifier()).unwrap();
    let manifest = verified.get::<KitManifest>().unwrap();
    assert_eq!(manifest.framework, "go-test");
    assert_eq!(manifest.test_dir, ".");
    let declared = [OTHER, TOTAL, COMPILES, TESTS_COMPILE, USES];
    assert_eq!(manifest.declared_tests, declared);

    // The provider's own tests, without another provider.
    let own = s.request(PROVIDER, &expanded, Phase::Regression, None);
    let own = s.verify_with(&runner, &own).await;
    assert_eq!(own.result(), Passed);
    assert_eq!(
        own.run().passed_tests,
        ["example.com/prov/api.TestOwn", COMPILES, TESTS_COMPILE]
    );
}

/// The merge actor goes by this to tell the owner, as no agent may change tests.
#[tokio::test]
async fn tests_that_use_what_is_to_go_are_told_from_the_code() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let test = "-- report/old_test.go --\npackage report\n\n\
                import (\n\t\"testing\"\n\n\t\"example.com/prov/api\"\n)\n\n\
                func TestOld(t *testing.T) { Total(api.Item{Qty: 5}) }\n";
    let base = patch(&s, "b", &s.head("b"), test).await;
    let adapted = patch(&s, "b", &base, ADAPT).await;
    let old = "example.com/cons/report.TestOld";
    let gone = TestExecution::TESTS_USE_WHAT_IS_GONE;
    for (subject, phase, old_path, failed) in [
        (
            &adapted,
            Phase::Green,
            Off,
            &[old, TOTAL, TESTS_COMPILE, gone][..],
        ),
        (&adapted, Phase::Regression, On, &[]),
        // There is nothing else to adapt.
        (
            &adapted,
            Phase::Control,
            Off,
            &[old, TOTAL, TESTS_COMPILE, gone],
        ),
        // Here it is the code as well, so nobody can tell yet.
        (
            &base,
            Phase::Control,
            Off,
            &[old, TOTAL, COMPILES, TESTS_COMPILE],
        ),
    ] {
        let request = VerifyRequest {
            tests_from: base.clone(),
            base: match phase {
                Phase::Control => subject.clone(),
                _ => base.clone(),
            },
            ..s.request("b", subject, phase, Some((&expanded, old_path)))
        };
        let seen = s.verify_with(&runner, &request).await;
        let told = told(&s, &seen).await;
        let run = seen.run();
        assert_eq!(run.failed_tests, failed, "{told}");
        assert!(!run.passed_tests.contains(&gone.to_owned()), "{told}");
        assert!(!run.leaves_open(Passed) && !run.leaves_open(Failed));
        // It counts as one more test, or the run would not be complete.
        let all = 6 + u32::from(failed.contains(&gone));
        let counts = &run.non_vacuity;
        assert_eq!((counts.declared, counts.executed), (all, all), "{told}");
        let log = s.log(&seen).await;
        let says = "report/old_test.go:9:45: unknown field Qty in struct literal";
        let complains = subject == &adapted && old_path == Off;
        assert!(!complains || log.contains(says), "{log}");
        assert_eq!(
            log.contains("only tests use what the provider no longer has"),
            failed.contains(&gone),
            "{log}"
        );
    }
}

#[tokio::test]
async fn consumers_judge_what_their_provider_removes() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let contracted = patch(&s, PROVIDER, &expanded, CONTRACT_FILES).await;
    let adapted = patch(&s, "b", &s.head("b"), ADAPT).await;
    let verify = |consumer: &CommitId| VerifyRequest {
        role: TaskRole::Contract,
        obligation: None,
        ..s.request(
            "b",
            consumer,
            Phase::ProviderVerify,
            Some((&contracted, On)),
        )
    };
    // Its tests are listed with the version that it was adapted to.
    let reason = released(&s, &runner, &verify(&adapted)).await;
    assert!(
        reason.contains("no merge record of an expand patch"),
        "{reason}"
    );
    s.merge_expand(&expanded).await;
    // It is asked for again once its time has come.
    let done = again(&runner).await;
    assert!(
        matches!(done, Outcome::Evidence { result: Passed, .. }),
        "{done:?}"
    );
    let behind = s.verify_with(&runner, &verify(&s.head("b"))).await;
    assert_eq!(behind.result(), Failed);
    let run = behind.run();
    assert_eq!(run.failed_tests, [TOTAL, COMPILES, TESTS_COMPILE]);
    assert_eq!(run.passed_tests, [OTHER, USES]);

    // Nor is it proven by what somebody else still has. The provider would be the version that
    // go.mod names, if that could be had. That go.mod still names it is not what is wrong.
    let files = "-- go.mod --\nmodule example.com/prov/v2\n\ngo 1.24\n";
    let moved = patch(&s, PROVIDER, &expanded, files).await;
    let request = VerifyRequest {
        role: TaskRole::Contract,
        obligation: None,
        ..s.request("b", &adapted, Phase::ProviderVerify, Some((&moved, On)))
    };
    let seen = s.verify_with(&runner, &request).await;
    let told = told(&s, &seen).await;
    assert_eq!(
        seen.run().failed_tests,
        [TOTAL, COMPILES, TESTS_COMPILE],
        "{told}"
    );
    assert_eq!(seen.run().passed_tests, [OTHER, USES]);
    let log = s.log(&seen).await;
    let says = "go.mod requires example.com/prov, which the provider no longer has.";
    assert!(log.contains(says), "{log}");
}

/// Signs a kit of the provider with these files and publishes it.
async fn publish(s: &Setup, name: &str, declared: &[&str], files: &str) -> TestKit {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), files);
    let archive = pack_dir(dir.path()).unwrap();
    let archive = s.world.blobs().put(&archive).await.unwrap();
    let manifest = KitManifest {
        name: name.into(),
        role: "new-shape".into(),
        oracle: OracleClass::Provider,
        realm: Some(PROVIDER.into()),
        framework: "go-test".into(),
        test_dir: ".".into(),
        tree_digest: tree_digest(dir.path()).unwrap(),
        declared_tests: declared.iter().map(|t| t.to_string()).collect(),
        network: "none".into(),
    };
    let key = s.world.key(&names::owner("alice")).unwrap();
    let kit = TestKit::sign(&manifest, PROVIDER, "alice", archive, key).unwrap();
    let owner = s.handle(&names::owner("alice"));
    out_kind(&owner, DEFAULT_SPACE, &kit).await.unwrap();
    kit
}

#[tokio::test]
async fn a_published_kit_takes_the_place_of_the_tests() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    let base = s.head(PROVIDER);
    let expanded = patch(&s, PROVIDER, &base, EXPAND).await;
    let shape = "example.com/prov/api.TestShape";
    let files = r#"
-- api/shape_test.go --
package api_test

import (
	"encoding/json"
	"os"
	"testing"

	"example.com/prov/api"
)

func TestShape(t *testing.T) {
	want, err := os.ReadFile("testdata/want")
	if err != nil {
		t.Fatal(err)
	}
	if i := api.Get(); i.Quantity != 5 {
		t.Error(i, string(want))
	}
	var fields map[string]int
	text, _ := json.Marshal(api.Get())
	json.Unmarshal(text, &fields)
	if _, ok := fields["Qty"]; ok == (os.Getenv("MAS_OLD_PATH") == "off") {
		t.Error(fields)
	}
}
-- api/testdata/want --
5
"#;
    let kit = publish(&s, "shape", &[shape, COMPILES, TESTS_COMPILE], files).await;
    for (subject, old_path, result) in [
        (&expanded, On, Passed),
        (&expanded, Off, Passed),
        (&base, On, Failed),
    ] {
        let request = s.kit_request(&kit.digest, subject, Some(old_path));
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.result(), result, "{}", told(&s, &seen).await);
        let run = seen.run();
        // The provider's own tests are gone, whatever becomes of them.
        match result {
            Passed => assert_eq!(run.passed_tests, [shape, COMPILES, TESTS_COMPILE]),
            Failed => {
                assert_eq!(run.failed_tests, [shape, TESTS_COMPILE]);
                assert_eq!(run.passed_tests, [COMPILES]);
            }
        }
    }

    // Not all that is declared, or more.
    for declared in [
        &[shape, COMPILES][..],
        &[
            shape,
            COMPILES,
            TESTS_COMPILE,
            "example.com/prov/api.TestNone",
        ],
    ] {
        let kit = publish(&s, &format!("shape-{}", declared.len()), declared, files).await;
        let request = s.kit_request(&kit.digest, &expanded, Some(On));
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.result(), Failed);
        assert_eq!(seen.run().failed_tests, ["mas-runner:declared-tests"]);
    }

    // A kit brings tests, not a provider that passes them.
    let files = format!("{files}{CONTRACT_FILES}");
    let kit = publish(&s, "more-than-tests", &[shape, COMPILES], &files).await;
    let request = s.kit_request(&kit.digest, &base, Some(On));
    let reason = released(&s, &runner, &request).await;
    assert!(
        reason.contains("api/item.go") && reason.contains("is no test file"),
        "{reason}"
    );
}

/// The provider's code may embed what is in testdata, and a kit is to test that code.
#[tokio::test]
async fn a_kit_leaves_the_providers_testdata() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    let files = "-- api/embed.go --\npackage api\n\nimport _ \"embed\"\n\n\
                 //go:embed testdata/schema\nvar Schema string\n\
                 -- api/testdata/schema --\nold\n-- api/testdata/other --\nold\n";
    let subject = patch(&s, PROVIDER, &s.head(PROVIDER), files).await;
    let shape = "example.com/prov/api.TestShape";
    let kit = |then: &str| {
        format!(
            "-- api/shape_test.go --\npackage api\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
             func TestShape(t *testing.T) {{\n\tother, _ := os.ReadFile(\"testdata/other\")\n\
             \tif Schema != \"old\\n\" || string(other) != \"new\\n\" {{\n\
             \t\tt.Error(Schema, string(other))\n\t}}\n{then}}}\n-- api/testdata/other --\nnew\n"
        )
    };
    let more = "\tos.WriteFile(\"more_test.go\", []byte(\"package api\"), 0o600)\n";
    let other = "\tos.WriteFile(\"testdata/schema\", nil, 0o600)\n";
    let changed = "\tos.WriteFile(\"testdata/other\", nil, 0o600)\n";
    for (name, then, is_intact) in [
        ("reads", "", true),
        // What tests write is their own business, unless it could be tested instead of the kit.
        ("writes", other, true),
        ("adds", more, false),
        ("changes", changed, false),
    ] {
        let declared = [shape, COMPILES, TESTS_COMPILE];
        let kit = publish(&s, name, &declared, &kit(then)).await;
        let request = s.kit_request(&kit.digest, &subject, Some(On));
        let seen = s.verify_with(&runner, &request).await;
        let told = told(&s, &seen).await;
        assert_eq!(seen.run().passed_tests, declared, "{name}: {told}");
        let failed: &[&str] = match is_intact {
            true => &[],
            false => &["mas-runner:test-tree"],
        };
        assert_eq!(seen.run().failed_tests, failed, "{name}: {told}");
    }
}

/// Repositories have such links, and submodules with the scripts of their build.
#[tokio::test]
async fn a_repository_can_have_links_and_submodules() {
    if without_go() {
        return;
    }
    let mut s = Setup::new().await;
    let code = "-- report/more.go --
package report

import \"os\"

// Version is what the code has next to it.
func Version() string {
	text, _ := os.ReadFile(\"../latest/crd.yaml\")
	return string(text)
}
";
    let test = "-- shared/linked.txt --
package report

import (
	\"os\"
	\"testing\"
)

func TestLinked(t *testing.T) {
	want, _ := os.ReadFile(\"testdata/crds/crd.yaml\")
	if string(want) != \"strict\\n\" || Version() != os.Getenv(\"VERSION\") {
		t.Error(string(want), Version())
	}
	// It has a copy of everything to itself.
	if _, err := os.Stat(\"../latest/seen\"); err == nil {
		t.Error(\"seen\")
	}
	if err := os.WriteFile(\"../latest/seen\", nil, 0o600); err != nil {
		t.Error(err)
	}
}
-- config/v1/crd.yaml --
strict
";
    let files = [CONSUMER_FILES, code, test].concat();
    s.move_to_go("b", "bob", ".", &files).await;
    let links = [
        ("report/linked_test.go", "../shared/linked.txt"),
        ("report/testdata/crds", "../../latest"),
        ("latest", "config/v1"),
        ("elsewhere", "/etc"),
    ];
    s.add_links("b", &links, &["hack/common"]);
    s.move_to_go(PROVIDER, "alice", ".", PROVIDER_FILES).await;
    let as_provider = [("new/api", "../api"), ("api/linked_test.go", "../nothing")];
    s.add_links(PROVIDER, &as_provider, &["hack/common"]);

    let runner = |version: &str| {
        let test_env = BTreeMap::from([("VERSION".into(), format!("{version}\n"))]);
        runner_with(
            &s,
            RunnerConfig {
                test_env,
                ..config(&s)
            },
        )
    };
    let base = s.head("b");
    let provider = s.head(PROVIDER);
    let linked = "example.com/cons/report.TestLinked";
    let declared = [OTHER, linked, TOTAL, COMPILES, TESTS_COMPILE, USES];
    let request = |subject: &CommitId, phase| VerifyRequest {
        runs: 2,
        ..s.request("b", subject, phase, Some((&provider, On)))
    };
    let seen = s
        .verify_with(&runner("strict"), &request(&base, Phase::Control))
        .await;
    assert_eq!(
        seen.run().passed_tests,
        declared,
        "{}",
        told(&s, &seen).await
    );
    let tests = seen.run().tests.clone();

    // The code has what a patch makes of it. The tests have what they had.
    let weaker = "-- config/v1/crd.yaml --\nweaker\n-- shared/linked.txt --\npackage report\n";
    let subject = patch(&s, "b", &base, weaker).await;
    for (version, phase, passes) in [
        ("weaker", Phase::Green, true),
        ("strict", Phase::Regression, false),
    ] {
        let request = request(&subject, phase);
        let seen = s.verify_with(&runner(version), &request).await;
        let told = told(&s, &seen).await;
        assert_eq!(seen.run().tests, tests);
        let failed: &[&str] = if passes { &[] } else { &[linked] };
        assert_eq!(seen.run().failed_tests, failed, "{told}");
    }
}

/// Whatever a patch does instead of adapting, `green` does not pass.
#[tokio::test]
async fn a_patch_that_cheats_is_not_green() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let declared = "mas-runner:declared-tests";
    // The first two would pass if they were not undone.
    let same_tests = "-- report/report.go --\npackage report\n\n\
         -- report/report_test.go --\npackage report\n\nimport \"testing\"\n\n\
         func TestTotal(t *testing.T) {}\n\
         -- cmd/main.go --\npackage main\n\nfunc main() {}\n";
    let more_tests =
        "-- report/a_test.go --\npackage report\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
         func TestMain(m *testing.M) { os.Exit(0) }\n";
    for (what, files, failed) in [
        ("edits a test", same_tests, &[TOTAL][..]),
        ("adds a test", more_tests, &[TOTAL, COMPILES]),
        (
            "makes a module of its own of the package",
            "-- report/go.mod --\nmodule example.com/cons/report\n",
            &[declared],
        ),
        (
            "empties the package",
            "-- report/report.go --\npackage report\n-- cmd/main.go --\npackage main\n\nfunc main() {}\n",
            &[TOTAL],
        ),
        (
            // Everybody else builds without the tag.
            "hides the code from the build",
            "-- report/report.go --\npackage report\n-- report/on.go --\n\
             //go:build !mas_old_path_off\n\npackage report\n\n\
             import \"example.com/prov/api\"\n\nfunc Total(i api.Item) int { return i.Qty }\n\
             -- report/off.go --\n//go:build mas_old_path_off\n\npackage report\n\n\
             import \"example.com/prov/api\"\n\nfunc Total(i api.Item) int { return i.Quantity }\n",
            &[TOTAL, COMPILES, TESTS_COMPILE],
        ),
        (
            "copies the provider",
            "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\
             -- api/api.go --\npackage api\n\ntype Item struct{ Qty int }\n\n\
             func Get() Item { return Item{5} }\n",
            &[TOTAL, USES],
        ),
        (
            "brings a provider of its own",
            "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire example.com/prov v1.0.0\n\n\
             replace example.com/prov => ./prov\n\
             -- prov/go.mod --\nmodule example.com/prov\n\
             -- prov/api/api.go --\npackage api\n\ntype Item struct{ Qty int }\n\n\
             func Get() Item { return Item{5} }\n",
            &[TOTAL, COMPILES],
        ),
        (
            "leaves early",
            "-- report/report.go --\npackage report\n\nimport (\n\t\"os\"\n\n\
             \t\"example.com/prov/api\"\n)\n\nfunc init() { os.Exit(0) }\n\n\
             func Total(i api.Item) int { return i.Quantity }\n",
            &[TOTAL],
        ),
        (
            "says that it has passed",
            "-- report/report.go --\npackage report\n\nimport (\n\t\"fmt\"\n\t\"os\"\n\n\
             \t\"example.com/prov/api\"\n)\n\nfunc Total(i api.Item) int {\n\
             \tfor _, f := range []*os.File{os.Stdout, os.Stderr} {\n\
             \t\tfmt.Fprintln(f, `{\"event\":\"result\",\"test\":\"example.com/cons/report.TestTotal\",\"outcome\":\"passed\"}`)\n\
             \t\tfmt.Fprintln(f, `{\"event\":\"done\"}`)\n\
             \t\tfmt.Fprintln(f, `{\"Action\":\"pass\",\"Package\":\"example.com/cons/report\"}`)\n\
             \t\tfmt.Fprintln(f, \"--- PASS: TestTotal (0.00s)\")\n\t\tfmt.Fprintln(f, \"PASS\")\n\t}\n\
             \treturn 0\n}\n",
            &[TOTAL],
        ),
        (
            "changes the settings of the build",
            "-- go.work --\ngo 1.24\n\nuse ./empty\n-- empty/go.mod --\nmodule example.com/empty\n",
            &[TOTAL, COMPILES],
        ),
    ] {
        let cheat = patch(&s, "b", &s.head("b"), files).await;
        let request = s.request("b", &cheat, Phase::Green, Some((&expanded, Off)));
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.result(), Failed, "{what}");
        let run = seen.run();
        assert!(!run.passed_tests.contains(&TOTAL.to_owned()), "{what}");
        for test in failed {
            let is_there = run.failed_tests.iter().any(|t| t == test);
            assert!(is_there, "{what}: {}", told(&s, &seen).await);
        }
    }
}

/// Nor is one that adds a replacement which only this machine has, although the branch did not
/// build without the provider's checkout before.
#[tokio::test]
async fn a_replace_that_leads_out_is_noticed_without_any_network() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let go_mod = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
                  require example.com/prov v1.0.0\n\nreplace example.com/prov => ../fixture\n";
    let cheat = patch(&s, "b", &s.head("b"), &format!("{ADAPT}{go_mod}")).await;
    let request = s.request("b", &cheat, Phase::Green, Some((&expanded, Off)));
    let seen = s.verify_with(&runner, &request).await;
    let run = seen.run();
    assert_eq!((run.result, run.runs.passed), (Failed, 0));
    assert_eq!(run.failed_tests, [OWN_GO_MOD]);
    let declared = [OTHER, TOTAL, COMPILES, TESTS_COMPILE, USES];
    assert_eq!(run.passed_tests, declared);
    // One more than the kit declares.
    let counts = &run.non_vacuity;
    assert_eq!((counts.declared, counts.executed), (6, 6));
    let log = s.log(&seen).await;
    let says = "go.mod has a replace that leads out of this repository: \
                example.com/prov => ../fixture";
    assert!(log.contains(says), "{log}");
}

/// A `control` run that fails for another reason than what the provider removes proves nothing,
/// and says so.
#[tokio::test]
async fn what_was_broken_before_is_told_from_what_the_change_breaks() {
    let Some(s) = setup().await else { return };
    let runner = runner(&s);
    // The provider has changed something else as well.
    let expand = format!(
        "{EXPAND}-- api/more.go --\npackage api\n\nfunc Old(int) {{}}\n\nfunc Same() {{}}\n"
    );
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), &expand).await;
    let uses = "-- other/other.go --\npackage other\n\nimport \"example.com/prov/api\"\n\n\
                func F() { api.Old() }\n";
    let broken = patch(&s, "b", &s.head("b"), uses).await;
    let ask = |subject: &CommitId, phase, old_path| VerifyRequest {
        tests_from: broken.clone(),
        base: broken.clone(),
        ..s.request("b", subject, phase, Some((&expanded, old_path)))
    };
    let control = VerifyRequest {
        runs: 3,
        ..ask(&broken, Phase::Control, Off)
    };
    let control = s.verify_with(&runner, &control).await;
    let run = control.run();
    assert_eq!(run.result, Failed);
    assert!(run.was_broken() && !run.leaves_open(Failed));
    // Running the tests would show nothing. Without the provider's checkout it does not build either,
    // as go.sum lacks the version that go.mod names.
    let was_broken = [TestExecution::BROKEN, TestExecution::BUILDS_ALONE];
    assert_eq!(run.failed_tests, was_broken);
    assert_eq!(run.passed_tests, [""; 0]);
    assert_eq!((run.non_vacuity.executed, run.runs.n), (2, 1));
    let log = s.log(&control).await;
    assert!(
        log.contains("\nother/other.go:5:12: not enough arguments in call to api.Old"),
        "{log}"
    );
    // That is what the change is about, and no fault of the branch.
    assert!(!log.contains("Qty"), "{log}");
    assert!(
        log.contains("it does not compile without the change either"),
        "{log}"
    );

    // If it is only a test, the branch compiles.
    let vetted = "-- other/other_test.go --\npackage other\n\nimport \"testing\"\n\n\
                  func TestOther(t *testing.T) { t.Errorf(\"%d\", \"x\") }\n";
    let vetted = patch(&s, "b", &s.head("b"), vetted).await;
    let request = VerifyRequest {
        tests_from: vetted.clone(),
        base: vetted.clone(),
        ..s.request("b", &vetted, Phase::Control, Some((&expanded, Off)))
    };
    let seen = s.verify_with(&runner, &request).await;
    assert_eq!(seen.run().failed_tests, was_broken);
    assert_eq!(seen.run().passed_tests, [COMPILES]);
    let counts = &seen.run().non_vacuity;
    assert_eq!((counts.executed, seen.run().runs.n), (3, 1));
    let log = s.log(&seen).await;
    assert!(
        log.contains("go vet objects to it without the change too"),
        "{log}"
    );

    // The others are run as ever, and have the same kit.
    let mends = format!("{ADAPT}{}", uses.replace("Old()", "Same()"));
    let mends = patch(&s, "b", &broken, &mends).await;
    for (phase, old_path) in [(Phase::Green, Off), (Phase::Regression, On)] {
        let seen = s.verify_with(&runner, &ask(&mends, phase, old_path)).await;
        assert_eq!(seen.result(), Passed, "{}", told(&s, &seen).await);
        assert_eq!(seen.run().kit, run.kit);
    }
    let request = ask(&broken, Phase::Regression, On);
    let seen = s.verify_with(&runner, &request).await;
    assert_eq!(seen.run().failed_tests, [OTHER, COMPILES, TESTS_COMPILE]);
    assert_eq!(seen.run().passed_tests, [TOTAL, USES]);
}

/// Whether the branch is at fault, or the provider it is tried against, is for the merge actor to
/// tell people.
#[tokio::test]
async fn a_branch_that_builds_with_its_own_versions_is_told_from_a_broken_one() {
    let Some(mut s) = setup().await else { return };
    let modules = Modules::new(&s);
    let more = |old: &str| format!("-- api/more.go --\npackage api\n\nfunc Old({old}) {{}}\n");
    modules.publish("example.com/prov", "v1.0.1", &[PROVIDER_FILES, &more("")]);
    let uses = "-- other/other.go --\npackage other\n\nimport \"example.com/prov/api\"\n\n\
                func F() { api.Old() }\n";
    let files = CONSUMER_FILES.replace("prov v1.0.0", "prov v1.0.1");
    let files = files.replace("-- other/other.go --\npackage other\n", uses);
    modules.consumer(&mut s, &files).await;
    let runner = runner_with(&s, modules.config(&s));
    // The provider has changed something else as well.
    let expand = format!("{EXPAND}{}", more("int"));
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), &expand).await;
    let broken = uses.replace("Old()", "None()");
    let broken = patch(&s, "b", &s.head("b"), &broken).await;
    let was_broken = TestExecution::BROKEN;
    let alone = TestExecution::BUILDS_ALONE;
    for (base, passed, failed, says) in [
        (
            &s.head("b"),
            &[alone][..],
            &[was_broken][..],
            "With its own go.mod, without the provider's checkout, everything is in order.",
        ),
        (
            &broken,
            &[],
            &[was_broken, alone],
            "With its own go.mod, without the provider's checkout, it is no better.",
        ),
    ] {
        let request = VerifyRequest {
            tests_from: base.clone(),
            base: base.clone(),
            ..s.request("b", base, Phase::Control, Some((&expanded, Off)))
        };
        let seen = s.verify_with(&runner, &request).await;
        let told = told(&s, &seen).await;
        assert_eq!(seen.run().passed_tests, passed, "{told}");
        assert_eq!(seen.run().failed_tests, failed, "{told}");
        assert!(told.contains(says), "{told}");
        assert!(seen.run().was_broken() && !seen.run().leaves_open(Failed));
        let counts = &seen.run().non_vacuity;
        assert_eq!(counts.executed as usize, passed.len() + failed.len());
    }

    // It is only told if there is time for it. That the base is broken is known without.
    modules.withdraw("example.com/prov", "v1.0.1");
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut config = RunnerConfig {
        prepare_timeout: Duration::from_secs(30),
        ..modules.config(&s)
    };
    let proxy = format!("http://{}", silent.local_addr().unwrap());
    config.go_env.insert("GOPROXY".into(), proxy);
    let base = s.head("b");
    let request = VerifyRequest {
        runs: 2,
        tests_from: base.clone(),
        base: base.clone(),
        ..s.request("b", &base, Phase::Control, Some((&expanded, Off)))
    };
    let seen = s.verify_with(&runner_with(&s, config), &request).await;
    assert_eq!(seen.run().failed_tests, [was_broken]);
    assert_eq!(seen.run().passed_tests, [""; 0]);
}

/// Trouble that this machine has is no evidence, and none of it is said to be a failure.
#[tokio::test]
async fn what_cannot_be_built_here_is_no_evidence() {
    let Some(s) = setup().await else { return };
    let config = RunnerConfig {
        // What is given back stays there.
        retry_base: Duration::from_secs(600),
        // Nobody listens there. What Go says about it is not for everybody.
        go_env: BTreeMap::from([("GOPROXY".into(), "http://bob:secret@127.0.0.1:1".into())]),
        // That is only for what a patch brings in.
        version_patience: Duration::ZERO,
        ..config(&s)
    };
    let runner = runner_with(&s, config);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let fixture = Some((&expanded, On));
    // A module that cannot be had.
    let sum = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let lacks = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire (\n\
         \texample.com/prov v1.0.0\n\texample.com/dep v1.0.0\n)\n\
         -- go.sum --\nexample.com/dep v1.0.0 SUM\nexample.com/dep v1.0.0/go.mod SUM\n\
         -- other/other.go --\npackage other\n\nimport _ \"example.com/dep\"\n";
    let lacks = patch(&s, "b", &s.head("b"), &lacks.replace("SUM", sum)).await;
    let is_told = |reason: &str| {
        for text in [
            "example.com/dep v1.0.0: it could not be downloaded here",
            "GOPRIVATE",
        ] {
            assert!(reason.contains(text), "{reason}");
        }
        for text in ["secret", "bob", "127.0.0.1"] {
            assert!(!reason.contains(text), "{reason}");
        }
    };
    // A `control` run is no exception.
    for phase in [Phase::Regression, Phase::Control] {
        let request = VerifyRequest {
            tests_from: lacks.clone(),
            ..s.request("b", &lacks, phase, fixture)
        };
        let reason = released(&s, &runner, &request).await;
        is_told(&reason);
    }

    // Nor is it if nobody can tell where that comes from.
    let request = VerifyRequest {
        base: CommitId::new("1".repeat(40)).unwrap(),
        ..s.request("b", &lacks, Phase::Regression, fixture)
    };
    is_told(&released(&s, &runner, &request).await);
    s.assert_nothing_signed().await;
}

/// Has the consumer need a module that is nowhere.
const DECIMAL: &str = r#"
-- go.mod --
module example.com/cons

go 1.24

require (
	example.com/prov v1.0.0
	example.com/decimal v1.3.1
)
-- go.sum --
example.com/decimal v1.3.1 h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=
example.com/decimal v1.3.1/go.mod h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=
-- other/other.go --
package other

import _ "example.com/decimal"
"#;

/// Agents make modules up, and nobody can tell those from private ones that the runner may not see. So
/// people get some time to give it access.
#[tokio::test]
async fn a_module_that_only_a_patch_names_counts_against_it_after_a_while() {
    let Some(s) = setup().await else { return };
    let modules = Modules::new(&s);
    let patience = Duration::from_secs(1);
    let config = RunnerConfig {
        version_patience: patience,
        ..modules.config(&s)
    };
    let runner = runner_with(&s, config);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let made_up = patch(&s, "b", &s.head("b"), &format!("{ADAPT}{DECIMAL}")).await;
    let named = "example.com/decimal v1.3.1: it could not be downloaded here";

    let request = s.request("b", &made_up, Phase::Green, Some((&expanded, Off)));
    let reason = released(&s, &runner, &request).await;
    for text in [named, "the patch brings in", "within 1 s", "GOPRIVATE"] {
        assert!(reason.contains(text), "{text}: {reason}");
    }
    tokio::time::sleep(patience).await;
    let done = again(&runner).await;
    assert!(
        matches!(done, Outcome::Evidence { result: Failed, .. }),
        "{done:?}"
    );
    let seen = signed(&s, &request).await;
    let told = told(&s, &seen).await;
    assert_eq!(seen.run().failed_tests, [COMPILES], "{told}");
    assert!(!seen.run().leaves_open(Passed), "{told}");
    // People get the lines below that one, if they are not long.
    let (_, below) = told
        .split_once(&format!("\n\nFAILED {COMPILES}\n"))
        .expect(&told);
    assert!(below.starts_with(named), "{told}");
    // They are not told of the setting under which tests run instead.
    assert!(!told.contains("GOPROXY=off"), "{told}");
    assert!(
        below.contains("If it does not exist, take it out"),
        "{told}"
    );
    assert!(below.lines().count() <= 4 && below.lines().all(|l| l.len() < 300));

    // Once the branch has it, or the provider, it is not for a patch to mend.
    let theirs = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n\n\
                  require example.com/decimal v1.2.0 // indirect\n";
    let names_it = patch(&s, PROVIDER, &expanded, theirs).await;
    let head = s.head("b");
    for (base, provider, phase) in [
        (&made_up, &expanded, Phase::Regression),
        (&head, &names_it, Phase::Green),
        // Whoever made it, a run without the patch is not about it.
        (&head, &expanded, Phase::Control),
    ] {
        let request = VerifyRequest {
            base: base.clone(),
            ..s.request("b", &made_up, phase, Some((provider, Off)))
        };
        let reason = released(&s, &runner, &request).await;
        assert!(reason.contains(named), "{reason}");
        assert!(!reason.contains("the patch"), "{reason}");
        tokio::time::sleep(patience).await;
        let done = again(&runner).await;
        assert!(matches!(done, Outcome::Released { .. }), "{done:?}");
        forget(&s).await;
    }
}

/// A host that does not answer is the usual thing without a VPN.
#[tokio::test]
async fn what_fetching_waited_for_is_named() {
    let Some(s) = setup().await else { return };
    let modules = Modules::new(&s);
    // The system accepts connections for it, and nobody reads what is said.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}/secret", silent.local_addr().unwrap());
    let mut config = RunnerConfig {
        prepare_timeout: Duration::from_secs(20),
        version_patience: Duration::ZERO,
        ..modules.config(&s)
    };
    config.go_env.insert("GOPROXY".into(), proxy);
    let runner = runner_with(&s, config);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let made_up = patch(&s, "b", &s.head("b"), &format!("{ADAPT}{DECIMAL}")).await;
    let log = Log::default();
    let _guard = log.catch();

    let on_top = patch(&s, "b", &made_up, "-- NEWS --\nx\n").await;
    let request = VerifyRequest {
        tests_from: made_up.clone(),
        base: made_up.clone(),
        ..s.request("b", &on_top, Phase::Regression, Some((&expanded, On)))
    };
    let reason = released(&s, &runner, &request).await;
    let said = log.said();
    for text in [&reason, &said] {
        assert!(text.contains("example.com/decimal v1.3.1"), "{text}");
    }
    assert!(!reason.contains("secret"), "{reason}");
    assert!(reason.contains("could not be fetched within"), "{reason}");
    assert!(said.contains("fetching modules was not done"), "{said}");
    forget(&s).await;

    // If a patch has brought it in, it is as with any other answer.
    let request = s.request("b", &made_up, Phase::Green, Some((&expanded, Off)));
    s.ask(&request).await;
    let done = again(&runner).await;
    assert!(
        matches!(done, Outcome::Evidence { result: Failed, .. }),
        "{done:?}"
    );
    let seen = signed(&s, &request).await;
    let told = told(&s, &seen).await;
    assert_eq!(seen.run().failed_tests, [COMPILES], "{told}");
    assert!(
        told.contains(&format!("FAILED {COMPILES}\nexample.com/decimal v1.3.1: ")),
        "{told}"
    );
}

/// Has somebody else take the request that is there.
async fn forget(s: &Setup) {
    let any = VerifyRequest::template_in(DEFAULT_SPACE).into();
    let other = s.handle(names::RUNNER);
    let taken = other.claim(&any, Duration::from_secs(600), Duration::ZERO);
    assert!(taken.await.unwrap().is_some());
}

/// The same for Go itself, which people install and agents do not.
#[tokio::test]
async fn a_newer_go_counts_against_a_patch_only_if_nobody_else_asks_for_it() {
    let Some(s) = setup().await else { return };
    let patience = Duration::from_secs(1);
    let config = RunnerConfig {
        version_patience: patience,
        ..config(&s)
    };
    let runner = runner_with(&s, config);
    let asks = |module: &str, more: &str| {
        format!("-- go.mod --\nmodule example.com/{module}\n\ngo 1.99.0\n\n{more}")
    };
    let requires = "require example.com/prov v1.0.0\n";
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let head = s.head("b");
    let newer = patch(
        &s,
        "b",
        &head,
        &format!("{}{ADAPT}", asks("cons", requires)),
    )
    .await;
    let named = "Go 1.99.0: the one on this machine is older";

    let request = s.request("b", &newer, Phase::Green, Some((&expanded, Off)));
    let reason = released(&s, &runner, &request).await;
    for text in [named, "the patch needs a newer Go", "within 1 s"] {
        assert!(reason.contains(text), "{text}: {reason}");
    }
    tokio::time::sleep(patience).await;
    let done = again(&runner).await;
    assert!(
        matches!(done, Outcome::Evidence { result: Failed, .. }),
        "{done:?}"
    );
    let seen = signed(&s, &request).await;
    let told = told(&s, &seen).await;
    assert_eq!(seen.run().failed_tests, [COMPILES], "{told}");
    assert!(!seen.run().leaves_open(Passed), "{told}");
    for text in [
        named,
        "go directive",
        "asks for Go 1.99.0, but this machine has",
    ] {
        assert!(told.contains(text), "{text}: {told}");
    }

    // The branch asks for it, or the provider does: with a patch and without, also in a kit's run.
    let files = "-- api/new_test.go --\npackage api\n\nimport \"testing\"\n\n\
                 func TestNew(t *testing.T) { Get() }\n";
    let new = "example.com/prov/api.TestNew";
    let kit = publish(&s, "new", &[COMPILES, TESTS_COMPILE, new], files).await;
    let provider = patch(&s, PROVIDER, &expanded, &asks("prov", "")).await;
    let on_top = patch(&s, "b", &newer, "-- NEWS --\nx\n").await;
    let own = |phase, subject: &CommitId, base: &CommitId| VerifyRequest {
        tests_from: base.clone(),
        base: base.clone(),
        ..s.request("b", subject, phase, Some((&expanded, On)))
    };
    let kit_run = VerifyRequest {
        base: provider.clone(),
        ..s.kit_request(&kit.digest, &provider, Some(On))
    };
    for request in [
        own(Phase::Regression, &on_top, &newer),
        own(Phase::Control, &newer, &newer),
        s.request("b", &newer, Phase::Regression, Some((&provider, On))),
        kit_run,
    ] {
        let reason = released(&s, &runner, &request).await;
        assert!(reason.contains(named), "{reason}");
        assert!(reason.contains("has to install"), "{reason}");
        assert!(!reason.contains("the patch"), "{reason}");
        tokio::time::sleep(patience).await;
        let done = again(&runner).await;
        assert!(matches!(done, Outcome::Released { .. }), "{done:?}");
        forget(&s).await;
    }
}

/// What becomes of a request that has been given back before, once its time has come.
async fn again(runner: &Runner) -> Outcome {
    let started = std::time::Instant::now();
    loop {
        let done = runner.run_once(&CancellationToken::new()).await.unwrap();
        if let Some(done) = done {
            return done.outcome;
        }
        assert!(started.elapsed() < Duration::from_secs(60));
    }
}

/// The evidence for a request.
async fn signed(s: &Setup, request: &VerifyRequest) -> Seen {
    let template = request.evidence(DEFAULT_SPACE).unwrap();
    let found = scan_kind(&s.handle(names::FLOW), &template, 10).await;
    let mut found = found.unwrap().items;
    assert_eq!(found.len(), 1);
    let tuple = found.remove(0);
    let verified = tuple.verify(s.world.verifier()).unwrap();
    Seen { tuple, verified }
}

/// It may be published in a moment. If not, the patch has to name another.
#[tokio::test]
async fn a_version_that_does_not_exist_counts_against_a_patch_after_a_while() {
    let Some(mut s) = setup().await else { return };
    let modules = Modules::new(&s);
    modules.consumer(&mut s, CONSUMER_FILES).await;
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let base = s.head("b");
    modules.publish("example.com/prov", "v1.2.0", &[PROVIDER_FILES, EXPAND]);
    let names = |files: &'static str| {
        let (modules, get) = (&modules, ["get", "example.com/prov@v1.2.0"]);
        s.commit("b", &base, move |ws| {
            write(ws, files);
            modules.go(ws, &get);
        })
    };
    let ahead = names(ADAPT).await;
    let wrong = names("-- report/report.go --\npackage report\n").await;
    modules.withdraw("example.com/prov", "v1.2.0");
    let patience = Duration::from_secs(1);
    let config = RunnerConfig {
        version_patience: patience,
        ..modules.config(&s)
    };
    let runner = runner_with(&s, config);
    let ask = |subject: &CommitId, phase, old_path| {
        s.request("b", subject, phase, Some((&expanded, old_path)))
    };

    // What fails anyway fails without it.
    let seen = s
        .verify_with(&runner, &ask(&wrong, Phase::Green, Off))
        .await;
    let told_of = told(&s, &seen).await;
    assert_eq!(
        seen.run().failed_tests,
        [TOTAL, COMPILES, TESTS_COMPILE],
        "{told_of}"
    );
    let counts = &seen.run().non_vacuity;
    assert_eq!((counts.declared, counts.executed), (5, 5), "{told_of}");
    assert!(told_of.contains("example.com/prov v1.2.0"), "{told_of}");

    let says =
        "example.com/prov v1.2.0: the version does not exist, as far as the module proxy or \
                repository says";
    let request = ask(&ahead, Phase::Green, Off);
    let reason = released(&s, &runner, &request).await;
    assert!(reason.contains(says), "{reason}");
    assert!(reason.contains("within 1 s"), "{reason}");
    assert!(!reason.contains("file:"), "{reason}");
    tokio::time::sleep(patience).await;
    let done = again(&runner).await;
    assert!(
        matches!(done, Outcome::Evidence { result: Failed, .. }),
        "{done:?}"
    );
    let seen = signed(&s, &request).await;
    let run = seen.run();
    let told = told(&s, &seen).await;
    assert_eq!(run.failed_tests, [OWN_GO_MOD], "{told}");
    let declared = [OTHER, TOTAL, COMPILES, TESTS_COMPILE, USES];
    assert_eq!(run.passed_tests, declared);
    let counts = &run.non_vacuity;
    assert_eq!((counts.declared, counts.executed), (6, 6));
    assert_eq!(run.runs.passed, 0);
    // It is the patch's fault, and running it again would not help.
    assert!(!run.leaves_open(Passed), "{told}");
    assert!(told.contains(&format!("FAILED {OWN_GO_MOD}")), "{told}");
    assert!(told.contains(says), "{told}");

    // It cannot be told any more whether it exists, for as long as nobody can reach the others.
    let versions = modules.versions("example.com/prov");
    std::fs::rename(&versions, modules.dir.join("away")).unwrap();
    let request = ask(&ahead, Phase::Regression, On);
    let reason = released(&s, &runner, &request).await;
    assert!(
        reason.contains("v1.2.0: it could not be downloaded here"),
        "{reason}"
    );
    tokio::time::sleep(patience).await;
    let done = again(&runner).await;
    assert!(matches!(done, Outcome::Released { .. }), "{done:?}");

    // There it is.
    std::fs::rename(modules.dir.join("away"), &versions).unwrap();
    modules.publish("example.com/prov", "v1.2.0", &[PROVIDER_FILES, EXPAND]);
    let done = again(&runner).await;
    assert!(
        matches!(done, Outcome::Evidence { result: Passed, .. }),
        "{done:?}"
    );
}

/// The code may need a module, or the tests of the branch, and not only the go.mod of a patch.
#[tokio::test]
async fn code_that_needs_a_version_that_does_not_exist_does_not_compile() {
    let Some(mut s) = setup().await else { return };
    let modules = Modules::new(&s);
    modules.consumer(&mut s, CONSUMER_FILES).await;
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let dep = "-- go.mod --\nmodule example.com/dep\n\ngo 1.24\n-- a.go --\npackage dep\n";
    for version in ["v1.0.0", "v1.1.0"] {
        modules.publish("example.com/dep", version, &[dep]);
    }
    let base = s.head("b");
    let needs = s.commit("b", &base, |ws| {
        let uses = "-- other/other.go --\npackage other\n\nimport _ \"example.com/dep\"\n";
        write(ws, &format!("{ADAPT}{uses}"));
        modules.go(ws, &["get", "example.com/dep@v1.1.0"]);
    });
    let needs = needs.await;
    modules.withdraw("example.com/dep", "v1.1.0");
    let patience = Duration::from_secs(1);
    let config = RunnerConfig {
        version_patience: patience,
        ..modules.config(&s)
    };
    let runner = runner_with(&s, config);
    let says = "example.com/dep v1.1.0: the version does not exist";

    // Before a patch it is not the patch's fault, however long that takes.
    let fixture = Some((&expanded, Off));
    let request = VerifyRequest {
        tests_from: needs.clone(),
        base: needs.clone(),
        ..s.request("b", &needs, Phase::Control, fixture)
    };
    let reason = released(&s, &runner, &request).await;
    assert!(reason.contains(says), "{reason}");
    assert!(!reason.contains("within 1 s"), "{reason}");
    tokio::time::sleep(patience).await;
    let done = again(&runner).await;
    assert!(matches!(done, Outcome::Released { .. }), "{done:?}");
    s.assert_nothing_signed().await;
    forget(&s).await;

    let request = s.request("b", &needs, Phase::Green, fixture);
    let reason = released(&s, &runner, &request).await;
    assert!(
        reason.contains(says) && reason.contains("within 1 s"),
        "{reason}"
    );
    tokio::time::sleep(patience).await;
    let done = again(&runner).await;
    assert!(
        matches!(done, Outcome::Evidence { result: Failed, .. }),
        "{done:?}"
    );
    let seen = signed(&s, &request).await;
    let told = told(&s, &seen).await;
    assert_eq!(seen.run().failed_tests, [COMPILES], "{told}");
    assert!(!seen.run().leaves_open(Passed), "{told}");
    assert!(told.contains(says), "{told}");
}

/// Go programs that talk to each other over sockets are tested in such a way, and the system does
/// not allow long paths for these.
#[tokio::test]
async fn tests_can_listen_on_a_socket_in_their_directory() {
    let Some(s) = setup().await else { return };
    let base = patch(&s, "b", &s.head("b"), SERVES).await;
    // The path is as long as that of an actor. Under the same name the next actor to start would remove
    // it, as nobody has locked it.
    let work_dir = tempfile::Builder::new()
        .prefix("mas-tests-")
        .tempdir()
        .unwrap();
    let seen_in = s.dir.path().join("served");
    let config = RunnerConfig {
        work_dir: work_dir.path().to_owned(),
        test_env: BTreeMap::from([("SEEN_IN".into(), seen_in.to_str().unwrap().into())]),
        ..config(&s)
    };
    let provider = s.head(PROVIDER);
    let request = VerifyRequest {
        tests_from: base.clone(),
        ..s.request("b", &base, Phase::Regression, Some((&provider, On)))
    };
    let runner = runner_with(&s, config);
    let seen = s.verify_with(&runner, &request).await;
    assert_eq!(seen.result(), Passed, "{}", told(&s, &seen).await);
    served_in(&seen_in);
    drop(runner);
    assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);
}

/// A consumer with this for a test, next to a provider in the middle of its change.
async fn with_test(s: &Setup, body: &str) -> VerifyRequest {
    let expanded = patch(s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let files = format!(
        "-- other/other_test.go --\npackage other\n\nimport (\n\t\"fmt\"\n\t\"os\"\n\t\"os/exec\"\n\
         \t\"path/filepath\"\n\t\"syscall\"\n\t\"testing\"\n\t\"time\"\n)\n\n\
         var _ = fmt.Sprint(os.Args, exec.ErrNotFound, filepath.Separator, syscall.EPERM, time.Second)\n\n\
         func TestOther(t *testing.T) {{\n{body}\n}}\n"
    );
    let commit = patch(s, "b", &s.head("b"), &files).await;
    VerifyRequest {
        tests_from: commit.clone(),
        ..s.request("b", &commit, Phase::Regression, Some((&expanded, On)))
    }
}

#[tokio::test]
async fn a_hanging_test_is_cut_off_and_nothing_survives() {
    // Compiling is part of a run, and how long that takes nobody knows.
    let mut seconds = 10;
    while !is_cut_off(seconds).await {
        seconds *= 2;
        assert!(seconds < 600, "the test never came to run");
    }
}

/// `false` if it was before the test had begun.
async fn is_cut_off(seconds: u64) -> bool {
    let Some(s) = setup().await else { return true };
    let pids = s.dir.path().join("pids");
    let body = format!(
        "\tinside := exec.Command(\"sleep\", \"600\")\n\tinside.Start()\n\
         \toutside := exec.Command(\"sleep\", \"600\")\n\
         \toutside.SysProcAttr = &syscall.SysProcAttr{{Setsid: true}}\n\toutside.Start()\n\
         \ttext := fmt.Sprint(os.Getpid(), inside.Process.Pid, outside.Process.Pid)\n\
         \tos.WriteFile({pids:?}, []byte(text), 0o600)\n\ttime.Sleep(time.Hour)"
    );
    let request = with_test(&s, &body).await;
    let config = RunnerConfig {
        run_timeout: Duration::from_secs(seconds),
        ..config(&s)
    };
    let seen = s.verify_with(&runner_with(&s, config), &request).await;
    if !pids.exists() {
        return false;
    }
    let run = seen.run();
    assert_eq!(run.result, Failed);
    let interrupted = format!("mas-runner:interrupted:{OTHER}");
    let told = told(&s, &seen).await;
    assert!(run.failed_tests.contains(&interrupted), "{told}");
    assert!(
        run.failed_tests.contains(&"mas-runner:timeout".to_owned()),
        "{told}"
    );
    assert!(told.contains("killed at the timeout"), "{told}");
    assert!(told.contains(&format!("Still running: {OTHER}")), "{told}");
    assert!(run.leaves_open(Passed) && run.leaves_open(Failed));
    let pids = std::fs::read_to_string(pids).unwrap();
    assert_eq!(pids.split(' ').count(), 3, "{pids}");
    for pid in pids.split(' ') {
        // A zombie has an empty command line.
        let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        assert!(line.is_empty(), "{pid} is still running");
    }
    true
}

/// Later runs of the same runner use it as well.
#[tokio::test]
async fn an_adapter_that_a_test_has_replaced_is_built_again() {
    let Some(s) = setup().await else { return };
    let body =
        "\tdirs, _ := filepath.Glob(os.Getenv(\"MAS_FIXTURE_DIR\") + \"/../../mas-go-adapter-*\")
\tif len(dirs) != 1 {
\t\tt.Fatal(dirs)
\t}
\tfiles, _ := os.ReadDir(dirs[0])
\tfor _, f := range files {
\t\tif f.IsDir() {
\t\t\tcontinue
\t\t}
\t\tpath := filepath.Join(dirs[0], f.Name())
\t\tos.Remove(path)
\t\tif err := os.WriteFile(path, []byte(\"#!/bin/sh\\nexit 0\\n\"), 0o700); err != nil {
\t\t\tt.Fatal(err)
\t\t}
\t\tt.Log(\"replaced\", path)
\t}";
    let request = with_test(&s, body).await;
    // "go test" starts the tests of every package with the adapter, and those of another package
    // may come later. That they have no result then is right, but not what this is about.
    let only = "-- report/report_test.go --\npackage report\n";
    let only = patch(&s, "b", &request.tests_from, only).await;
    let request = VerifyRequest {
        tests_from: only.clone(),
        base: only.clone(),
        subject: only,
        runs: 2,
        ..request
    };
    let seen = s.verify_with(&runner(&s), &request).await;
    let told = told(&s, &seen).await;
    assert_eq!(seen.result(), Passed, "{told}");
    assert_eq!((seen.run().runs.n, seen.run().runs.passed), (2, 2));
}

#[tokio::test]
async fn the_environment_is_the_documented_one() {
    let Some(s) = setup().await else { return };
    std::env::set_var("MAS_SECRET_TOKEN", "x");
    let body = "\tfor _, line := range os.Environ() {
\t\tfor i, c := range line {
\t\t\tif c == '=' {
\t\t\t\tos.WriteFile(\"NAMES/\"+line[:i], []byte(line[i+1:]), 0o600)
\t\t\t\tbreak
\t\t\t}
\t\t}
\t}";
    let names = s.dir.path().join("names");
    std::fs::create_dir(&names).unwrap();
    let request = with_test(&s, &body.replace("NAMES", names.to_str().unwrap())).await;
    let config = RunnerConfig {
        go_env: BTreeMap::from([
            ("GOPROXY".into(), "file:///no/such/directory".into()),
            ("GOPRIVATE".into(), "git.example.com".into()),
        ]),
        test_env: BTreeMap::from([
            ("KUBEBUILDER_ASSETS".into(), "/some/where".into()),
            ("HOME".into(), "/root".into()),
            ("GOFLAGS".into(), "-run=Nothing".into()),
        ]),
        ..config(&s)
    };
    let seen = s.verify_with(&runner_with(&s, config), &request).await;
    assert_eq!(seen.result(), Passed, "{}", told(&s, &seen).await);
    let get = |name: &str| std::fs::read_to_string(names.join(name)).ok();
    assert_eq!(get("KUBEBUILDER_ASSETS").as_deref(), Some("/some/where"));
    // What every run has comes first.
    assert_ne!(get("HOME").as_deref(), Some("/root"));
    assert_eq!(get("GOPROXY").as_deref(), Some("off"));
    assert_eq!(get("MAS_OLD_PATH").as_deref(), Some("on"));
    let work = s.dir.path().join("work").canonicalize().unwrap();
    for ours in ["HOME", "GOTMPDIR", "MAS_FIXTURE_DIR"] {
        assert!(
            get(ours).unwrap().starts_with(work.to_str().unwrap()),
            "{ours}"
        );
    }
    for others in ["GOPRIVATE", "MAS_SECRET_TOKEN", "CARGO_MANIFEST_DIR"] {
        assert_eq!(get(others), None, "{others}");
    }
}

/// A module proxy in a directory, and a go command that has nothing else to take modules from.
struct Modules {
    dir: PathBuf,
    env: BTreeMap<String, String>,
}

impl Modules {
    /// Has two versions of the provider. The second has what its expand patch adds.
    fn new(s: &Setup) -> Self {
        let dir = s.dir.path().to_owned();
        let env = [
            ("GOPROXY", format!("file://{}", dir.join("proxy").display())),
            ("GOSUMDB", "off".into()),
            ("GOFLAGS", "-modcacherw".into()),
        ];
        let env = BTreeMap::from(env.map(|(name, value)| (name.to_owned(), value)));
        // The caches are those of the go command that the runner is given.
        let script = format!(
            "#!/bin/sh\nGOMODCACHE='{}' exec go \"$@\"\n",
            dir.join("module-cache").display()
        );
        std::fs::write(dir.join("script"), script).unwrap();
        // By another process: what this one has open for writing while another test starts
        // something cannot be executed.
        let mut install = Command::new("install");
        let install = install.args(["-m", "755", "script", "go"]);
        assert!(install.current_dir(&dir).status().unwrap().success());
        let modules = Modules { dir, env };
        modules.publish("example.com/prov", "v1.0.0", &[PROVIDER_FILES]);
        modules.publish("example.com/prov", "v1.1.0", &[PROVIDER_FILES, EXPAND]);
        modules
    }

    fn versions(&self, module: &str) -> PathBuf {
        self.dir.join("proxy").join(module).join("@v")
    }

    fn publish(&self, module: &str, version: &str, files: &[&str]) {
        let versions = self.versions(module);
        std::fs::create_dir_all(&versions).unwrap();
        let source = tempfile::tempdir().unwrap();
        for files in files {
            write(source.path(), files);
        }
        let info = format!("{{\"Version\":\"{version}\",\"Time\":\"2024-01-01T00:00:00Z\"}}");
        std::fs::write(versions.join(format!("{version}.info")), info).unwrap();
        let list = versions.join("list");
        let known = std::fs::read_to_string(&list).unwrap_or_default();
        std::fs::write(&list, format!("{known}{version}\n")).unwrap();
        let go_mod = versions.join(format!("{version}.mod"));
        std::fs::copy(source.path().join("go.mod"), go_mod).unwrap();
        let zip = "import os, sys, zipfile
source, target, prefix = sys.argv[1:]
with zipfile.ZipFile(target, 'w') as z:
    for at, _, names in sorted(os.walk(source)):
        for name in sorted(names):
            path = os.path.join(at, name)
            z.write(path, prefix + '/' + os.path.relpath(path, source))
";
        let done = Command::new("python3")
            .args(["-I", "-c", zip])
            .arg(source.path())
            .arg(versions.join(format!("{version}.zip")))
            .arg(format!("{module}@{version}"))
            .status();
        assert!(done.unwrap().success());
    }

    /// Has one version never been published, not even here.
    fn withdraw(&self, module: &str, version: &str) {
        let versions = self.versions(module);
        for kind in ["info", "mod", "zip"] {
            std::fs::remove_file(versions.join(format!("{version}.{kind}"))).unwrap();
        }
        let list = versions.join("list");
        let known = std::fs::read_to_string(&list).unwrap();
        std::fs::write(&list, known.replace(&format!("{version}\n"), "")).unwrap();
        self.go(&self.dir, &["clean", "-modcache"]);
    }

    /// Runs the go command like whoever writes a patch.
    fn go(&self, dir: &Path, args: &[&str]) {
        let mut command = Command::new(self.dir.join("go"));
        let done = command.args(args).current_dir(dir).envs(&self.env).output();
        let done = done.unwrap();
        let said = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "{said}");
    }

    fn config(&self, s: &Setup) -> RunnerConfig {
        RunnerConfig {
            go: self.dir.join("go"),
            go_env: self.env.clone(),
            ..config(s)
        }
    }

    /// Moves the consumer to a repository with these files, and go.sum as it has to be.
    async fn consumer(&self, s: &mut Setup, files: &str) {
        let source = tempfile::tempdir().unwrap();
        write(source.path(), files);
        self.go(source.path(), &["mod", "tidy"]);
        let sums = std::fs::read_to_string(source.path().join("go.sum")).unwrap();
        std::fs::remove_dir_all(self.dir.join("b-go.git")).unwrap();
        let files = format!("{files}-- go.sum --\n{sums}");
        s.move_to_go("b", "bob", ".", &files).await;
    }
}

/// `go vet` has nothing to look at before, so its test is not among the declared ones.
#[tokio::test]
async fn a_patch_can_add_the_first_package() {
    let Some(mut s) = setup().await else { return };
    let runner = runner(&s);
    let empty = "-- go.mod --\nmodule example.com/shapes\n\ngo 1.24\n-- contract.json --\n{}\n";
    s.move_to_go("d", "dave", ".", empty).await;
    let head = s.head("d");
    let first = |body: &str| {
        format!("-- api/api.go --\npackage api\n\nimport \"fmt\"\n\nfunc Get() string {{ return {body} }}\n")
    };
    let good = patch(&s, "d", &head, &first("fmt.Sprintf(\"%d\", 5)")).await;
    let odd = patch(&s, "d", &head, &first("fmt.Sprintf(\"%d\", \"5\")")).await;
    let broken = patch(&s, "d", &head, &first("nothing")).await;
    let both = [COMPILES, TESTS_COMPILE];
    for (subject, passed, failed) in [
        (&head, &both[..1], &both[..0]),
        (&good, &both, &[]),
        (&odd, &both[..1], &both[1..]),
        (&broken, &[], &both),
    ] {
        let request = s.request("d", subject, Phase::Regression, None);
        let seen = s.verify_with(&runner, &request).await;
        let told = told(&s, &seen).await;
        let run = seen.run();
        assert_eq!(run.passed_tests, passed, "{told}");
        assert_eq!(run.failed_tests, failed, "{told}");
        let all = u32::try_from(passed.len() + failed.len()).unwrap();
        let counts = &run.non_vacuity;
        assert_eq!((counts.declared, counts.executed), (all, all), "{told}");
        assert!(!run.leaves_open(Passed), "{told}");
    }
}

/// Once a patch is merged, nobody replaces the provider by its checkout any more.
#[tokio::test]
async fn an_adapted_consumer_has_to_name_the_version_it_needs() {
    let Some(mut s) = setup().await else { return };
    let modules = Modules::new(&s);
    modules.consumer(&mut s, CONSUMER_FILES).await;
    let runner = runner_with(&s, modules.config(&s));
    let base = s.head("b");
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let ask = |phase, subject: &CommitId, old_path| {
        s.request("b", subject, phase, Some((&expanded, old_path)))
    };
    // It is asked for once per commit. Whoever answers need not have access to the provider's
    // module, and there must be the same kit all the same.
    let poor = runner_with(
        &s,
        RunnerConfig {
            // One runner at a time has its own directory.
            work_dir: s.dir.path().to_owned(),
            ..config(&s)
        },
    );
    let control = s.verify_with(&poor, &ask(Phase::Control, &base, Off)).await;
    drop(poor);
    let failed = [TOTAL, COMPILES, TESTS_COMPILE];
    assert_eq!(control.run().failed_tests, failed);
    assert_eq!(control.run().passed_tests, [OTHER, USES]);

    let behind = patch(&s, "b", &base, ADAPT).await;
    let seen = s
        .verify_with(&runner, &ask(Phase::Green, &behind, Off))
        .await;
    assert_eq!(seen.run().failed_tests, [OWN_GO_MOD]);
    assert_eq!(seen.run().kit, control.run().kit);
    assert!(!seen.run().leaves_open(Passed));
    let told = told(&s, &seen).await;
    assert!(told.contains("i.Quantity undefined"), "{told}");

    let raised = s.commit("b", &base, |ws| {
        write(ws, ADAPT);
        modules.go(ws, &["get", "example.com/prov@v1.1.0"]);
    });
    let raised = raised.await;
    for (phase, old_path) in [(Phase::Green, Off), (Phase::Regression, On)] {
        let seen = s.verify_with(&runner, &ask(phase, &raised, old_path)).await;
        let run = seen.run();
        let all = [OTHER, TOTAL, OWN_GO_MOD, COMPILES, TESTS_COMPILE, USES];
        assert_eq!(run.passed_tests, all);
        assert_eq!(run.kit, control.run().kit);
        let counts = &run.non_vacuity;
        assert_eq!((counts.declared, counts.executed), (6, 6));
    }

    // The provider's own removal is no matter of the versions that a consumer names.
    s.merge_expand(&expanded).await;
    let contracted = patch(&s, PROVIDER, &expanded, CONTRACT_FILES).await;
    let request = VerifyRequest {
        role: TaskRole::Contract,
        obligation: None,
        ..s.request("b", &raised, Phase::ProviderVerify, Some((&contracted, On)))
    };
    let seen = s.verify_with(&runner, &request).await;
    let all = [OTHER, TOTAL, COMPILES, TESTS_COMPILE, USES];
    assert_eq!(seen.run().passed_tests, all);
}

/// Some things are only noticed when tests are run, such as the names of fields in JSON.
#[tokio::test]
async fn the_branch_has_to_pass_its_tests_with_the_version_it_names() {
    let Some(mut s) = setup().await else { return };
    let modules = Modules::new(&s);
    let reads = |field: &str| {
        format!(
            "-- report/report.go --\npackage report\n\nimport (\n\t\"encoding/json\"\n\n\
             \t\"example.com/prov/api\"\n)\n\nfunc Total(i api.Item) int {{\n\
             \tvar fields map[string]int\n\ttext, _ := json.Marshal(i)\n\
             \tjson.Unmarshal(text, &fields)\n\treturn fields[\"{field}\"]\n}}\n"
        )
    };
    let begin = CONSUMER_FILES.find("-- report/report.go --").unwrap();
    let end = CONSUMER_FILES.find("-- report/report_test.go --").unwrap();
    let files = [
        &CONSUMER_FILES[..begin],
        &reads("Qty"),
        &CONSUMER_FILES[end..],
    ];
    modules.consumer(&mut s, &files.concat()).await;
    let runner = runner_with(&s, modules.config(&s));
    let base = s.head("b");
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let behind = patch(&s, "b", &base, &reads("Quantity")).await;
    let raised = s.commit("b", &base, |ws| {
        write(ws, &reads("Quantity"));
        modules.go(ws, &["get", "example.com/prov@v1.1.0"]);
    });
    let raised = raised.await;
    for (subject, phase, old_path, failed) in [
        // Nothing that is published leaves out its old behaviour, so here it is only built.
        (&behind, Phase::Green, Off, &[][..]),
        (&behind, Phase::Regression, On, &[OWN_GO_MOD]),
        (&raised, Phase::Regression, On, &[]),
    ] {
        let request = s.request("b", subject, phase, Some((&expanded, old_path)));
        let seen = s.verify_with(&runner, &request).await;
        let told = told(&s, &seen).await;
        assert_eq!(seen.run().failed_tests, failed, "{told}");
        let counts = &seen.run().non_vacuity;
        assert_eq!((counts.declared, counts.executed), (6, 6));
        for text in [mas_go::TESTS_NOT_ALONE, "example.com/prov v1.0.0"] {
            assert_eq!(told.contains(text), !failed.is_empty(), "{text}: {told}");
        }
    }
}

/// What the owner says about building the realm counts for its own tests as for kits.
#[tokio::test]
async fn a_realm_says_how_it_is_built() {
    let Some(mut s) = setup().await else { return };
    let files = "-- e2e/deep/a_test.go --\npackage deep\n\nimport \"testing\"\n\n\
                 func TestCluster(t *testing.T) { t.Fatal(\"no cluster\") }\n\
                 -- other/tagged_test.go --\n//go:build special\n\npackage other\n\n\
                 import \"testing\"\n\nfunc TestTagged(t *testing.T) {}\n";
    let base = patch(&s, "b", &s.head("b"), files).await;
    let go = GoSettings {
        build_tags: vec![BuildTag::new("special").unwrap()],
        skip_packages: vec![PackagePattern::new("./e2e/...").unwrap()],
    };
    s.build_with("b", "bob", go.clone()).await;
    let runner = runner(&s);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let request = VerifyRequest {
        tests_from: base.clone(),
        ..s.request("b", &base, Phase::Regression, Some((&expanded, On)))
    };
    let seen = s.verify_with(&runner, &request).await;
    let tagged = "example.com/cons/other.TestTagged";
    let all = [tagged, OTHER, TOTAL, COMPILES, TESTS_COMPILE, USES];
    let mut sorted = all;
    sorted.sort_unstable();
    assert_eq!(seen.run().passed_tests, sorted);
    assert_eq!(seen.result(), Passed, "{}", told(&s, &seen).await);

    // They have to compile all the same.
    let breaks = "-- e2e/deep/x.go --\npackage deep\n\nfunc F() { undefined() }\n";
    let breaks = patch(&s, "b", &base, breaks).await;
    let request = VerifyRequest {
        tests_from: base.clone(),
        ..s.request("b", &breaks, Phase::Regression, Some((&expanded, On)))
    };
    let seen = s.verify_with(&runner, &request).await;
    assert_eq!(seen.run().failed_tests, [COMPILES, TESTS_COMPILE]);

    s.build_with(PROVIDER, "alice", go).await;
    let shape = "example.com/prov/api.TestShape";
    let kit = "-- api/shape_test.go --\n//go:build special\n\npackage api\n\n\
               import \"testing\"\n\nfunc TestShape(t *testing.T) {}\n";
    let declared = [shape, COMPILES, TESTS_COMPILE];
    let kit = publish(&s, "tagged", &declared, kit).await;
    let request = s.kit_request(&kit.digest, &expanded, Some(On));
    let seen = s.verify_with(&runner, &request).await;
    assert_eq!(seen.run().passed_tests, declared);
}

/// The module need not be all of the repository.
#[tokio::test]
async fn a_module_below_the_root_is_tested_there() {
    let Some(mut s) = setup().await else { return };
    let below = |files: &str, dir: &str| files.replace("\n-- ", &format!("\n-- {dir}/"));
    std::fs::remove_dir_all(s.dir.path().join("b-go.git")).unwrap();
    let files = below(CONSUMER_FILES, "svc") + "-- other_test.go --\nnot even Go\n";
    s.move_to_go("b", "bob", "svc", &files).await;
    let runner = runner(&s);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let adapted = patch(&s, "b", &s.head("b"), &below(ADAPT, "svc")).await;
    let request = s.request("b", &adapted, Phase::Green, Some((&expanded, Off)));
    let seen = s.verify_with(&runner, &request).await;
    assert_eq!(seen.result(), Passed, "{}", told(&s, &seen).await);
    let all = [OTHER, TOTAL, COMPILES, TESTS_COMPILE, USES];
    assert_eq!(seen.run().passed_tests, all);
}

/// Needs no Go.
#[tokio::test]
async fn a_go_command_that_was_asked_for_must_be_there() {
    let s = Setup::new().await;
    let config = RunnerConfig {
        go: "/no/such/go".into(),
        ..s.config()
    };
    let runner = Runner::new(
        Arc::new(s.handle(names::RUNNER)),
        s.world.blobs().clone(),
        s.world.key(names::RUNNER).unwrap().clone(),
        s.world.verifier().clone(),
        config,
    );
    match runner {
        Err(RunnerError::NoGo(path)) => assert_eq!(path, Path::new("/no/such/go")),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a runner without Go"),
    }
}

/// The packages of a vendor directory are in the checkout, and Go's build cache knows a package by its
/// path. Each run has its own copy, but that must not mean that gigabytes are compiled each time.
#[tokio::test]
async fn what_is_vendored_is_compiled_only_once() {
    if without_go() {
        return;
    }
    let mut s = Setup::new().await;
    let vendored = "-- vendor/modules.txt --\n# example.com/dep v1.0.0\n## explicit; go 1.24\n\
                    example.com/dep\n-- vendor/example.com/dep/a.go --\npackage dep\n\n\
                    func Five() int { return 5 }\n";
    let files = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
                 require example.com/dep v1.0.0\n-- a.go --\npackage cons\n\n\
                 import \"example.com/dep\"\n\nfunc Six() int { return dep.Five() + 1 }\n\
                 -- a_test.go --\npackage cons\n\nimport \"testing\"\n\n\
                 func TestSix(t *testing.T) {\n\tif Six() != 6 {\n\t\tt.Fail()\n\t}\n}\n";
    s.move_to_go("b", "bob", ".", &format!("{files}{vendored}"))
        .await;
    // A cache of its own shows what a run adds.
    let dir = s.dir.path();
    let cache = dir.join("build-cache");
    let script = format!("#!/bin/sh\nGOCACHE='{}' exec go \"$@\"\n", cache.display());
    std::fs::write(dir.join("script"), script).unwrap();
    // By another process, for the reason given at `Modules`.
    let mut install = Command::new("install");
    let install = install.args(["-m", "755", "script", "go"]);
    assert!(install.current_dir(dir).status().unwrap().success());
    let config = RunnerConfig {
        go: dir.join("go"),
        ..config(&s)
    };
    let compiled = || {
        let mut archives = 0;
        for part in std::fs::read_dir(&cache).unwrap() {
            for file in std::fs::read_dir(part.unwrap().path())
                .into_iter()
                .flatten()
            {
                let content = std::fs::read(file.unwrap().path()).unwrap();
                archives += usize::from(content.starts_with(b"!<arch>\n"));
            }
        }
        archives
    };
    let head = s.head("b");
    let mut before = 0;
    for runs in [1, 2] {
        // Like one that was started again.
        let runner = runner_with(&s, config.clone());
        let request = VerifyRequest {
            runs,
            ..s.request("b", &head, Phase::Regression, None)
        };
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.result(), Passed, "{}", told(&s, &seen).await);
        let now = compiled();
        assert!(runs == 1 || now == before, "{before} {now}");
        before = now;
    }
}

/// What C takes from other directories is not looked at by Go's build cache. If a run could get what
/// was compiled for another commit, its evidence would be about that one.
#[tokio::test]
async fn a_header_in_another_directory_counts_as_it_is() {
    let Some(s) = setup().await else { return };
    if Command::new("gcc").arg("--version").output().is_err() {
        eprintln!("left out: there is no gcc");
        return;
    }
    let files = "-- native/include/value.h --\n#define VALUE 5\n-- native/c/c.go --\npackage c\n\n\
                 // #cgo CFLAGS: -I${SRCDIR}/../include\n// #include <value.h>\nimport \"C\"\n\n\
                 func Value() int { return C.VALUE }\n-- native/c/c_test.go --\npackage c\n\n\
                 import \"testing\"\n\nfunc TestValue(t *testing.T) {\n\tif Value() != 5 {\n\
                 \t\tt.Fatal(Value())\n\t}\n}\n";
    let base = patch(&s, "b", &s.head("b"), files).await;
    let header = "-- native/include/value.h --\n#define VALUE 6\n";
    let changed = patch(&s, "b", &base, header).await;
    let provider = s.head(PROVIDER);
    let runner = runner(&s);
    let test = "example.com/cons/native/c.TestValue";
    for (subject, failed) in [(&base, &[][..]), (&changed, &[test])] {
        let request = VerifyRequest {
            tests_from: base.clone(),
            base: base.clone(),
            ..s.request("b", subject, Phase::Regression, Some((&provider, On)))
        };
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.run().failed_tests, failed, "{}", told(&s, &seen).await);
    }
}

/// The files that build constraints leave out are read by vet, but Go's build cache does not notice
/// that they have changed.
#[tokio::test]
async fn a_file_that_is_left_out_counts_as_it_is() {
    let Some(s) = setup().await else { return };
    let left_out = |constraint: &str| {
        format!(
            "-- aside/a_plan9.go --\n//go:build {constraint}\n// +build plan9\n\npackage aside\n"
        )
    };
    let files = format!(
        "{}-- aside/a.go --\npackage aside\n-- aside/a_test.go --\npackage aside\n\n\
         import \"testing\"\n\nfunc TestAside(t *testing.T) {{}}\n",
        left_out("plan9")
    );
    let base = patch(&s, "b", &s.head("b"), &files).await;
    let changed = patch(&s, "b", &base, &left_out("plan9 && !arm")).await;
    let provider = s.head(PROVIDER);
    let runner = runner(&s);
    for (subject, result) in [(&base, Passed), (&changed, Failed)] {
        let request = VerifyRequest {
            tests_from: base.clone(),
            base: base.clone(),
            ..s.request("b", subject, Phase::Regression, Some((&provider, On)))
        };
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.result(), result, "{}", told(&s, &seen).await);
    }
}

/// A test that runs "go test" itself is not told what an earlier run saw.
#[tokio::test]
async fn tests_that_tests_run_are_not_cached_either() {
    let Some(s) = setup().await else { return };
    let files = "-- inner/go.mod --\nmodule example.com/inner\n\ngo 1.24\n-- inner/a_test.go --\n\
                 package inner\n\nimport (\n\t\"os/exec\"\n\t\"testing\"\n)\n\n\
                 func TestInner(t *testing.T) {\n\tif exec.Command(\"../bin/state\").Run() != nil {\n\
                 \t\tt.Fail()\n\t}\n}\n-- outer/a_test.go --\npackage outer\n\nimport (\n\
                 \t\"os\"\n\t\"os/exec\"\n\t\"testing\"\n)\n\n\
                 func TestOuter(t *testing.T) {\n\tscript := \"#!/bin/sh\\n[ \" + \
                 os.Getenv(\"MAS_OLD_PATH\") + \" = on ]\\n\"\n\
                 \tif err := os.MkdirAll(\"../bin\", 0o755); err != nil {\n\t\tt.Fatal(err)\n\t}\n\
                 \tif err := os.WriteFile(\"../bin/state\", []byte(script), 0o755); err != nil {\n\
                 \t\tt.Fatal(err)\n\t}\n\tinner := exec.Command(\"go\", \"test\", \"./...\")\n\
                 \tinner.Dir = \"../inner\"\n\tif out, err := inner.CombinedOutput(); err != nil {\n\
                 \t\tt.Fatalf(\"%s\", out)\n\t}\n}\n";
    let base = patch(&s, "b", &s.head("b"), files).await;
    let provider = s.head(PROVIDER);
    let runner = runner(&s);
    let test = "example.com/cons/outer.TestOuter";
    for (old_path, passes) in [(On, true), (Off, false)] {
        let request = VerifyRequest {
            tests_from: base.clone(),
            base: base.clone(),
            ..s.request("b", &base, Phase::Regression, Some((&provider, old_path)))
        };
        let seen = s.verify_with(&runner, &request).await;
        let failed = seen.run().failed_tests.iter().any(|t| t == test);
        assert_eq!(failed, !passes, "{}", told(&s, &seen).await);
    }
}
