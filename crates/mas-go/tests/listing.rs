//! Which tests a module is found to have, without running any of them.

mod common;

use common::{adapter, write, Report, World};
use mas_go::{Absence, Answer, Mode, COMPILES, GO, NOT_DOWNLOADED, OWN_GO_MOD, TESTS_COMPILE};

/// Every file is one that `go vet` accepts.
#[tokio::test]
async fn tests_are_told_by_the_rules_of_go_test() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::alone(
        adapter,
        r#"-- cons.go --
package cons

func F() {}
-- a_test.go --
package cons

import (
	"fmt"
	"os"
	"testing"
	other "testing"
)

// Nothing of this runs when the tests are listed.
func init() {
	if os.Getenv("MAS_OLD_PATH") != "" {
		panic("not to be run")
	}
}

func TestMain(m *testing.M) { panic("not to be run") }

func Test(t *testing.T)            {}
func TestA(t *testing.T)           {}
func Test_b(t *testing.T)          {}
func Test1(*testing.T)             {}
func TestÜber(t *other.T)          {}
func TestB(t *testing.T)           { t.Run("sub", func(t *testing.T) {}) }
func FuzzA(f *testing.F)           { f.Fuzz(func(t *testing.T, i int) {}) }
func BenchmarkA(b *testing.B)      {}
func helper(t *testing.T)          {}
func testC(t *testing.T)           {}

type T struct{}

func (T) TestMethod(t *testing.T) {}

func ExampleF() {
	fmt.Println("x")
	// Output: x
}
func ExampleT() {
	// Output:
}
func Example() {
	fmt.Println("only compiled")
}
-- b_test.go --
package cons_test

import "testing"

func TestA(t *testing.T)        {}
func TestExternal(t *testing.T) {}
-- on_test.go --
//go:build !mas_old_path_off

package cons

import "testing"

func TestOnlyOn(t *testing.T) {}
-- off_test.go --
//go:build mas_old_path_off

package cons

import "testing"

func TestOnlyOff(t *testing.T) {}
-- never_test.go --
//go:build ignore

package cons

import "testing"

func TestNever(t *testing.T) {}
-- x_plan9_test.go --
package cons

import "testing"

func TestOtherSystem(t *testing.T) {}
-- sub/deeper/c_test.go --
package deeper

import "testing"

func TestA(t *testing.T) {}
-- untested/u.go --
package untested
-- helpers/h_test.go --
package helpers

func f() {}
-- testdata/t_test.go --
not even Go
-- _old/o_test.go --
not even Go
-- .hidden/h_test.go --
not even Go
-- vendor/example.com/v/v_test.go --
not even Go
-- vendor/modules.txt --
-- nested/go.mod --
module example.com/cons/nested
-- nested/n_test.go --
not even Go
"#,
    );
    let mut expected = vec![
        COMPILES,
        TESTS_COMPILE,
        ".Test",
        ".TestA",
        ".TestA#2",
        ".TestB",
        ".TestExternal",
        ".TestOnlyOn",
        ".Test_b",
        ".Test1",
        ".TestÜber",
        ".FuzzA",
        ".Example",
        ".ExampleF",
        ".ExampleT",
        "/sub/deeper.TestA",
    ];
    // An example without an expected output is not run.
    expected.retain(|t| *t != ".Example");
    expected.sort_unstable();
    let mut listed = world.listed();
    listed.sort_unstable();
    assert_eq!(listed, expected);

    let off = world.start(Mode::List, "off", ".");
    let has = |test: &str| off.discovered.iter().any(|t| t.ends_with(test));
    assert!(has(".TestOnlyOff") && !has(".TestOnlyOn"), "{off}");
}

