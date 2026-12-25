//! The tests with the version of the provider that go.mod names: whoever merges a patch has a branch
//! on which nobody replaces anything.

mod common;

use std::time::Duration;

use common::{adapter, write, Adapter, Report, World};
use mas_go::{Answer, NOT_ALONE, OWN_GO_MOD, TESTS_NOT_ALONE};

/// It takes the provider's answers as they come over a wire, so nothing is missing when it is built
/// with a version of the provider that does not know them yet.
const CONSUMER: &str = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- bill/bill.go --
package bill

import (
	"encoding/json"

	"example.com/prov"
)

// Amount is 0 if there is none.
func Amount() int {
	fields := map[string]int{}
	_ = json.Unmarshal([]byte(prov.Get()), &fields)
	return fields[Field]
}

const Field = "cents"
-- bill/bill_test.go --
package bill

import (
	"os"
	"testing"
	"time"
)

func TestAmount(t *testing.T) {
	count(t)
	if got := Amount(); got != 5 {
		t.Errorf("the amount is %d", got)
	}
}
func TestOther(t *testing.T) {}

func count(t *testing.T) {
	file, err := os.OpenFile(os.Getenv("COUNT"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	file.WriteString(t.Name() + "\n")
	time.Sleep(TAKES)
}
-- bill/takes_test.go --
package bill

const TAKES = 0
-- only/only_test.go --
package only

import (
	"testing"

	"example.com/cons/bill"
)

func TestThrough(t *testing.T) {
	if got := bill.Amount(); got != 5 {
		t.Errorf("through another package it is %d", got)
	}
}
-- plain/plain_test.go --
package plain

import (
	"os"
	"testing"
)

func TestPlain(t *testing.T) {
	file, err := os.OpenFile(os.Getenv("COUNT"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	file.WriteString(t.Name() + "\n")
}
"#;

const PROVIDER: &str = r#"
-- go.mod --
module example.com/prov

go 1.24
-- old.go --
//go:build !mas_old_path_off

package prov

func Get() string { return `{"cents": 5, "amount": 5}` }
-- new.go --
//go:build mas_old_path_off

package prov

func Get() string { return `{"amount": 5}` }
"#;

/// What the agent changes.
fn adapt(world: &World) {
    let file = world.consumer().join("bill/bill.go");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(file, text.replace("\"cents\"", "\"amount\"")).unwrap();
}

/// A consumer whose go.mod names a version without the new field, and one with it that it can have.
fn world(adapter: &'static Adapter) -> World {
    let world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    let count = world.path("count");
    let world = world.env("COUNT", count);
    for (version, answer) in [
        ("v1.0.0", "{\"cents\": 5}"),
        ("v1.1.0", "{\"cents\": 5, \"amount\": 5}"),
    ] {
        let files = format!(
            "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- get.go --\npackage prov\n\n\
             func Get() string {{ return `{answer}` }}\n"
        );
        world.publish("example.com/prov", version, &files);
    }
    world.go(&["mod", "tidy"]);
    world
}

/// How often each test was run since the last time this was asked.
fn counted(world: &World) -> [usize; 2] {
    let text = std::fs::read_to_string(world.path("count")).unwrap_or_default();
    let _ = std::fs::remove_file(world.path("count"));
    ["TestAmount\n", "TestPlain\n"].map(|test| text.matches(test).count())
}

/// Everything compiles, so the build alone does not show it.
#[tokio::test]
async fn an_adapted_branch_must_pass_its_own_tests() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = world(adapter);
    world.is_the_base();
    let on = world.run("on");
    on.all("passed");
    on.is(OWN_GO_MOD, "passed");
    // What has nothing of the provider's in it is not run again.
    assert_eq!(counted(&world), [2, 1]);

    adapt(&world);
    let on = world.run("on");
    assert!(on.done, "{on}");
    for test in ["/bill.TestAmount", "/only.TestThrough", "/plain.TestPlain"] {
        on.is(test, "passed");
    }
    on.is(OWN_GO_MOD, "failed");
    let why = on.why(OWN_GO_MOD);
    for said in [
        "with example.com/prov v1.0.0, which go.mod names",
        "example.com/cons/bill.TestAmount",
        "the amount is 0",
        "example.com/cons/only.TestThrough",
        "through another package it is 0",
    ] {
        assert!(why.contains(said), "{said}\n{why}");
    }
    assert!(
        !why.contains("TestOther") && !why.contains("TestPlain"),
        "{why}"
    );
    assert!(on.log.contains(TESTS_NOT_ALONE), "{on}");
    assert!(!on.log.contains(NOT_ALONE), "{on}");
    // It is said once that a test runs, and what it did there.
    assert_eq!(on.log.matches("bill.TestOther").count(), 1, "{on}");

    // Without the old behaviour it is only built, as nothing published is without that.
    counted(&world);
    let off = world.run("off");
    off.all("passed");
    off.is(OWN_GO_MOD, "passed");
    assert_eq!(counted(&world), [1, 1]);

    world.go(&["get", "example.com/prov@v1.1.0"]);
    assert!(world.fetch().done);
    world.run("on").all("passed");

    // The same with a vendor directory, which others then build with.
    world.go(&["mod", "vendor"]);
    world.run("on").all("passed");
    world.go(&["get", "example.com/prov@v1.0.0"]);
    world.go(&["mod", "vendor"]);
    let on = world.run("on");
    on.is(OWN_GO_MOD, "failed");
    assert!(on.why(OWN_GO_MOD).contains("the amount is 0"), "{on}");
}

/// It is about what go.mod names, not about tests that fail anyway, and not about realms of which
/// nobody knows that they were in order without the provider's checkout.
#[tokio::test]
async fn only_what_passes_with_the_checkout_has_to_pass_without_it() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = world(adapter);
    world.is_the_base();
    adapt(&world);
    world.go(&["get", "example.com/prov@v1.1.0"]);
    assert!(world.fetch().done);
    write(
        &world.consumer(),
        "-- bill/fails_test.go --\npackage bill\n\nimport \"testing\"\n\n\
         func TestFails(t *testing.T) { t.Error(\"anyway\") }\n\
         func TestSkips(t *testing.T) { t.Skip() }\n",
    );
    let on = world.run("on");
    on.is("/bill.TestFails", "failed");
    on.is(OWN_GO_MOD, "passed");

    // If only the published version makes the program end, all its tests have failed.
    let ends = "-- bill/main_test.go --\npackage bill\n\nimport (\n\t\"fmt\"\n\t\"os\"\n\
                \t\"testing\"\n)\n\nfunc TestMain(m *testing.M) {\n\tif Amount() == 0 {\n\
                \t\tfmt.Println(\"there is nothing to test\")\n\t\tos.Exit(3)\n\t}\n\
                \tos.Exit(m.Run())\n}\n";
    write(&world.consumer(), ends);
    world.go(&["get", "example.com/prov@v1.0.0"]);
    let on = world.run("on");
    on.is("/bill.TestAmount", "passed");
    on.is(OWN_GO_MOD, "failed");
    let why = on.why(OWN_GO_MOD);
    assert!(why.contains("there is nothing to test"), "{why}");
    assert!(why.contains("bill.TestOther"), "{why}");
    assert!(!why.contains("TestFails"), "{why}");

    // The branch did not build alone before.
    let go_mod = std::fs::read_to_string(world.consumer().join("go.mod")).unwrap();
    std::fs::remove_file(world.consumer().join("go.sum")).unwrap();
    let base = world.is_the_base().alone.unwrap();
    assert_eq!(base.answer, Answer::No, "{go_mod}");
    counted(&world);
    let on = world.run("on");
    assert_eq!(on.outcome(OWN_GO_MOD), None, "{on}");
    assert_eq!(counted(&world), [1, 1]);
}

/// Tests can wait for what the old version never says. That is no lack of time.
#[tokio::test]
async fn tests_that_hang_without_the_checkout_have_failed() {
    let Some(adapter) = adapter().await else {
        return;
    };
    for seconds in [20, 40, 80] {
        let mut world = world(adapter).limit(Duration::from_secs(300));
        write(
            &world.consumer(),
            "-- only/only_test.go --\npackage only\n\
             -- bill/bill_test.go --\npackage bill\n\nimport (\n\t\"testing\"\n\t\"time\"\n)\n\n\
             func TestDone(t *testing.T) { time.Sleep(TAKES) }\n\
             func TestWaits(t *testing.T) {\n\tfor Amount() == 0 {\n\
             \t\ttime.Sleep(time.Millisecond)\n\t}\n}\n",
        );
        world.is_the_base();
        adapt(&world);
        let world = world.limit(Duration::from_secs(seconds));
        let on = world.run("on");
        if !on.done && seconds < 80 {
            continue; // On a busy machine it may not have come that far.
        }
        assert!(on.done && !on.timeout, "{on}");
        on.is("/bill.TestWaits", "passed");
        if on.outcome(OWN_GO_MOD) == Some("passed") && seconds < 80 {
            continue;
        }
        on.is(OWN_GO_MOD, "failed");
        let why = on.why(OWN_GO_MOD);
        for said in [
            "were not done after",
            "Still running: example.com/cons/bill.TestWaits\n",
            "bill.TestWaits(",
        ] {
            assert!(why.contains(said), "{said}\n{why}");
        }
        return;
    }
}

/// Has a test of the consumer take so long that there is time for it once, but not twice. `adapted`
/// says whether another one before it fails the second time. On a busy machine it may take more
/// than one attempt.
fn run_out_of_time(adapter: &'static Adapter, adapted: bool) -> Report {
    let mut seconds = 10;
    loop {
        let mut world = world(adapter);
        world.is_the_base();
        let takes = seconds * 600_000_000u64;
        write(
            &world.consumer(),
            &format!(
                "-- bill/takes_test.go --\npackage bill\n\nconst TAKES = {takes}\n\
                 -- bill/a_test.go --\npackage bill\n\nimport \"testing\"\n\n\
                 func TestQuick(t *testing.T) {{\n\tif Amount() != 5 {{\n\
                 \t\tt.Error(\"too little\")\n\t}}\n}}\n"
            ),
        );
        if adapted {
            adapt(&world);
        }
        let on = world.limit(Duration::from_secs(seconds)).run("on");
        if on.done || seconds >= 80 {
            // What was found out before counts.
            assert!(on.done && !on.timeout, "{on}");
            on.is("/bill.TestAmount", "passed");
            return on;
        }
        seconds *= 2;
    }
}

const NOT_CHECKED: &str = "Not checked: whether the tests pass with the version of the provider \
                           that go.mod names, too. ";

/// Time for the tests of a slow repository once, but not twice.
#[tokio::test]
async fn a_lack_of_time_for_the_own_tests_is_no_result() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let on = run_out_of_time(adapter, false);
    on.all("passed");
    let why = format!("{NOT_CHECKED}There was no time left");
    assert!(on.log.contains(&why), "{on}");
}

/// What has failed by then is no question of time.
#[tokio::test]
async fn own_tests_that_have_failed_count_if_time_runs_out() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let on = run_out_of_time(adapter, true);
    on.is(OWN_GO_MOD, "failed");
    let why = on.why(OWN_GO_MOD);
    assert!(why.contains("example.com/cons/bill.TestQuick\n"), "{why}");
    assert!(why.contains("too little"), "{why}");
    // Of that one nobody knows.
    assert!(!why.contains("TestAmount"), "{why}");
}

