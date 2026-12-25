//! What of a consumer uses the provider: its code or only its tests, and what is gone or what is
//! still there.

mod common;

use common::{adapter, write, World};
use mas_go::{COMPILES, FOR_NOTHING, FOR_TESTS, TESTS_COMPILE};

/// The code has nothing to adapt: it does not use what goes.
const CONSUMER: &str = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- a.go --
package cons

import "example.com/prov/prices"

type Entry struct {
	prices.Price
	N int
}

func New() Entry { return Entry{} }

func Head(p prices.Price) int { return p.Amount }
-- prices/p.go --
package prices

const Own = 1
"#;

const PROVIDER: &str = r#"
-- go.mod --
module example.com/prov

go 1.24
-- prices/old.go --
//go:build !mas_old_path_off

package prices

type Price struct{ Cents, Amount int }

func (Price) Old() int { return 1 }

type Gone int

func Get() Price        { return Price{} }
func Of(a int) int      { return a }
func Two() (int, error) { return 1, nil }
-- prices/new.go --
//go:build mas_old_path_off

package prices

type Price struct{ Amount int }

func Get() Price      { return Price{} }
func Of(a, b int) int { return a }
func Two() int        { return 1 }
-- go-money/old.go --
//go:build !mas_old_path_off

package money

const Old = 1
-- go-money/m.go --
package money

const New = 1
-- was/was.go --
//go:build !mas_old_path_off

package was

const X = 1
"#;

/// A test of the consumer's with some code that uses `imports`.
fn test_with(imports: &str, code: &str) -> String {
    format!(
        "-- a_test.go --\npackage cons\n\nimport (\n\t\"testing\"\n{imports})\n\n{code}\n\n\
         func TestA(t *testing.T) {{}}\n"
    )
}

/// No patch may change tests, so it matters whether it is they that name what goes, or the code
/// that they test.
#[tokio::test]
async fn tests_that_name_what_is_gone_are_told_from_what_a_patch_can_mend() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let prices = "\t\"example.com/prov/prices\"\n";
    let other = "\tpp \"example.com/prov/prices\"\n";
    // The imports and the code of a test, and what is said of what is gone, if that is all right.
    for (imports, code, says) in [
        (
            prices,
            "var x = prices.Price{Cents: 1}",
            "a_test.go:8:22: unknown field Cents in struct literal of type prices.Price",
        ),
        (
            other,
            "var x = []*pp.Price{{Cents: 1}}",
            "unknown field Cents in struct literal of type prices.Price",
        ),
        (
            prices,
            "var x = prices.Get().Cents",
            "prices.Get().Cents undefined (type prices.Price has no field or method Cents)",
        ),
        (
            other,
            "var x = (&pp.Price{}).Old()",
            "(type *prices.Price has no field or method Old)",
        ),
        (other, "var x pp.Gone", "undefined: pp.Gone"),
        (
            other,
            "var x = pp.Of(1)",
            "not enough arguments in call to pp.Of\n\thave (number)\n\twant (int, int)",
        ),
        (
            prices,
            "var x, y = prices.Two()",
            "assignment mismatch: 2 variables but prices.Two returns 1 value",
        ),
        // The package is not called like its directory.
        (
            "\t\"example.com/prov/go-money\"\n",
            "var x = money.Old",
            "undefined: money.Old",
        ),
        // All of the package is gone.
        (
            "\t\"example.com/prov/was\"\n",
            "var x = was.X",
            "package example.com/cons (test)\n\timports example.com/prov/was: build constraints \
             exclude all Go files in ",
        ),
    ] {
        let world = World::new(adapter, CONSUMER, PROVIDER);
        write(&world.consumer(), &test_with(imports, code));
        let on = world.run("on");
        on.all("passed");
        assert_eq!(on.uses_gone, None);
        let off = world.run("off");
        assert!(off.done, "{code}\n{off}");
        off.is(COMPILES, "passed");
        off.is(TESTS_COMPILE, "failed");
        let gone = off.uses_gone.as_deref();
        assert!(
            gone.is_some_and(|t| t.contains(says)),
            "{code}: {gone:?}\n{off}"
        );
        assert!(!gone.unwrap().contains("vet: "), "{gone:?}");
    }

    // Without even its files.
    let world = World::new(adapter, CONSUMER, PROVIDER);
    write(
        &world.consumer(),
        &test_with("\t\"example.com/prov/was\"\n", "var x = was.X"),
    );
    std::fs::remove_dir_all(world.provider().join("was")).unwrap();
    let gone = world.run("off").uses_gone.unwrap();
    assert!(
        gone.starts_with("a_test.go:5:2: module example.com/prov@latest found"),
        "{gone}"
    );
    assert!(
        gone.contains("but does not contain package example.com/prov/was"),
        "{gone}"
    );

    // These a patch can do something about, or nobody knows.
    for (imports, code, says) in [
        // The type is the consumer's own. It could get such a field.
        (
            prices,
            "var _ prices.Price\nvar x = New().Cents",
            "type Entry has no field",
        ),
        // Neither is it said of what the test itself names: the code could have another type there.
        (
            "",
            "var x = New().Price.Cents",
            "type prices.Price has no field",
        ),
        (
            prices,
            "var _ prices.Price\nvar x = missing",
            "undefined: missing",
        ),
        (
            prices,
            "var x int = prices.Price{}",
            "cannot use prices.Price{}",
        ),
        // The consumer has a package of that name, too.
        (
            "\t\"example.com/cons/prices\"\n",
            "var x = prices.Gone",
            "undefined: prices.Gone",
        ),
        (
            "\t\"fmt\"\n",
            "func f() { fmt.Printf(\"%d\", \"undefined: prices.Gone\") }",
            "fmt.Printf format %d has arg",
        ),
    ] {
        let world = World::new(adapter, CONSUMER, PROVIDER);
        write(&world.consumer(), &test_with(imports, code));
        let off = world.run("off");
        off.is(COMPILES, "passed");
        off.is(TESTS_COMPILE, "failed");
        assert!(off.log.contains(says), "{code}\n{off}");
        assert_eq!(off.uses_gone, None, "{code}\n{off}");
    }
}