#[tokio::test]
async fn the_module_can_be_in_a_directory_of_the_repository() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::alone(
        adapter,
        r#"-- svc/go.mod --
module example.com/cons

go 1.24

require example.com/lib v0.0.0

replace example.com/lib => ../lib
-- svc/a_test.go --
package cons

import (
	"testing"

	"example.com/lib"
)

func TestA(t *testing.T) { lib.F() }
-- lib/go.mod --
module example.com/lib
-- lib/lib.go --
package lib

func F() {}
-- other_test.go --
not even Go
"#,
    )
    .asks_alone();
    let report = world.start(Mode::List, "on", "svc");
    let expected = [COMPILES, TESTS_COMPILE, "example.com/cons.TestA"];
    assert_eq!(report.discovered, expected, "{report}");
    // A replacement within the repository is no obstacle.
    let alone = report.alone.unwrap();
    assert_eq!((alone.answer, alone.outside.len()), (Answer::Yes, 0));
    let report = world.start(Mode::Run, "on", "svc");
    report.is(".TestA", "passed");
    assert_eq!(report.outcome(OWN_GO_MOD), None);

    // It is a setting that is wrong then, so it is named.
    let report = world.start(Mode::List, "on", "lib/none");
    report.broke_off("there is no go.mod in the directory \"lib/none\" of the repository");
    assert!(report.log.contains("test_dir"), "{report}");
}

