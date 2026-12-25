//! Which tests a module is found to have, without running any of them.

mod common;

use common::{adapter, World};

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
        "go build ./...",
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

    let off = world.start(mas_go::Mode::List, "off", ".");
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
    .with_own_go_mod();
    let report = world.start(mas_go::Mode::List, "on", "svc");
    // Without a provider it is not asked whether it builds without one.
    let expected = ["go build ./...", "example.com/cons.TestA"];
    assert_eq!(report.discovered, expected, "{report}");
    let report = world.start(mas_go::Mode::Run, "on", "svc");
    report.is(".TestA", "passed");
    // A replacement within the repository is no obstacle.
    report.is(mas_go::OWN_GO_MOD, "passed");

    std::fs::remove_file(world.consumer().join("go.mod")).unwrap();
    world.list().broke_off("there is no go.mod in ");
}

/// Otherwise nobody could tell later whether a patch, or the provider, broke it.
#[tokio::test]
async fn what_does_not_compile_to_begin_with_is_not_listed() {
    let Some(adapter) = adapter().await else {
        return;
    };
    for (what, file) in [
        (
            "an untested package",
            "-- b/b.go --\npackage b\n\nvar X int = \"\"\n",
        ),
        (
            "a test",
            "-- b/b_test.go --\npackage b\n\nvar X int = \"\"\n",
        ),
        (
            "the wrong parameter",
            "-- b/b_test.go --\npackage b\n\nfunc TestA(i int) {}\n",
        ),
        ("syntax", "-- b/b_test.go --\npackage b\n\nfunc {\n"),
        (
            // "go test" would leave it out without a word, if "go vet" did not object.
            "a name that is not quite a test's",
            "-- b/b_test.go --\npackage b\n\nimport \"testing\"\n\nfunc Testable(t *testing.T) {}\n",
        ),
        (
            "vet",
            "-- b/b.go --\npackage b\n\nimport \"fmt\"\n\nfunc F() { fmt.Printf(\"%d\", \"\") }\n",
        ),
        (
            "two packages",
            "-- b/b.go --\npackage b\n-- b/c.go --\npackage c\n",
        ),
        (
            "a missing requirement",
            "-- b/b.go --\npackage b\n\nimport _ \"example.com/none\"\n",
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
        report.broke_off("does not compile although nothing was changed: example.com/cons/b");
        assert!(report.discovered.is_empty(), "{what}: {report}");
    }
}

#[tokio::test]
async fn a_repository_that_asks_for_a_newer_go_is_told_so() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::alone(
        adapter,
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.999\n-- a.go --\npackage cons\n",
    );
    for report in [world.list(), world.run("on")] {
        report.broke_off("go.mod requires go >= 1.999");
    }
}