/// Only complaints of that kind are passed on, and only when it is all that is wrong.
#[tokio::test]
async fn code_that_does_not_compile_comes_first() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER);
    let test = test_with(
        "\t\"example.com/prov/prices\"\n",
        "var x = prices.Price{Cents: 1}\nvar y = New().Cents",
    );
    write(&world.consumer(), &test);
    let off = world.run("off");
    let gone = off.uses_gone.clone().unwrap();
    assert!(!gone.contains("New().Cents"), "{gone}");
    assert_eq!(gone.lines().count(), 1, "{gone}");

    write(
        &world.consumer(),
        "-- b/b.go --\npackage b\n\nimport \"example.com/prov/prices\"\n\nvar X = prices.Get().Cents\n",
    );
    let off = world.run("off");
    off.is(COMPILES, "failed");
    assert_eq!(off.uses_gone, None);

    // A provider that is tested for itself has nobody else to blame.
    let world = World::alone(adapter, PROVIDER);
    write(
        &world.consumer(),
        "-- p_test.go --\npackage prov\n\nimport \"example.com/prov/prices\"\n\nvar x prices.Gone\n",
    );
    let off = world.run("off");
    off.is(TESTS_COMPILE, "failed");
    assert_eq!(off.uses_gone, None);
}

/// The test that a consumer of `example.com/prov` uses it.
const USES: &str = "go.mod takes from the provider: example.com/prov";

const NOTHING_LEFT: &str = "Nothing of the provider's is used any more";

/// Whoever copies the provider's old code has not adapted to anything, and nobody would notice
/// when the original goes.
#[tokio::test]
async fn what_used_the_provider_must_still_use_it() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER);
    write(&world.consumer(), &test_with("", ""));
    assert_eq!(world.is_the_base().uses_provider(), Some(USES));
    world.run("off").all("passed");

    // The requirement is still there, and what tests do is not what the code does.
    let own = "-- a.go --\npackage cons\n\nimport \"example.com/cons/prices\"\n\n\
               type Entry struct{ prices.Price }\n\
               -- prices/p.go --\npackage prices\n\ntype Price struct{ Cents, Amount int }\n";
    for (test, says) in [
        (String::new(), NOTHING_LEFT),
        (
            test_with("\t_ \"example.com/prov/prices\"\n", ""),
            "Only tests use anything of the provider's any more",
        ),
    ] {
        write(&world.consumer(), &format!("{own}{test}"));
        for old_path in ["on", "off"] {
            let report = world.run(old_path);
            report.is(USES, "failed");
            for test in [COMPILES, TESTS_COMPILE, ".TestA"] {
                report.is(test, "passed");
            }
            let why = report.why(USES);
            assert!(why.contains(says), "{why}");
            assert!(why.contains("mas apply --withdraw"), "{why}");
        }
    }

    // Another package will do, also through one of the consumer's own.
    write(
        &world.consumer(),
        &format!(
            "{own}-- b/b.go --\npackage b\n\nimport \"example.com/prov/go-money\"\n\n\
             var X = money.New\n-- a.go --\npackage cons\n\nimport \"example.com/cons/b\"\n\n\
             var X = b.X\n"
        ),
    );
    world.run("off").all("passed");
}