/// Its tests are known all the same, and why it is broken: that shows whoever has to mend it that
/// it was not the change.
#[tokio::test]
async fn what_does_not_compile_to_begin_with_is_told() {
    let Some(adapter) = adapter().await else {
        return;
    };
    for (what, says, file) in [
        (
            "an untested package",
            "b/b.go:3:13: cannot use \"\"",
            "-- b/b.go --\npackage b\n\nvar X int = \"\"\n",
        ),
        (
            "a test",
            "b/b_test.go:3:13: cannot use \"\"",
            "-- b/b_test.go --\npackage b\n\nvar X int = \"\"\n",
        ),
        (
            "the wrong parameter",
            "b/b_test.go:3:1: wrong signature for TestA",
            "-- b/b_test.go --\npackage b\n\nfunc TestA(i int) {}\n",
        ),
        (
            "syntax",
            "b/b_test.go:3:6: ",
            "-- b/b_test.go --\npackage b\n\nfunc {\n",
        ),
        (
            // "go test" would leave it out without a word, if "go vet" did not object.
            "a name that is not quite a test's",
            "b/b_test.go:5:6: Testable has malformed name",
            "-- b/b_test.go --\npackage b\n\nimport \"testing\"\n\nfunc Testable(t *testing.T) {}\n",
        ),
        (
            "vet",
            "b/b.go:5:24: fmt.Printf format %d has arg",
            "-- b/b.go --\npackage b\n\nimport \"fmt\"\n\nfunc F() { fmt.Printf(\"%d\", \"\") }\n",
        ),
        (
            "C in a test",
            "use of cgo in test ",
            "-- b/b_test.go --\npackage b\n\nimport \"C\"\n",
        ),
        (
            "two packages",
            "found packages b (b.go) and c (c.go) in ",
            "-- b/b.go --\npackage b\n-- b/c.go --\npackage c\n",
        ),
        (
            "a missing requirement",
            "b/b.go:3:8: no required module provides package example.com/none",
            "-- b/b.go --\npackage b\n\nimport _ \"example.com/none\"\n",
        ),
        (
            "a program that cannot be linked",
            "function main is undeclared in the main package",
            "-- b/b.go --\npackage main\n",
        ),
        (
            "the name of a directory",
            "malformed import path \"example.com/cons/my b\": invalid char ' '",
            "-- my b/b.go --\npackage b\n",
        ),
        (
            "another name of a directory",
            "directory a@b outside main module or its selected dependencies",
            "-- a@b/b.go --\npackage b\n",
        ),
        (
            "one more",
            "invalid input directory name \"-b\"",
            "-- -b/b.go --\npackage b\n",
        ),
        (
            "the name of a file",
            "invalid input file name \"-b_test.go\"",
            "-- b/-b_test.go --\npackage b\n",
        ),
        (
            "a version in an import",
            "imports example.com/x/y@v2: can only use path@version syntax",
            "-- b/b.go --\npackage b\n\nimport _ \"example.com/x/y@v2\"\n",
        ),
        (
            "a constraint that is none",
            "b.go: parsing //go:build line: unexpected end of expression",
            "-- b/b.go --\n//go:build a &&\n\npackage b\n",
        ),
        (
            "what is no text",
            "b.go: unexpected NUL in input",
            "-- b/b.go --\npackage b\n\0\n",
        ),
        (
            "a flag for the linker",
            "invalid flag in #cgo LDFLAGS: -Wl,-plugin=x",
            "-- b/b.go --\npackage b\n\n// #cgo LDFLAGS: -Wl,-plugin=x\nimport \"C\"\n",
        ),
        (
            "C without cgo",
            "C source files not allowed when not using cgo or SWIG: b.c",
            "-- b/b.go --\npackage b\n-- b/b.c --\nint x;\n",
        ),
        (
            "a function that is nowhere",
            "relocation target runtime.nowhere not defined",
            "-- b/b.go --\npackage main\n\nimport _ \"unsafe\"\n\n\
             //go:linkname x runtime.nowhere\nfunc x()\n\nfunc main() { x() }\n-- b/b.s --\n\n",
        ),
        (
            "files that some systems take for one",
            "case-insensitive file name collision: \"B.go\" and \"b.go\"",
            "-- b/b.go --\npackage b\n-- b/B.go --\npackage b\n",
        ),
        (
            "packages that some systems take for one",
            "case-insensitive import collision: \"example.com/cons/",
            "-- b/b.go --\npackage b\n-- B/b.go --\npackage b\n",
        ),
        (
            "a package of Go's that is only a description",
            "could not import builtin (open : no such file or directory)",
            "-- b/b.go --\npackage b\n\nimport _ \"builtin\"\n",
        ),
        (
            "a directory of Go's that is no package",
            "b/b.go:3:8: package internal is not in std (",
            "-- b/b.go --\npackage b\n\nimport _ \"internal\"\n",
        ),
    ] {
        let world = World::alone(
            adapter,
            &format!(
                "{file}-- a_test.go --\npackage cons\n\nimport \"testing\"\n\n\
                 func TestA(t *testing.T) {{}}\n"
            ),
        );
        let report = world.list();
        assert!(report.done, "{what}: {report}");
        let broken = report.broken.as_deref().unwrap_or_default();
        assert!(broken.contains(says), "{what}: {broken}\n{report}");
        assert!(!broken.contains("# example.com"), "{what}: {broken}");
        // The log has it, too, and once.
        let line = broken.lines().next().unwrap();
        assert_eq!(report.log.matches(line).count(), 1, "{what}: {report}");
        assert!(!report.tests_unknown, "{what}");
        let test_a = "example.com/cons.TestA".to_owned();
        assert!(report.discovered.contains(&test_a), "{what}: {report}");

        // Runs tell which of the two it is.
        let report = world.run("on");
        // The go command refuses to load a package with C in its tests.
        let own = ["C in a test", "the name of a file"].contains(&what)
            || !(file.contains("_test.go") || what == "vet");
        report.is(COMPILES, if own { "failed" } else { "passed" });
        // These compile and are only no programs.
        let linked = !["a program that cannot be linked", "a function that is nowhere"].contains(&what);
        report.is(TESTS_COMPILE, if linked { "failed" } else { "passed" });
        report.is(".TestA", "passed");
    }
    let healthy = World::alone(adapter, "-- a.go --\npackage cons\n").list();
    assert_eq!(healthy.broken, None, "{healthy}");
}

/// Nobody can tell which tests there are, but it is no reason to ask again and again.
#[tokio::test]
async fn a_go_mod_that_cannot_be_read_is_in_the_repository() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let test =
        "-- a_test.go --\npackage cons\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n";
    let world = World::alone(adapter, test).asks_alone();
    let go_mod = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n";
    write(&world.consumer(), &format!("{go_mod}requires it\n"));
    let report = world.list();
    assert_eq!(report.discovered, [COMPILES, TESTS_COMPILE], "{report}");
    // In one sentence, without the places where it was read.
    assert_eq!(
        report.broken.as_deref(),
        Some("go.mod:5: unknown directive: requires")
    );
    assert!(report.tests_unknown && !report.compiles, "{report}");
    assert!(!report.log.contains("errors parsing"), "{report}");
    assert_eq!(report.alone.unwrap().answer, Answer::No);
    let report = world.run("on");
    report.all("failed");
    assert_eq!(
        report.why(COMPILES),
        "go.mod:5: unknown directive: requires"
    );
    write(
        &world.consumer(),
        "-- go.mod --\n\u{feff}module example.com/cons\n",
    );
    let report = world.list();
    let broken = report.broken.unwrap();
    assert!(broken.starts_with("go.mod:1: unexpected input"), "{broken}");

    // The same if the module is fine, but what it needs is not there.
    let vendored = "require example.com/dep v1.0.0\n-- vendor/modules.txt --\n";
    write(&world.consumer(), &format!("{go_mod}{vendored}"));
    let report = world.list();
    assert!(report.tests_unknown);
    let broken = report.broken.unwrap();
    assert!(broken.contains("inconsistent vendoring"), "{broken}");
    world.run("on").all("failed");
}