/// Modules that only tests need, in the versions that go.mod names, are downloaded as well.
#[tokio::test]
async fn the_modules_of_the_own_tests_are_there_too() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let provider = PROVIDER.replace("go 1.24", "go 1.24\n\nrequire example.com/dep v1.1.0");
    let world = World::new(adapter, CONSUMER, &provider).with_proxy();
    let count = world.path("count");
    let mut world = world.env("COUNT", count);
    let go_mod = |of: &str| format!("-- go.mod --\nmodule example.com/{of}\n\ngo 1.24\n");
    let get = "-- get.go --\npackage prov\n\nfunc Get() string { return `{\"cents\": 5}` }\n";
    world.publish("example.com/prov", "v1.0.0", &(go_mod("prov") + get));
    let files = go_mod("dep") + "-- dep.go --\npackage dep\n";
    for version in ["v1.0.0", "v1.1.0"] {
        world.publish("example.com/dep", version, &files);
    }
    write(
        &world.consumer(),
        "-- bill/dep_test.go --\npackage bill\n\nimport _ \"example.com/dep\"\n",
    );
    world.go(&["get", "example.com/dep@v1.0.0"]);
    world.go(&["mod", "tidy"]);
    std::fs::remove_dir_all(world.path("module-cache/cache/download")).unwrap();
    world.is_the_base();
    let on = world.run("on");
    assert_eq!(on.missing.len(), 0, "{on}");
    on.all("passed");
    on.is(OWN_GO_MOD, "passed");
    assert_eq!(counted(&world), [2, 1]);

    // It is as open as for the build if one is not there.
    let cached = world.path("module-cache/cache/download/example.com/dep/@v");
    for file in ["v1.0.0.zip", "v1.0.0.ziphash"] {
        std::fs::remove_file(cached.join(file)).unwrap();
    }
    let on = world.run("on");
    assert!(on.done, "{on}");
    assert_eq!(on.missing_for(OWN_GO_MOD), ["example.com/dep v1.0.0"]);
    on.is("/bill.TestAmount", "passed");
}

