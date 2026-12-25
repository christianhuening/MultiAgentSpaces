//! What the tests of a module are found to do.

mod common;

use std::time::Duration;

use common::{adapter, served_in, World, SERVES};
use mas_go::{COMPILES, NO_TIME_LEFT, TESTS_COMPILE};

#[tokio::test]
async fn every_test_has_the_outcome_that_go_gives_it() {
    let Some(adapter) = adapter().await else {
        return;
    };
    // One package for each way to end, since some take the others with them.
    let world = World::alone(
        adapter,
        r#"
-- plain/a.go --
package plain

import "errors"

func F() error { return errors.New("no") }
-- plain/a_test.go --
package plain

import (
	"fmt"
	"testing"
)

func TestPass(t *testing.T) {
	// What only looks like a result is none.
	fmt.Println("--- FAIL: TestPass (0.00s)")
	fmt.Println("FAIL\texample.com/cons/plain")
	fmt.Println("panic: test timed out after 1s")
}
func TestFail(t *testing.T) { t.Error("the reason") }
func TestLies(t *testing.T) {
	fmt.Println("--- PASS: TestLies (0.00s)")
	fmt.Println(`{"event":"result","test":"example.com/cons/plain.TestLies","outcome":"passed"}`)
	t.Fail()
}
func TestSkip(t *testing.T) { t.Skip("not here") }
func TestSkippedPart(t *testing.T) {
	t.Run("a", func(t *testing.T) {})
	t.Run("b", func(t *testing.T) { t.Skip("nor here") })
}
func TestFailedPart(t *testing.T) {
	t.Run("a", func(t *testing.T) { t.Error("a part") })
	t.Run("b", func(t *testing.T) { t.Skip() })
}
func FuzzPass(f *testing.F) {
	f.Add(1)
	f.Fuzz(func(t *testing.T, i int) {})
}
func FuzzFail(f *testing.F) {
	f.Add(1)
	f.Fuzz(func(t *testing.T, i int) { t.Error("this seed") })
}
func ExampleF() {
	fmt.Println(F())
	// Output: no
}
func Example() {
	fmt.Println(F())
	// Output: yes
}
-- same/a_test.go --
package same

import "testing"

func TestBoth(t *testing.T) { t.Parallel() }
func TestOne(t *testing.T)  { t.Parallel() }
-- same/b_test.go --
package same_test

import "testing"

func TestBoth(t *testing.T) { t.Parallel() }
func TestOne(t *testing.T)  { t.Parallel(); t.Error("the other one") }
-- panics/a_test.go --
package panics

import "testing"

func TestBefore(t *testing.T) {}
func TestPanic(t *testing.T)  { panic("oh dear") }
func TestAfter(t *testing.T)  {}
-- exits/a_test.go --
package exits

import (
	"log"
	"testing"
)

func TestBefore(t *testing.T) {}
func TestExit(t *testing.T)   { log.Fatal("cannot go on") }
func TestAfter(t *testing.T)  {}
-- exits0/a_test.go --
package exits0

import (
	"os"
	"testing"
)

func TestBefore(t *testing.T) {}
func TestExit(t *testing.T)   { os.Exit(0) }
func TestAfter(t *testing.T)  {}
-- main1/a_test.go --
package main1

import (
	"os"
	"testing"
)

func TestMain(m *testing.M) {
	m.Run()
	os.Exit(3)
}
func TestA(t *testing.T) {}
-- main2/a_test.go --
package main2

import "testing"

func TestMain(m *testing.M) {}
func TestA(t *testing.T)    {}
-- init/a.go --
package initialized

import "os"

func init() { os.Exit(0) }
-- init/a_test.go --
package initialized

import "testing"

func TestA(t *testing.T) {}
"#,
    );
    let report = world.run("on");
    assert!(report.done && report.success, "{report}");
    report.is(COMPILES, "passed");
    report.is(TESTS_COMPILE, "passed");
    for (test, outcome) in [
        ("/plain.TestPass", "passed"),
        ("/plain.TestFail", "failed"),
        ("/plain.TestLies", "failed"),
        ("/plain.TestSkip", "skipped"),
        // It did not do all it does.
        ("/plain.TestSkippedPart", "skipped"),
        ("/plain.TestFailedPart", "failed"),
        ("/plain.FuzzPass", "passed"),
        ("/plain.FuzzFail", "failed"),
        ("/plain.ExampleF", "passed"),
        ("/plain.Example", "failed"),
        ("/same.TestBoth", "passed"),
        ("/same.TestBoth#2", "passed"),
        // Which of the two it was cannot be told.
        ("/same.TestOne", "failed"),
        ("/same.TestOne#2", "failed"),
        ("/panics.TestBefore", "passed"),
        ("/panics.TestPanic", "failed"),
        ("/panics.TestAfter", "failed"),
        // Go does not say which test it was that ended the program.
        ("/exits.TestBefore", "failed"),
        ("/exits.TestExit", "failed"),
        ("/exits.TestAfter", "failed"),
        ("/exits0.TestBefore", "passed"),
        ("/exits0.TestExit", "failed"),
        ("/exits0.TestAfter", "failed"),
        ("/main1.TestA", "failed"),
        ("/main2.TestA", "failed"),
        ("/init.TestA", "failed"),
    ] {
        report.is(test, outcome);
    }
    assert_eq!(report.outcomes.len(), report.discovered.len(), "{report}");
    for said in [
        "the reason",
        "not here",
        "nor here",
        "a part",
        "oh dear",
        "cannot go on",
        "FAILED example.com/cons/panics.TestAfter: there was no result",
        "FAILED example.com/cons/main1: all its tests",
        "ok     example.com/cons/plain.TestPass",
    ] {
        assert!(report.log.contains(said), "{said}\n{report}");
    }
    for (test, why, not) in [
        ("plain.TestFail", "the reason", "a part"),
        ("plain.TestFailedPart", "a part", "the reason"),
        ("panics.TestPanic", "panic: oh dear", "exit status"),
        ("panics.TestAfter", "There was no result", "the reason"),
        ("exits.TestAfter", "cannot go on", "oh dear"),
        ("main1.TestA", "as the program did", "There was no result"),
        ("init.TestA", "There was no result", "as the program did"),
    ] {
        let said = report.why(&format!("example.com/cons/{test}"));
        assert!(said.contains(why) && !said.contains(not), "{test}: {said}");
    }
}