/// No other is downloaded, whatever somebody has set.
#[tokio::test]
async fn a_repository_that_asks_for_a_newer_go_is_told_so() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let version = adapter.go.version().trim_start_matches("go");
    let install =
        format!("asks for Go 1.999, but this machine has Go {version}. Install Go 1.999 or newer");
    let world = World::alone(
        adapter,
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.999\n-- a.go --\npackage cons\n",
    )
    .env("GOTOOLCHAIN", "auto");
    // That is a lack of this machine, like a module that it cannot download.
    let lacks = |report: &Report, what: &str| {
        report.broke_off(&format!("{what} {install}"));
        assert!(!report.log.contains("GOTOOLCHAIN"), "{report}");
        assert!(!report.log.contains(NOT_DOWNLOADED), "{report}");
        assert_eq!(report.missing_for(COMPILES), ["go 1.999"]);
        let missing = report.missing[0].1[0].clone();
        assert_eq!(missing.module, GO);
        assert_eq!(missing.reason, Some(Absence::Unavailable));
        // Fetching says nothing of it, and does not take the reason away.
        assert_eq!(missing.clone().explained_by(&[]), missing);
        assert_eq!(
            missing.to_string(),
            "Go 1.999: the one on this machine is older"
        );
    };
    for report in [world.list(), world.run("on")] {
        lacks(&report, "go.mod");
    }
    // It can have what an older one does not know.
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.999\n\nfuture ./x\n",
    );
    for report in [world.list(), world.run("on")] {
        lacks(&report, "go.mod");
    }
    // Otherwise that is a mistake.
    let mistake = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nfuture ./x\n";
    write(&world.consumer(), mistake);
    let report = world.run("on");
    report.all("failed");
    let why = "go.mod:5: unknown directive: future";
    assert!(report.log.contains(why), "{report}");

    let cons = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire (\n\
         \texample.com/prov/api v1.0.0\n\texample.com/dep v1.0.0\n)\n\n\
         replace example.com/dep => ./dep\n-- a.go --\npackage cons\n\n\
         import _ \"example.com/dep\"\nimport _ \"example.com/prov/api\"\n-- dep/d.go --\npackage dep\n";
    let api = "-- api/a.go --\npackage api\n\
         -- api/go.mod --\nmodule example.com/prov/api\n\ngo 1.999\n";
    let dep = "-- dep/go.mod --\nmodule example.com/dep\n";
    let world = World::new(adapter, &format!("{cons}{dep}"), api);
    for report in [world.list(), world.run("off")] {
        lacks(&report, "the provider's api/go.mod");
    }
    let dep = "-- dep/go.mod --\nmodule example.com/dep\n\ngo 1.999\n";
    let world = World::new(
        adapter,
        &format!("{cons}{dep}"),
        &api.replace("1.999", "1.24"),
    );
    lacks(&world.list(), "./dep");
}