/// Only its tests use the provider.
const FOR_TESTS_ONLY: &str = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- a.go --
package cons

const X = 5
-- a_test.go --
package cons

import (
	"testing"

	"example.com/prov"
)

func TestA(t *testing.T) {
	if prov.X != X {
		t.Error(prov.X)
	}
}
"#;

/// The build needs nothing of the provider's then. Whether tests pass without its checkout, nobody
/// can tell here if a module for them is missing and was before. That is as for a build of which it
/// is not known, and must not stop the realm for good.
#[tokio::test]
async fn a_machine_that_could_not_build_the_own_tests_before_says_nothing_of_them() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let provider = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n\
                    -- x.go --\npackage prov\n\nconst X = 5\n";
    let sums = |version: &str| {
        let hash = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
        let of = format!("example.com/prov {version}");
        format!("-- go.sum --\n{of} {hash}\n{of}/go.mod {hash}\n")
    };
    let mut world = World::new(adapter, FOR_TESTS_ONLY, provider).with_proxy();
    write(&world.consumer(), &sums("v1.0.0"));
    let base = world.is_the_base().alone.unwrap();
    assert_eq!(base.answer, Answer::Yes);
    let why = "needs a module that could not be downloaded: example.com/prov v1.0.0";
    assert!(base.text.contains(why), "{}", base.text);
    write(
        &world.consumer(),
        "-- a.go --\npackage cons\n\nconst X = 2 + 3\n",
    );
    let on = world.run("on");
    on.all("passed");
    assert_eq!(on.missing.len(), 0, "{on}");
    assert!(on.log.contains(NOT_CHECKED) && on.log.contains(why), "{on}");
    // Another version can be had, and what it does counts.
    let other = provider.replace("X = 5", "X = 6");
    world.publish("example.com/prov", "v1.1.0", &other);
    std::fs::remove_file(world.consumer().join("go.sum")).unwrap();
    world.go(&["mod", "edit", "-require=example.com/prov@v1.1.0"]);
    world.go(&["mod", "tidy"]);
    assert!(world.fetch().done);
    world.run("on").is(OWN_GO_MOD, "failed");

    // If it could, it matters that the patch names a version that nobody has.
    world.publish("example.com/prov", "v1.0.0", provider);
    std::fs::remove_file(world.consumer().join("go.sum")).unwrap();
    world.go(&["mod", "edit", "-require=example.com/prov@v1.0.0"]);
    world.go(&["mod", "tidy"]);
    // That has downloaded it. Usually nothing does before a listing asks.
    std::fs::remove_dir_all(world.path("module-cache/cache/download")).unwrap();
    let base = world.is_the_base().alone.unwrap();
    assert_eq!((base.answer, base.text), (Answer::Yes, String::new()));
    world.run("on").all("passed");
    world.go(&["mod", "edit", "-require=example.com/prov@v1.9.9"]);
    write(&world.consumer(), &sums("v1.9.9"));
    assert!(world.fetch().done);
    let on = world.run("on");
    assert!(on.done, "{on}");
    assert_eq!(on.missing_for(OWN_GO_MOD), ["example.com/prov v1.9.9"]);
}