/// A module of the consumer's own can have the path of a package that goes. Then the tests would get
/// a copy without noticing. Go does not allow that as long as there is any file of the original.
#[tokio::test]
async fn a_package_that_goes_cannot_be_replaced_by_a_copy() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER);
    let test = test_with("\t\"example.com/prov/was\"\n", "var x = was.X");
    write(&world.consumer(), &test);
    world.is_the_base();
    world.run("off").is(TESTS_COMPILE, "failed");
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire (\n\
         \texample.com/prov v1.0.0\n\texample.com/prov/was v1.0.0\n)\n\n\
         replace example.com/prov/was => ./copy\n\
         -- copy/go.mod --\nmodule example.com/prov/was\n\
         -- copy/was.go --\npackage was\n\nconst X = 1\n",
    );
    let report = world.run("off");
    report.is(TESTS_COMPILE, "failed");
    assert!(report.log.contains("ambiguous import"), "{report}");
}

/// Nobody has to use more of the provider than before.
#[tokio::test]
async fn a_consumer_may_have_used_little_of_the_provider_before() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER);
    let own = "-- a.go --\npackage cons\n\nvar X = 1\n";
    let uses = test_with("\t_ \"example.com/prov/prices\"\n", "");
    write(&world.consumer(), &format!("{own}{uses}"));
    let for_tests = format!("{USES}{FOR_TESTS}");
    assert_eq!(world.is_the_base().uses_provider(), Some(&*for_tests));
    world.only_with_the_provider();
    world.run("off").all("passed");
    write(&world.consumer(), &test_with("", ""));
    let report = world.run("off");
    report.is(&for_tests, "failed");
    assert!(report.why(&for_tests).contains(NOTHING_LEFT));
    write(
        &world.consumer(),
        "-- a.go --\npackage cons\n\nimport _ \"example.com/prov/prices\"\n",
    );
    world.run("off").all("passed");

    // As if nobody had run "go mod tidy".
    write(&world.consumer(), own);
    let not_used = format!("{USES}{FOR_NOTHING}");
    assert_eq!(world.is_the_base().uses_provider(), Some(&*not_used));
    world.run("off").all("passed");
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n",
    );
    world.run("off").is(&not_used, "failed");
}

/// What nobody uses may go, also if a go.mod still has it.
#[tokio::test]
async fn a_module_that_nobody_uses_is_not_missed() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let module = |name: &str| {
        format!(
            "-- {name}/go.mod --\nmodule example.com/prov/{name}\n\ngo 1.24\n\
             -- {name}/a.go --\npackage {name}\n\nconst X = 1\n"
        )
    };
    let consumer = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire (\n\
         \texample.com/prov/older v1.0.0\n\texample.com/prov/newer v1.0.0\n)\n\
         -- a.go --\npackage cons\n\nimport \"example.com/prov/newer\"\n\nvar X = newer.X\n\
         -- a_test.go --\npackage cons\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n";
    let provider = format!("{}{}", module("older"), module("newer"));
    let mut world = World::new(adapter, consumer, &provider);
    let uses = "go.mod takes from the provider: example.com/prov/newer, example.com/prov/older";
    assert_eq!(world.is_the_base().uses_provider(), Some(uses));
    std::fs::remove_dir_all(world.provider().join("older")).unwrap();
    world.run("off").all("passed");

    // If somebody does, it does not compile, and that is said of what is gone.
    write(
        &world.consumer(),
        "-- b/b.go --\npackage b\n\nimport _ \"example.com/prov/older\"\n",
    );
    let report = world.run("off");
    report.is(COMPILES, "failed");
    report.is(uses, "passed");
    let why = report.why(COMPILES);
    let gone = "go.mod requires example.com/prov/older, which the provider no longer has.";
    assert!(why.contains("b/b.go:3:8: ") && why.contains(gone), "{why}");
}