/// What the realm says about its packages.
#[tokio::test]
async fn build_tags_are_set_and_packages_can_be_left_out() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let test = |package: &str, name: &str, body: &str| {
        format!(
            "package {package}\n\nimport \"testing\"\n\nfunc {name}(t *testing.T) {{ {body} }}\n"
        )
    };
    let files = [
        format!("-- a_test.go --\n{}", test("cons", "TestA", "")),
        format!(
            "-- i_test.go --\n//go:build integration && more\n\n{}",
            test("cons", "TestTagged", "")
        ),
        format!(
            "-- test/e2e/e_test.go --\n{}\nfunc TestMain(m *testing.M) {{ panic(\"no cluster\") }}\n",
            test("e2e", "TestCluster", "")
        ),
        format!("-- test/e2e/deeper/d_test.go --\n{}", test("deeper", "TestDeeper", "t.Fail()")),
        format!("-- test/e2epart/p_test.go --\n{}", test("e2epart", "TestPart", "")),
    ];
    let mut world = World::alone(adapter, &files.concat());
    world.settings.build_tags = vec!["integration".into(), "more".into()];
    world.settings.skip_packages = vec!["./test/e2e/...".into(), "./nowhere/...".into()];
    // That is the only way to set them.
    let mut world = world.env("GOFLAGS", "-tags=others");
    let mut listed = world.listed();
    listed.sort();
    let expected = [
        ".TestA",
        ".TestTagged",
        "/test/e2epart.TestPart",
        COMPILES,
        TESTS_COMPILE,
    ];
    assert_eq!(listed, expected);
    // Somebody may have misspelt it.
    let report = world.list();
    let flags =
        "GOFLAGS (-tags=others) is not used. Build tags are set by build_tags in the table \
                 go of the realm.";
    // It is not among what is said about downloads or tests.
    for report in [&report, &world.fetch()] {
        assert_eq!(report.notes, [flags], "{report}");
        assert!(!report.log.contains("GOFLAGS"), "{report}");
    }
    assert!(
        report.log.contains("no package matches ./nowhere/..."),
        "{report}"
    );
    assert_eq!(report.ignored, [""; 0]);
    let left_out = ["test/e2e/deeper/d_test.go", "test/e2e/e_test.go"];
    assert_eq!(report.left_out, left_out);
    world.run("on").all("passed");

    // Without the tags one of them is there for nobody.
    let tags = std::mem::take(&mut world.settings.build_tags);
    assert_eq!(world.list().ignored, ["i_test.go"]);
    world.settings.build_tags = tags;

    // They still have to compile.
    write(
        &world.consumer(),
        "-- test/e2e/deeper/x_test.go --\npackage deeper\n\nvar x int = \"\"\n",
    );
    assert!(world.list().broken.unwrap().contains("x_test.go:3:13"));
    let report = world.run("on");
    report.is(TESTS_COMPILE, "failed");
    report.is(COMPILES, "passed");
    report.is(".TestA", "passed");
    assert!(report.log.contains("x_test.go:3:13"), "{report}");

    // All of them can be left out.
    world.settings.skip_packages = vec!["./...".into()];
    assert_eq!(world.listed(), [COMPILES, TESTS_COMPILE]);
    world.run("on").is(TESTS_COMPILE, "failed");
}

/// Tests that nobody runs do not show in a list of those that somebody does.
#[tokio::test]
async fn files_with_tests_that_the_build_ignores_are_named() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::alone(
        adapter,
        r#"
-- a_test.go --
package cons

import "testing"

func TestA(t *testing.T) {}
-- old_test.go --
//go:build !mas_old_path_off

package cons
-- e2e/one_test.go --
//go:build e2e || (integration && !e2e)

package e2e
-- e2e/any_plan9_test.go --
package e2e
-- e2e/plain.go --
//go:build e2e

package e2e
-- e2e/testdata/x_test.go --
//go:build e2e

package x
-- _old/x_test.go --
//go:build e2e

package old
-- vendor/example.com/x/x_test.go --
//go:build e2e

package x
-- api/go.mod --
module example.com/cons/api

go 1.24
-- api/x_test.go --
//go:build e2e

package api
"#,
    );
    let listed = world.list();
    assert_eq!(listed.ignored, ["e2e/any_plan9_test.go", "e2e/one_test.go"]);
    let without = world.start(Mode::List, "off", ".").ignored;
    let expected = ["e2e/any_plan9_test.go", "e2e/one_test.go", "old_test.go"];
    assert_eq!(without, expected);
    assert_eq!(listed.reaches_provider, None);
}