/// What tests say is only told for people, and must not make the report too long for the runner.
#[tokio::test]
async fn failures_are_explained_up_to_a_limit() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut files = "-- a_test.go --
package cons

import (
	\"strings\"
	\"testing\"
)

func fails(t *testing.T) { t.Error(\"begins\" + strings.Repeat(\"\\x01 \", 5000) + \"ends\") }
"
    .to_owned();
    for test in 0..400 {
        files += &format!("func Test{test}(t *testing.T) {{ fails(t) }}\n");
    }
    let report = World::alone(adapter, &files).run("on");
    assert!(report.done, "{:?}", report.why);
    assert_eq!(report.outcomes.len(), 402);
    let said = report.why("example.com/cons.Test0");
    assert!(said.contains("ends") && !said.contains("begins"), "{said}");
    let told: usize = report.why.iter().map(|(_, text)| text.len()).sum();
    assert!((900_000..=1 << 20).contains(&told), "{told}");
}

/// Being cut off says nothing about the tests, so it must not look as if they had failed.
#[tokio::test]
async fn what_is_cut_off_has_no_result() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let module = |body: &str| {
        let files = format!(
            "-- a_test.go --
package cons

import (
	\"fmt\"
	\"syscall\"
	\"testing\"
	\"time\"
)

var _ = fmt.Sprint(syscall.Getpid(), time.Second)

func TestA(t *testing.T) {{}}
func TestB(t *testing.T) {{ fmt.Println(\"last words\"); {body} }}
func TestC(t *testing.T) {{}}
"
        );
        World::alone(adapter, &files)
    };
    // As when there is not enough memory.
    let killed = module("syscall.Kill(syscall.Getpid(), syscall.SIGKILL)").run("on");
    killed.broke_off("the tests of example.com/cons were killed, or not started: signal: killed");
    // What Go says if it cannot start them.
    let unable =
        module("fmt.Println(\"fork/exec /tmp/x.test: permission denied\"); syscall.Exit(1)");
    unable
        .run("on")
        .broke_off("not started: fork/exec /tmp/x.test: permission denied");
    // Go takes this for the end of all tests, and TestB for passed.
    let left = module("syscall.Exit(0)").run("on");
    left.broke_off("the tests of example.com/cons ended in the middle of TestB");
    let hangs = module("time.Sleep(time.Hour)").limit(Duration::from_secs(5));
    let hangs = hangs.run("on");
    hangs.broke_off("the tests took too long");
    // Where it was.
    assert!(hangs.log.contains("time.Sleep"), "{hangs}");
    assert!(hangs.timeout && !killed.timeout && !left.timeout);
    for report in [killed, left, hangs] {
        let started = ["example.com/cons.TestA", "example.com/cons.TestB"];
        assert_eq!(report.started, started, "{report}");
        // That was known before.
        assert_eq!(report.outcomes.len(), 1, "{report}");
        report.is(COMPILES, "passed");
        assert!(report.log.contains("last words"), "{report}");
    }

    // That a test has failed before is not forgotten.
    let report = module(
        "t.Error(\"x\")
}
func TestB2(t *testing.T) {
	time.Sleep(time.Hour)",
    )
    .limit(Duration::from_secs(5))
    .run("on");
    report.is(".TestB", "failed");
    assert!(report.timeout && report.outcomes.len() == 2, "{report}");
}

#[tokio::test]
async fn a_module_without_tests_still_has_to_compile() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::alone(adapter, "-- a.go --\npackage cons\n");
    assert_eq!(world.listed(), [COMPILES, TESTS_COMPILE]);
    world.run("on").all("passed");
    // Nor is a module without packages one that compiles.
    let world = World::alone(adapter, "");
    world.list().broke_off("no packages");
    world.run("on").broke_off("no packages");
}

/// Go's own limit counts from the start of each package, and not before `m.Run`. So somebody else
/// would end the tests first, and nobody would know which one hangs.
#[tokio::test]
async fn there_is_one_limit_for_everything() {
    let Some(adapter) = adapter().await else {
        return;
    };
    // Each for itself: with a single processor, Go runs the tests of one package after another.
    let late = r#"
-- a_test.go --
package cons

import (
	"fmt"
	"os"
	"testing"
	"time"
)

func TestMain(m *testing.M) {
	time.Sleep(HALF * time.Millisecond)
	os.Exit(m.Run())
}
func TestDone(t *testing.T) { fmt.Println("is done") }
func TestHangs(t *testing.T) {
	fmt.Println("waiting for the lease")
	time.Sleep(time.Hour)
}
"#;
    let main = r#"
-- a_test.go --
package cons

import (
	"fmt"
	"testing"
	"time"
)

func TestMain(m *testing.M) {
	fmt.Println("starting the control plane")
	time.Sleep(time.Hour)
}
func TestA(t *testing.T) {}
"#;
    for (tests, reached, says) in [
        (
            late,
            "waiting for the lease",
            [
                "Still running: example.com/cons.TestHangs\n",
                "cons.TestHangs(",
            ],
        ),
        (
            main,
            "starting the control plane",
            [
                "Still running: example.com/cons, between or before its tests\n",
                "cons.TestMain(",
            ],
        ),
    ] {
        for seconds in [8, 16, 32, 64] {
            let limit = Duration::from_secs(seconds);
            let half = (limit.as_millis() / 2).to_string();
            let files = tests.replace("HALF", &half);
            let world = World::alone(adapter, &files).limit(limit);
            let begun = std::time::Instant::now();
            let report = world.run("on");
            let took = begun.elapsed();
            assert!(report.timeout && !report.done, "{report}");
            // On a busy machine it may not have come that far.
            if !report.log.contains(reached) && seconds < 64 {
                continue;
            }
            assert!(took < limit, "{took:?}\n{report}");
            for said in [NO_TIME_LEFT, reached].into_iter().chain(says) {
                assert!(report.log.contains(said), "{said}\n{report}");
            }
            let done = "Still running: example.com/cons.TestDone";
            assert!(!report.log.contains(done), "{report}");
            break;
        }
    }
}

/// For Go a suite of Ginkgo's is one test. That specs were skipped is only in its output.
#[tokio::test]
async fn skipped_specs_count_like_skipped_subtests() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut files = "-- a_test.go --
package cons

import (
	\"fmt\"
	\"testing\"
)

func say(ran, all, failed, pending, skipped int) {
	fmt.Printf(\"Ran %d of %d Specs in 0.001 seconds\\n\", ran, all)
	fmt.Printf(\"SUCCESS! -- %d Passed | %d Failed | %d Pending | %d Skipped\\n\",
		ran-failed, failed, pending, skipped)
}
func colourful(ran, all, pending, skipped int) {
	fmt.Printf(\"\\x1b[1mRan %d of %d Specs in 0.001 seconds\\x1b[0m\\n\", ran, all)
	fmt.Printf(\"\\x1b[38;5;10m\\x1b[1mSUCCESS!\\x1b[0m -- \\x1b[38;5;10m\\x1b[1m%d Passed\\x1b[0m | \"+
		\"\\x1b[38;5;9m\\x1b[1m0 Failed\\x1b[0m | \\x1b[38;5;11m\\x1b[1m%d Pending\\x1b[0m | \"+
		\"\\x1b[38;5;14m\\x1b[1m%d Skipped\\x1b[0m\\n\", ran, pending, skipped)
}
"
    .to_owned();
    let cases = [
        ("All", "say(3, 3, 0, 0, 0)", "passed"),
        ("Empty", "say(0, 0, 0, 0, 0)", "passed"),
        ("Pending", "say(12, 13, 0, 1, 0)", "passed"),
        ("OnlyPending", "say(0, 1, 0, 1, 0)", "skipped"),
        ("None", "say(0, 3, 0, 1, 2)", "skipped"),
        ("Some", "say(20, 30, 0, 0, 10)", "skipped"),
        ("Colours", "colourful(0, 3, 1, 2)", "skipped"),
        ("ColoursAll", "colourful(3, 3, 0, 0)", "passed"),
        (
            "InSubtest",
            "t.Run(\"x\", func(t *testing.T) { say(2, 3, 0, 0, 1) })",
            "skipped",
        ),
        // It never makes anything better.
        ("Failed", "say(3, 3, 0, 0, 0); t.Fail()", "failed"),
        ("SkippedAndFailed", "say(0, 3, 0, 0, 3); t.Fail()", "failed"),
        ("Skipped", "say(3, 3, 0, 0, 0); t.Skip()", "skipped"),
    ];
    for (name, body, _) in cases {
        files += &format!("func Test{name}(t *testing.T) {{ {body} }}\n");
    }
    let report = World::alone(adapter, &files).run("on");
    assert!(report.done, "{report}");
    for (name, _, outcome) in cases {
        report.is(&format!(".Test{name}"), outcome);
    }
    let pending = "example.com/cons.TestPending has pending specs, which nobody expects to run: 1";
    assert!(report.log.contains(pending), "{report}");
}

/// The environment is what the runner says it is, and what the tests need of it works.
#[tokio::test]
async fn tests_get_a_home_and_a_go_command_of_their_own() {
    let Some(adapter) = adapter().await else {
        return;
    };
    std::env::set_var("MAS_GO_TEST_SECRET", "x");
    let world = World::alone(
        adapter,
        r#"
-- a_test.go --
package cons

import (
	"os"
	"os/exec"
	"testing"
)

func TestEnvironment(t *testing.T) {
	home, err := os.UserHomeDir()
	if err != nil {
		t.Fatal(err)
	}
	entries, err := os.ReadDir(home)
	for _, entry := range entries {
		// The go command keeps its own accounts there.
		if entry.Name() != ".config" {
			t.Error(entry)
		}
	}
	if err != nil {
		t.Error(err)
	}
	if s, ok := os.LookupEnv("MAS_GO_TEST_SECRET"); ok {
		t.Error(s)
	}
	if s := os.Getenv("KUBEBUILDER_ASSETS"); s != "/some/where" {
		t.Error(s)
	}
	out, err := exec.Command("go", "list", ".").CombinedOutput()
	if err != nil || string(out) != "example.com/cons\n" {
		t.Errorf("%s %v", out, err)
	}
	// Tests write into the checkout.
	if err := os.WriteFile("written", nil, 0o600); err != nil {
		t.Error(err)
	}
	if err := os.Remove("written"); err != nil {
		t.Error(err)
	}
}
"#,
    )
    .env("KUBEBUILDER_ASSETS", "/some/where")
    // Settings that would change what is tested.
    .env("GOFLAGS", "-tags=none -run=nothing")
    .env("GOOS", "plan9")
    .env("GOWORK", "/no/such/file");
    world.run("on").all("passed");
}

/// Servers and plugins that talk over a socket have such tests, and with `go test` they pass. There
/// the directory of a test is right below `/tmp`, and here it may be 40 characters longer.
#[tokio::test]
async fn tests_can_listen_on_a_socket_in_their_own_directory() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::alone(adapter, SERVES).below(40);
    let report = world.run("on");
    report.all("passed");
    // The rest of a log is only there if something fails.
    let files = SERVES.replace("l.Close()", "l.Close()\n\tt.Fail()");
    let report = World::alone(adapter, &files).below(40).run("on");
    let dirs = served_in(&report.log);
    assert_eq!(dirs.len(), 1, "{report}");
    assert!(dirs[0].len() <= "/tmp".len() + 40, "{dirs:?}");
}
