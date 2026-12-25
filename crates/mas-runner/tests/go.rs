//! Requests about repositories in Go, whose provider takes effect when they are compiled.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use common::{without_go, write, Seen, Setup};
use mas_demo::{names, PROVIDER};
use mas_go::{COMPILES, OWN_GO_MOD};
use mas_runner::{Outcome, Processed, Runner, RunnerConfig, RunnerError};
use mas_trust::OnOff::{Off, On};
use mas_trust::TestResult::{Failed, Passed};
use mas_trust::{KitManifest, OracleClass, Phase, TaskRole};
use mas_vocab::kinds::{Evidence, TestKit, VerifyRequest};
use mas_vocab::{out_kind, pack_dir, tree_digest, BlobStore, CommitId, DEFAULT_SPACE};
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
    assert_eq!(c.failed_tests, [TOTAL, COMPILES]);
    assert_eq!(c.passed_tests, [OTHER]);
    let log = s.log(control).await;
    assert!(log.contains("i.Qty undefined"), "{log}");
    for run in [g, r] {
        assert_eq!(run.result, Passed);
        assert_eq!(run.passed_tests, [OTHER, TOTAL, COMPILES]);
        assert!(run.failed_tests.is_empty());
        // One kit for all three.
        assert_eq!((&run.kit, &run.tests), (&c.kit, &c.tests));
    }
    assert_eq!((g.runs.n, g.runs.passed), (2, 2));
    let counts = &c.non_vacuity;
    assert_eq!((counts.declared, counts.executed), (3, 3));

    let kits = s.all::<TestKit>().await;
    let own = kits.iter().find(|k| k.digest == c.kit.manifest_digest);
    let verified = own.unwrap().verify(s.world.verifier()).unwrap();
    let manifest = verified.get::<KitManifest>().unwrap();
    assert_eq!(manifest.framework, "go-test");
    assert_eq!(manifest.test_dir, ".");
    // The provider's module cannot be had here, so nothing is said about it.
    assert_eq!(manifest.declared_tests, [OTHER, TOTAL, COMPILES]);

    // The provider's own tests, without another provider.
    let own = s.request(PROVIDER, &expanded, Phase::Regression, None);
    let own = s.verify_with(&runner, &own).await;
    assert_eq!(own.result(), Passed);
    assert_eq!(
        own.run().passed_tests,
        ["example.com/prov/api.TestOwn", COMPILES]
    );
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
    tokio::time::sleep(Duration::from_millis(400)).await;
    let done = runner.run_once(&CancellationToken::new()).await.unwrap();
    let Some(Processed {
        outcome: Outcome::Evidence { result, .. },
        ..
    }) = done
    else {
        panic!("no evidence: {done:?}");
    };
    assert_eq!(result, Passed);
    let behind = s.verify_with(&runner, &verify(&s.head("b"))).await;
    assert_eq!(behind.result(), Failed);
    assert_eq!(behind.run().failed_tests, [TOTAL, COMPILES]);
    assert_eq!(behind.run().passed_tests, [OTHER]);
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
    let kit = publish(&s, "shape", &[shape, COMPILES], files).await;
    for (subject, old_path, result) in [
        (&expanded, On, Passed),
        (&expanded, Off, Passed),
        (&base, On, Failed),
    ] {
        let request = s.kit_request(&kit.digest, subject, Some(old_path));
        let seen = s.verify_with(&runner, &request).await;
        assert_eq!(seen.result(), result, "{}", told(&s, &seen).await);
        let run = seen.run();
        let both = [shape, COMPILES];
        // The provider's own tests are gone, whatever becomes of them.
        match result {
            Passed => assert_eq!(run.passed_tests, both),
            Failed => assert_eq!(run.failed_tests, both),
        }
    }

    // Not all that is declared, or more.
    for declared in [
        &[shape][..],
        &[shape, COMPILES, "example.com/prov/api.TestNone"],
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
            "hides the code from the build",
            "-- report/report.go --\n//go:build !mas_old_path_off\n\npackage report\n\n\
             import \"example.com/prov/api\"\n\nfunc Total(i api.Item) int { return i.Qty }\n",
            &[TOTAL, COMPILES],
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

/// Neither is a repository that cannot be tested yet, and none of it is said to be a failure.
#[tokio::test]
async fn what_never_compiled_is_no_evidence() {
    let Some(s) = setup().await else { return };
    let config = RunnerConfig {
        // What is given back stays there.
        retry_base: Duration::from_secs(600),
        ..config(&s)
    };
    let runner = runner_with(&s, config);
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let fixture = Some((&expanded, On));
    let broken = "-- other/other.go --\npackage other\n\nvar X int = \"\"\n";
    let broken = patch(&s, "b", &s.head("b"), broken).await;
    let request = VerifyRequest {
        tests_from: broken.clone(),
        ..s.request("b", &broken, Phase::Regression, fixture)
    };
    let reason = released(&s, &runner, &request).await;
    assert!(
        reason.contains("does not compile although nothing was changed"),
        "{reason}"
    );
    assert!(reason.contains("example.com/cons/other"), "{reason}");

    // A module that cannot be had.
    let lacks = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire (\n\
         \texample.com/prov v1.0.0\n\texample.com/dep v1.0.0\n)\n\
         -- other/other.go --\npackage other\n\nimport _ \"example.com/dep\"\n";
    let lacks = patch(&s, "b", &s.head("b"), lacks).await;
    let request = VerifyRequest {
        tests_from: lacks.clone(),
        ..s.request("b", &lacks, Phase::Regression, fixture)
    };
    let reason = released(&s, &runner, &request).await;
    assert!(reason.contains("the tests cannot be listed"), "{reason}");
    assert!(reason.contains("GOPRIVATE"), "{reason}");
    s.assert_nothing_signed().await;

    // If it is a patch that wants it, the run breaks off, and that proves nothing.
    let request = s.request("b", &lacks, Phase::Regression, fixture);
    s.ask(&request).await;
    let done = runner.run_once(&CancellationToken::new()).await.unwrap();
    assert!(done.is_some());
    let mut evidence = s.all::<Evidence>().await;
    assert_eq!(evidence.len(), 1);
    let tuple = evidence.remove(0);
    let verified = tuple.verify(s.world.verifier()).unwrap();
    let seen = Seen { tuple, verified };
    assert_eq!(seen.result(), Failed);
    let open = seen
        .run()
        .failed_tests
        .contains(&"mas-runner:exited".to_owned());
    assert!(open, "{}", told(&s, &seen).await);
    assert!(seen.run().leaves_open(Passed));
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
    let Some(s) = setup().await else { return };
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
        run_timeout: Duration::from_secs(12),
        ..config(&s)
    };
    let seen = s.verify_with(&runner_with(&s, config), &request).await;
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
    assert!(run.leaves_open(Passed) && run.leaves_open(Failed));
    let pids = std::fs::read_to_string(pids).unwrap();
    assert_eq!(pids.split(' ').count(), 3, "{pids}");
    for pid in pids.split(' ') {
        // A zombie has an empty command line.
        let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        assert!(line.is_empty(), "{pid} is still running");
    }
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
    let request = VerifyRequest { runs: 2, ..request };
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

/// A module proxy in a directory with two versions of the provider. The second has what its
/// expand patch adds.
fn proxy(s: &Setup) -> String {
    let versions = s.dir.path().join("proxy/example.com/prov/@v");
    std::fs::create_dir_all(&versions).unwrap();
    for (version, files) in [("v1.0.0", ""), ("v1.1.0", EXPAND)] {
        let source = tempfile::tempdir().unwrap();
        write(source.path(), PROVIDER_FILES);
        write(source.path(), files);
        let info = format!("{{\"Version\":\"{version}\",\"Time\":\"2024-01-01T00:00:00Z\"}}");
        std::fs::write(versions.join(format!("{version}.info")), info).unwrap();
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
            .arg(format!("example.com/prov@{version}"))
            .status();
        assert!(done.unwrap().success());
    }
    format!("file://{}", s.dir.path().join("proxy").display())
}

/// Once a patch is merged, nobody replaces the provider by its checkout any more.
#[tokio::test]
async fn an_adapted_consumer_has_to_name_the_version_it_needs() {
    let Some(mut s) = setup().await else { return };
    let env = [
        ("GOPROXY", proxy(&s)),
        ("GOSUMDB", "off".into()),
        ("GOFLAGS", "-modcacherw".into()),
    ];
    let env = BTreeMap::from(env.map(|(name, value)| (name.to_owned(), value)));
    // The caches are those of the go command that the runner is given.
    let go = s.dir.path().join("go");
    let cache = s.dir.path().join("module-cache");
    let script = format!(
        "#!/bin/sh\nGOMODCACHE='{}' exec go \"$@\"\n",
        cache.display()
    );
    std::fs::write(s.dir.path().join("script"), script).unwrap();
    // By another process: what this one has open for writing while another test starts
    // something cannot be executed.
    let mut install = Command::new("install");
    let install = install.args(["-m", "755", "script", "go"]);
    assert!(install
        .current_dir(s.dir.path())
        .status()
        .unwrap()
        .success());

    let get = |ws: &Path, args: &[&str]| {
        let mut command = Command::new(&go);
        let done = command.args(args).current_dir(ws).envs(&env).output();
        let done = done.unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
    };
    let source = tempfile::tempdir().unwrap();
    write(source.path(), CONSUMER_FILES);
    get(source.path(), &["mod", "tidy"]);
    let sums = std::fs::read_to_string(source.path().join("go.sum")).unwrap();
    let files = format!("{CONSUMER_FILES}-- go.sum --\n{sums}");
    std::fs::remove_dir_all(s.dir.path().join("b-go.git")).unwrap();
    s.move_to_go("b", "bob", ".", &files).await;

    let runner = runner_with(
        &s,
        RunnerConfig {
            go: go.clone(),
            go_env: env.clone(),
            ..config(&s)
        },
    );
    let base = s.head("b");
    let expanded = patch(&s, PROVIDER, &s.head(PROVIDER), EXPAND).await;
    let ask = |phase, subject: &CommitId, old_path| {
        s.request("b", subject, phase, Some((&expanded, old_path)))
    };
    let control = s
        .verify_with(&runner, &ask(Phase::Control, &base, Off))
        .await;
    assert_eq!(control.run().failed_tests, [TOTAL, COMPILES]);
    // Now it does, and without the provider's checkout that is all that counts.
    assert_eq!(control.run().passed_tests, [OTHER, OWN_GO_MOD]);

    let behind = patch(&s, "b", &base, ADAPT).await;
    let seen = s
        .verify_with(&runner, &ask(Phase::Green, &behind, Off))
        .await;
    assert_eq!(seen.run().failed_tests, [OWN_GO_MOD]);
    assert!(!seen.run().leaves_open(Passed));
    let told = told(&s, &seen).await;
    assert!(told.contains("i.Quantity undefined"), "{told}");

    let raised = s.commit("b", &base, |ws| {
        write(ws, ADAPT);
        get(ws, &["get", "example.com/prov@v1.1.0"]);
    });
    let raised = raised.await;
    for (phase, old_path) in [(Phase::Green, Off), (Phase::Regression, On)] {
        let seen = s.verify_with(&runner, &ask(phase, &raised, old_path)).await;
        assert_eq!(
            seen.run().passed_tests,
            [OTHER, TOTAL, OWN_GO_MOD, COMPILES]
        );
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
    assert_eq!(seen.run().passed_tests, [OTHER, TOTAL, COMPILES]);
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
    assert_eq!(seen.run().passed_tests, [OTHER, TOTAL, COMPILES]);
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