/// Whoever writes tests before the code cannot see from the compiler alone whether they can ever
/// compile: the first missing package hides all that is wrong besides.
#[tokio::test]
async fn mistakes_that_no_other_file_can_mend_are_named() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::alone(
        adapter,
        r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/lib v1.0.0
-- a.go --
package cons
-- api/go.mod --
module example.com/cons/api

go 1.24
-- new_test.go --
package cons_test

import (
	"testing"

	"example.com/cons"
	"example.com/cons/api/v2"
	"example.com/cons/later"
	"example.com/lib/more"
)

func TestNew(t *testing.T) { later.X(cons.New, v2.X, more.X) }
-- e2e_test.go --
//go:build e2e

pakage cons_test
"#,
    );
    let listed = world.list();
    assert!(listed.broken.is_some(), "{listed}");
    assert_eq!(listed.hopeless, [""; 0], "a change can bring all of these");

    write(
        &world.consumer(),
        "-- typo_test.go --\npackage cons_test\n\nimport (\n\t\"example.com/con/later\"\n\t\
         \"fmtt\"\n\t\"testing\"\n)\n\nfunc TestTypo(t *testing.T) { later.X(fmtt.X) }\n\
         -- x/open_test.go --\npackage x\n\nfunc TestOpen() {\n\
         -- y/word_test.go --\npakage y\n\
         -- z/odd_test.go --\npackage z\n\nimport (\n\t\"a\\x00b\"\n\t\"fmtt//x\"\n)\n",
    );
    let expected = [
        "typo_test.go:4:2: example.com/con/later is in no module that go.mod requires",
        "typo_test.go:5:2: fmtt is in no module that go.mod requires",
        "x/open_test.go:3:19: expected '}', found 'EOF'",
        "y/word_test.go:1:1: expected 'package', found pakage",
        "z/odd_test.go:4:2: \"a\\x00b\" is no path of a package",
        "z/odd_test.go:5:2: fmtt/x is in no module that go.mod requires",
    ];
    assert_eq!(world.list().hopeless, expected);
}

/// Some directories hold programs for another system only. Everybody else tests such a repository
/// without a complaint.
#[tokio::test]
async fn a_program_for_another_system_does_not_count() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let main = |header: &str| format!("{header}package main\n\nfunc main() {{}}\n");
    let files = "-- a_test.go --\npackage cons\n\nimport \"testing\"\n\n\
                 func TestA(t *testing.T) {}\n-- wasm/stub.go --\npackage main\n";
    let program = |name: &str, header: &str| format!("{files}-- wasm/{name} --\n{}", main(header));
    let world =
        World::alone(adapter, &program("main.go", "//go:build js && wasm\n\n")).asks_alone();
    let said = "example.com/cons/wasm is not linked: its function main is in wasm/main.go, which \
                build constraints leave out here";
    let listed = world.list();
    assert_eq!(listed.broken, None, "{listed}");
    assert_eq!(listed.alone.as_ref().unwrap().answer, Answer::Yes);
    assert!(listed.log.contains(said), "{listed}");
    let report = world.run("on");
    report.all("passed");
    assert!(report.log.contains(said), "{report}");
    World::alone(adapter, &program("main_plan9.go", ""))
        .run("on")
        .all("passed");

    // Everything else that is wrong still counts, there and elsewhere.
    write(&world.consumer(), "-- b/b.go --\npackage main\n");
    let report = world.run("on");
    report.is(COMPILES, "failed");
    let why = report.why(COMPILES);
    assert!(
        why.contains("example.com/cons/b: ") && !why.contains("/wasm"),
        "{why}"
    );

    // Nor is a program one because of a tool that is nobody's program, or of what is no program.
    for files in [
        program("gen.go", "//go:build ignore\n\n"),
        program("gen.go", "//go:build ignore && linux\n\n"),
        format!("{files}-- wasm/other.go --\n//go:build js\n\npackage main\n"),
    ] {
        let world = World::alone(adapter, &files);
        world.run("on").is(COMPILES, "failed");
        assert!(world.list().broken.is_some());
    }
}

/// Neither are they run, nor does anybody notice if a patch changes them.
#[tokio::test]
async fn other_modules_with_tests_are_named() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let module = |dir: &str, name: &str| {
        format!(
            "-- {dir}go.mod --\nmodule example.com/{name}\n\ngo 1.24\n-- {dir}a.go --\npackage a\n"
        )
    };
    let test = |file: &str| format!("-- {file} --\npackage a\n");
    let files = [
        module("", "root"),
        test("a_test.go"),
        module("svc/", "cons"),
        test("svc/a_test.go"),
        module("svc/lib/", "cons/lib"),
        test("svc/lib/deeper/a_test.go"),
        // Without tests, except for those of a module in it.
        module("tools/", "tools"),
        module("tools/gen/", "tools/gen"),
        test("tools/gen/a_test.go"),
        // None of these is a package of anybody's.
        module("svc/testdata/m/", "m"),
        test("svc/testdata/m/a_test.go"),
        module("_old/", "old"),
        test("_old/a_test.go"),
        module("vendor/example.com/x/", "x"),
        test("vendor/example.com/x/a_test.go"),
        test("tools/testdata/a_test.go"),
    ];
    let world = World::alone(adapter, &files.concat());
    let report = world.start(Mode::List, "on", "svc");
    assert_eq!(report.nested, [".", "svc/lib", "tools/gen"], "{report}");
    let report = world.start(Mode::List, "on", "svc/lib");
    assert_eq!(report.nested, [".", "svc", "tools/gen"], "{report}");
}

/// Whoever works with a workspace does not notice what go.mod lacks.
#[tokio::test]
async fn what_only_a_workspace_provides_is_said_to_need_a_replace() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let files = "-- go.work --\ngo 1.24\n\nuse (\n\t./svc\n\t./api\n)\n\
        -- api/go.mod --\nmodule example.com/api\n\ngo 1.24\n-- api/a.go --\npackage api\n\
        -- svc/go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire example.com/api v0.1.0\n\
        -- svc/a.go --\npackage cons\n\nimport _ \"example.com/api\"\n";
    let hint =
        "\ngo.work is not used here, as others who use this module have none. go.mod needs a \
                line \"replace example.com/api => ../api\"";
    let world = World::alone(adapter, files);
    let sums = "-- svc/go.sum --\n\
        example.com/api v0.1.0 h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\n\
        example.com/api v0.1.0/go.mod h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\n";
    let broken = |world: &World| {
        let report = world.start(Mode::List, "on", "svc");
        report.broken.unwrap_or_default()
    };
    let text = broken(&world);
    assert!(
        text.contains("missing go.sum entry") && text.ends_with(hint),
        "{text}"
    );
    let report = world.start(Mode::Run, "on", "svc");
    assert!(report.why(COMPILES).ends_with(hint), "{report}");
    // Somebody else might have it.
    write(&world.consumer(), sums);
    world.start(Mode::List, "on", "svc").broke_off(hint.trim());

    // Not if nothing is missing, or the workspace is about others.
    write(
        &world.consumer(),
        "-- svc/a.go --\npackage cons\n\nvar x int = \"\"\n",
    );
    let text = broken(&world);
    assert!(
        text.contains("svc/a.go:3:13") || text.contains("a.go:3:13"),
        "{text}"
    );
    assert!(!text.contains("go.work"), "{text}");
    write(
        &world.consumer(),
        "-- svc/go.mod --\nmodule example.com/cons\n\ngo 1.24\n-- svc/a.go --\npackage cons\n\n\
         import _ \"example.com/none\"\n",
    );
    let text = broken(&world);
    assert!(
        text.contains("no required module provides package example.com/none"),
        "{text}"
    );
    assert!(!text.contains("go.work"), "{text}");
    write(
        &world.consumer(),
        "-- svc/a.go --\npackage cons\n\nimport _ \"example.com/api\"\n",
    );
    assert!(broken(&world).ends_with(hint));
    write(&world.consumer(), "-- go.work --\ngo 1.24\n\nuse ./api\n");
    let text = broken(&world);
    assert!(!text.is_empty() && !text.contains("go.work"), "{text}");
}
