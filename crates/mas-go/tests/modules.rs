//! Consumers with the module of a provider, in its checkout and by its versions.

mod common;

use common::{adapter, write, World};
use std::os::unix::fs::PermissionsExt;

use mas_go::{Alone, Answer, Mode, COMPILES, NOT_ALONE, NOT_DOWNLOADED, OWN_GO_MOD, TESTS_COMPILE};

/// The test that the provider's module is used, for a consumer of `example.com/prov`.
const USES: &str = "go.mod takes from the provider: example.com/prov";

/// Requires the provider, uses the old field in one package with tests and in one without,
/// and has a package that does not care.
const CONSUMER: &str = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- report/report.go --
package report

import "example.com/prov"

func Total(i prov.Item) int { return i.Qty }
-- report/report_test.go --
package report

import (
	"os"
	"testing"

	"example.com/prov"
)

func TestTotal(t *testing.T) {
	if n := Total(prov.Get()); n != 5 {
		t.Error(n)
	}
}
func TestSetting(t *testing.T) {
	if s := os.Getenv("MAS_OLD_PATH"); (s == "off") == prov.Old {
		t.Error(s)
	}
}
-- cmd/main.go --
package main

import "example.com/prov"

func main() { println(prov.Get().Qty) }
-- other/other_test.go --
package other

import "testing"

func TestOther(t *testing.T) {}
"#;

/// In the middle of a change: with the old behaviour an item has both fields.
const PROVIDER: &str = r#"
-- go.mod --
module example.com/prov

go 1.24
-- item_old.go --
//go:build !mas_old_path_off

package prov

type Item struct{ Qty, Quantity int }

const Old = true

func Get() Item { return Item{Qty: 5, Quantity: 5} }
-- item_new.go --
//go:build mas_old_path_off

package prov

type Item struct{ Quantity int }

const Old = false

func Get() Item { return Item{Quantity: 5} }
"#;

const ADAPTED: &str = r#"
-- report/report.go --
package report

import "example.com/prov"

func Total(i prov.Item) int { return i.Quantity }
-- cmd/main.go --
package main

import "example.com/prov"

func main() { println(prov.Get().Quantity) }
"#;

#[tokio::test]
async fn a_removed_field_is_noticed_wherever_it_is_used() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER);
    let mut listed = world.listed();
    listed.sort();
    let expected = [
        "/other.TestOther",
        "/report.TestSetting",
        "/report.TestTotal",
        COMPILES,
        TESTS_COMPILE,
        USES,
    ];
    assert_eq!(listed, expected);
    world.is_the_base();
    world.run("on").all("passed");
    let control = world.run("off");
    assert!(control.done, "{control}");
    control.is(COMPILES, "failed");
    control.is(TESTS_COMPILE, "failed");
    control.is(USES, "passed");
    control.is("/report.TestTotal", "failed");
    control.is("/report.TestSetting", "failed");
    control.is("/other.TestOther", "passed");
    for place in ["report/report.go:5:", "cmd/main.go:5:"] {
        assert!(control.log.contains(place), "{control}");
    }

    // Half of it is not enough.
    let (report, main) = ADAPTED.split_once("-- cmd").unwrap();
    write(&world.consumer(), report);
    let half = world.run("off");
    half.is(COMPILES, "failed");
    half.is("/report.TestTotal", "passed");
    write(&world.consumer(), &format!("-- cmd{main}"));
    world.run("off").all("passed");
    world.run("on").all("passed");

    // A test that names the field, too, is broken alone: that is not for an agent to mend.
    write(
        &world.consumer(),
        "-- report/item_test.go --\npackage report\n\nimport \"example.com/prov\"\n\n\
         var item = prov.Item{Qty: 3}\n",
    );
    let green = world.run("off");
    green.is(COMPILES, "passed");
    green.is(TESTS_COMPILE, "failed");
    green.is("/report.TestTotal", "failed");
    assert!(
        green
            .log
            .contains("report/item_test.go:5:22: unknown field Qty"),
        "{green}"
    );
    world.run("on").all("passed");
}

/// It is the provider's old behaviour that is left out, and nothing of the consumer's. Otherwise
/// a consumer could be made to look adapted, or fail for a change of its own.
#[tokio::test]
async fn the_build_tag_is_for_the_provider_alone() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER);
    // Everybody else would still build this with the old field.
    let old = "-- report/report.go --\n//go:build !mas_old_path_off\n\npackage report\n\n\
               import \"example.com/prov\"\n\nfunc Total(i prov.Item) int { return i.Qty }\n";
    let new = "-- report/report_new.go --\n//go:build mas_old_path_off\n\npackage report\n\n\
               import \"example.com/prov\"\n\nfunc Total(i prov.Item) int { return i.Quantity }\n";
    write(&world.consumer(), ADAPTED);
    write(&world.consumer(), &format!("{old}{new}"));
    let report = world.run("off");
    report.is(COMPILES, "failed");
    report.is("/report.TestTotal", "failed");
    assert!(
        report
            .log
            .contains("report/report.go:7:40: i.Qty undefined"),
        "{report}"
    );

    // It is a provider itself, in the middle of a change of its own.
    write(&world.consumer(), ADAPTED);
    std::fs::remove_file(world.consumer().join("report/report_new.go")).unwrap();
    write(
        &world.consumer(),
        "-- other/sum.go --\n//go:build !mas_old_path_off\n\npackage other\n\n\
         type Totals struct{ Sum, Total int }\n\
         -- other/sum_new.go --\n//go:build mas_old_path_off\n\npackage other\n\n\
         type Totals struct{ Total int }\n\
         -- other/sum_test.go --\npackage other\n\nimport \"testing\"\n\n\
         func TestSum(t *testing.T) {\n\tif (Totals{Sum: 1}).Sum != 1 {\n\t\tt.Fail()\n\t}\n}\n",
    );
    world.run("off").all("passed");
    // Its own switch is only used when it is tested for itself.
    std::fs::remove_dir_all(world.provider()).unwrap();
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n",
    );
    for dir in ["report", "cmd"] {
        std::fs::remove_dir_all(world.consumer().join(dir)).unwrap();
    }
    world.run("off").is("/other.TestSum", "failed");
}

/// The files of the provider are read as with the tag, however it is written.
#[tokio::test]
async fn constraints_are_simplified_and_lines_stay_where_they_are() {
    let Some(adapter) = adapter().await else {
        return;
    };
    // Says which of the files are there.
    let consumer = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
        require example.com/prov v1.0.0\n\
        -- a_test.go --\npackage cons\n\nimport (\n\t\"maps\"\n\t\"slices\"\n\t\"strings\"\n\t\"testing\"\n\n\
        \t\"example.com/prov\"\n)\n\n\
        func TestFiles(t *testing.T) {\n\
        \tt.Error(\"has \" + strings.Join(slices.Sorted(maps.Keys(prov.Files)), \" \") + \".\")\n}\n\
        func TestAssembler(t *testing.T) {\n\tif n := prov.Seven(); n != 7 {\n\t\tt.Error(n)\n\t}\n}\n";
    let mut provider = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n\
        -- files.go --\npackage prov\n\nvar Files = map[string]bool{}\n"
        .to_owned();
    for (name, header) in [
        ("always", "// Not //go:build mas_old_path_off"),
        ("on", "//go:build !mas_old_path_off"),
        ("off", "//go:build mas_old_path_off"),
        ("other", "//go:build mas_old_path_off && !nothing"),
        ("not", "//go:build !(mas_old_path_off || nothing)"),
        (
            "either",
            "//go:build nothing || (mas_old_path_off && !nothing)",
        ),
        ("neither", "//go:build nothing && mas_old_path_off"),
        ("plus", "// +build mas_old_path_off\n// +build !nothing"),
        ("minus", "// +build !nothing,!mas_old_path_off"),
        (
            "both",
            "//go:build mas_old_path_off\n// +build mas_old_path_off",
        ),
        (
            "later",
            "/* A licence\n//go:build !mas_old_path_off\n*/\n\n//go:build mas_old_path_off",
        ),
    ] {
        provider += &format!(
            "-- {name}.go --\n{header}\n\npackage prov\n\nfunc init() {{ Files[\"{name}\"] = true }}\n"
        );
    }
    provider += "-- seven.go --\n//go:build !mas_old_path_off\n\npackage prov\n\nfunc Seven() int { return 7 }\n\
        -- seven_new.go --\n//go:build mas_old_path_off\n\npackage prov\n\nfunc Seven() int\n\
        -- seven_amd64.s --\n//go:build mas_old_path_off\n\nTEXT \u{b7}Seven(SB), 4, $0-8\n\tMOVQ $7, ret+0(FP)\n\tRET\n\
        -- seven_arm64.s --\n//go:build mas_old_path_off\n\nTEXT \u{b7}Seven(SB), 4, $0-8\n\tMOVD $7, R0\n\tMOVD R0, ret+0(FP)\n\tRET\n";
    let world = World::new(adapter, consumer, &provider);
    let on = world.run("on");
    assert!(on.log.contains("has always minus not on."), "{on}");
    on.is(".TestAssembler", "passed");
    let off = world.run("off");
    let expected = "has always both either later off other plus.";
    assert!(off.log.contains(expected), "{off}");
    off.is(".TestAssembler", "passed");

    // What is wrong with them is said of the files that people know, and of the same lines.
    write(
        &world.provider(),
        "-- off.go --\n//go:build mas_old_path_off\n\npackage prov\n\nvar x int = \"\"\n",
    );
    let report = world.run("off");
    report.is(TESTS_COMPILE, "failed");
    let says = "../prov/off.go:5:13: cannot use \"\"";
    assert!(
        report.log.lines().any(|line| line.starts_with(says)),
        "{report}"
    );
}

/// Whatever a patch does to a module, it fails for it.
#[tokio::test]
async fn what_breaks_the_build_is_a_failure() {
    let Some(adapter) = adapter().await else {
        return;
    };
    for (patch, says) in [
        ("-- other/o.go --\npackage other\n\nvar x int = \"\"\n", "o.go:3:"),
        ("-- other/o.go --\npackage other\n\nfunc {\n", "o.go:3:"),
        ("-- other/o.go --\npackage another\n", "found packages"),
        (
            "-- other/o.go --\npackage other\n\nimport \"fmt\"\n\nfunc F() { fmt.Printf(\"%d\", \"\") }\n",
            "wrong type string",
        ),
        (
            "-- other/o.go --\npackage other\n\nimport _ \"example.com/cons/third\"\n\
             -- third/t.go --\npackage third\n\nimport _ \"example.com/cons/other\"\n",
            "import cycle not allowed",
        ),
        (
            "-- other/o.go --\npackage other\n\nimport _ \"example.com/none/of/these\"\n",
            "cannot find module providing package example.com/none/of/these: go.mod does not \
             require its module",
        ),
        (
            "-- other/o.go --\npackage other\n\nimport _ \"example.com/prov/none\"\n",
            "example.com/prov/none",
        ),
        (
            "-- other/o.go --\npackage other\n\nfunc F()\n-- other/o.s --\nTEXT ·F(SB), $0\n\tNONE\n",
            "unrecognized instruction",
        ),
    ] {
        let world = World::new(adapter, CONSUMER, PROVIDER);
        write(&world.consumer(), patch);
        let report = world.run("on");
        assert!(report.done, "{patch}{report}");
        // Vet alone does not keep it from compiling.
        let compiles = says == "wrong type string";
        report.is(COMPILES, if compiles { "passed" } else { "failed" });
        report.is(TESTS_COMPILE, "failed");
        report.is("/other.TestOther", "failed");
        report.is("/report.TestTotal", "passed");
        assert!(report.log.contains(says), "{patch}{report}");
    }
}

/// Not only fields go: all of a package, a module of several, or one with its own go.mod.
#[tokio::test]
async fn all_modules_and_packages_of_the_provider_count() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(
        adapter,
        r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov/api v0.3.0
-- a/a.go --
package a

import "example.com/prov/api/v1old"

var X = v1old.X
-- a/a_test.go --
package a

import "testing"

func TestA(t *testing.T) {}
-- b/b.go --
package b

import "example.com/prov/api/v2"

var X = v2.X
-- b/b_test.go --
package b

import "testing"

func TestB(t *testing.T) {
	if X != 7 {
		t.Error(X)
	}
}
"#,
        // The nested module needs the outer one, by a version nobody has.
        r#"
-- go.mod --
module example.com/prov

go 1.24

require example.com/prov/api v0.3.0

replace example.com/prov/api => ./api
-- lib/lib.go --
package lib

const X = 7
-- api/go.mod --
module example.com/prov/api

go 1.24

require example.com/prov v0.9.0
-- api/v1old/old.go --
//go:build !mas_old_path_off

package v1old

const X = 1
-- api/v2/v2.go --
package v2

import "example.com/prov/lib"

const X = lib.X
-- vendor/example.com/x/go.mod --
module example.com/x
-- testdata/go.mod --
not a go.mod
-- _tools/go.mod --
not a go.mod
"#,
    );
    world.run("on").all("passed");
    let off = world.run("off");
    off.is(COMPILES, "failed");
    off.is("/a.TestA", "failed");
    off.is("/b.TestB", "passed");
    assert!(
        off.log.contains(
            "imports example.com/prov/api/v1old: build constraints exclude all Go files in"
        ),
        "{off}"
    );
}

/// The overlay has to be as good as the tag for what the go command and other files make of a file.
#[tokio::test]
async fn a_file_that_is_left_out_is_still_a_file() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mark = "\u{feff}//go:build !mas_old_path_off";
    let old = "type Item struct{ Qty, Quantity int }\n\nconst Old = true\n\n\
               func Get() Item { return Item{5, 5} }\n";
    let new = "type Item struct{ Quantity int }\n\nconst Old = false\n\n\
               func Get() Item { return Item{5} }\n";
    let provider = format!(
        "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n\
         -- item_old.go --\n{mark}\n\npackage prov\n\n{old}\
         -- item_new.go --\n\u{feff}//go:build mas_old_path_off\n\npackage prov\n\n{new}\
         -- doc.go --\npackage prov\n\nimport _ \"embed\"\n\n//go:embed item_old.go\nvar Source string\n"
    );
    let world = World::new(adapter, CONSUMER, &provider);
    world.run("on").all("passed");
    let off = world.run("off");
    off.is(COMPILES, "failed");
    assert!(off.log.contains("i.Qty undefined"), "{off}");
    write(&world.consumer(), ADAPTED);
    world.run("off").all("passed");
    world.run("on").all("passed");

    // The files need not be where they seem to be.
    let world = World::new(adapter, CONSUMER, PROVIDER);
    let dir = world.provider();
    std::fs::create_dir(dir.join("elsewhere")).unwrap();
    std::fs::rename(dir.join("item_old.go"), dir.join("elsewhere/old.txt")).unwrap();
    std::os::unix::fs::symlink("elsewhere/old.txt", dir.join("item_old.go")).unwrap();
    world.run("on").all("passed");
    world.run("off").is(COMPILES, "failed");

    // Neither need the directories. One leads to another, and one around in a circle.
    let elsewhere = |text: &str| text.replace("-- item", "-- elsewhere/item");
    let world = World::new(
        adapter,
        &CONSUMER.replace("example.com/prov\"", "example.com/prov/api\""),
        &elsewhere(PROVIDER),
    );
    let dir = world.provider();
    for (link, to) in [
        ("api", "again"),
        ("again", "elsewhere"),
        ("elsewhere/up", ".."),
    ] {
        std::os::unix::fs::symlink(to, dir.join(link)).unwrap();
    }
    world.run("on").all("passed");
    let off = world.run("off");
    off.is(COMPILES, "failed");
    assert!(off.log.contains("i.Qty undefined"), "{off}");
}

/// Whose fault it is that a branch does not compile with the provider's checkout.
#[tokio::test]
async fn a_broken_base_says_whether_it_is_in_order_by_itself() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    world.go(&["mod", "tidy"]);
    let whole = world.is_the_base();
    assert_eq!((whole.broken, whole.healthy_alone), (None, None));

    // The provider has another item now, which breaks what does not name the fields.
    let more = PROVIDER
        .replace("Qty, Quantity int", "Qty, Quantity, Weight int")
        .replace(
            "//go:build mas_old_path_off",
            "//go:build mas_old_path_off && !never",
        );
    write(&world.provider(), &more);
    for (code, compiles) in [
        ("-- cmd/item.go --\npackage main\n\nimport \"example.com/prov\"\n\nvar _ = prov.Item{5}\n", false),
        ("-- cmd/item.go --\npackage main\n-- cmd/item_test.go --\npackage main\n\nimport \"example.com/prov\"\n\nvar _ = prov.Item{5}\n", true),
    ] {
        write(&world.consumer(), code);
        let base = world.is_the_base();
        assert!(base.broken.is_some(), "{base}");
        assert_eq!((base.compiles, base.tests_unknown), (compiles, false));
        assert_eq!(base.healthy_alone, Some(Answer::Yes), "{base}");
    }
    // Only if somebody asks.
    world.only_with_the_provider();
    assert_eq!(world.list().healthy_alone, None);

    // These are the branch's own.
    for (code, compiles) in [
        (
            "-- cmd/item_test.go --\npackage main\n\nvar _ int = \"\"\n",
            true,
        ),
        (
            "-- cmd/item.go --\npackage main\n\nvar _ int = \"\"\n",
            false,
        ),
    ] {
        write(&world.consumer(), code);
        let base = world.is_the_base();
        assert_eq!(base.compiles, compiles);
        assert_eq!(base.healthy_alone, Some(Answer::No), "{base}");
        let builds = if compiles { Answer::Yes } else { Answer::No };
        assert_eq!(base.alone.unwrap().answer, builds);
    }
    // And this nobody can tell here.
    std::fs::remove_file(world.consumer().join("cmd/item_test.go")).unwrap();
    world.go(&["clean", "-modcache"]);
    let base = world.asks_alone().list();
    assert_eq!(base.healthy_alone, Some(Answer::Unknown), "{base}");
}

#[tokio::test]
async fn directives_of_go_mod_are_no_obstacle() {
    let Some(adapter) = adapter().await else {
        return;
    };
    // The provider has moved on to a newer Go. The consumer replaces it already, by a checkout
    // that is not there, and another module by one that is.
    let provider = PROVIDER.replace("go 1.24", "go 1.25.0");
    for replace in [
        "example.com/prov => ../../somewhere/else",
        "example.com/prov v1.0.0 => ../../somewhere/else",
        "example.com/prov => example.com/fork v1.2.3",
        "(\n\texample.com/prov v1.0.0 => ../a\n\texample.com/prov => ../b\n)",
    ] {
        let world = World::new(adapter, CONSUMER, &provider);
        let go_mod = format!(
            "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
             require (\n\texample.com/prov v1.0.0 // indirect\n\texample.com/own v0.0.0\n)\n\n\
             replace {replace}\n\nreplace example.com/own => ./own\n\
             -- own/go.mod --\nmodule example.com/own\n-- own/own.go --\npackage own\n\
             -- other/o.go --\npackage other\n\nimport _ \"example.com/own\"\n"
        );
        write(&world.consumer(), &go_mod);
        let listed = world.listed();
        assert_eq!(listed.len(), 6, "{replace}: {listed:?}");
        world.run("on").all("passed");
    }

    // One that this Go does not understand is the machine's fault, not the consumer's.
    let provider = PROVIDER.replace("go 1.24", "go 1.999");
    let world = World::new(adapter, CONSUMER, &provider);
    for report in [world.list(), world.run("on")] {
        report.broke_off("the provider's go.mod asks for Go 1.999, but this machine has Go");
    }
}

/// Only what is downloaded can be used, and only `fetch` downloads.
#[tokio::test]
async fn modules_come_from_elsewhere_beforehand_or_not_at_all() {
    let Some(adapter) = adapter().await else {
        return;
    };
    // The consumer has a dependency, and the provider one that the consumer has not heard of,
    // and that it needs only without its old behaviour.
    let provider = PROVIDER
        .replace("go 1.24", "go 1.24\n\nrequire example.com/new v0.1.0")
        .replace(
            "type Item struct{ Quantity int }",
            "import _ \"example.com/new\"\n\ntype Item struct{ Quantity int }",
        );
    let world = World::new(adapter, CONSUMER, &provider).with_proxy();
    world.publish(
        "example.com/new",
        "v0.1.0",
        "-- go.mod --\nmodule example.com/new\n-- new.go --\npackage new\n",
    );
    world.publish(
        "example.com/dep",
        "v1.1.0",
        "-- go.mod --\nmodule example.com/dep\n-- dep.go --\npackage dep\n\nconst X = 1\n",
    );
    write(
        &world.consumer(),
        r#"
-- go.mod --
module example.com/cons

go 1.24

require (
	example.com/dep v1.1.0
	example.com/prov v1.0.0
)
-- other/o.go --
package other

import _ "example.com/dep"
"#,
    );
    for report in [world.list(), world.run("on"), world.run("off")] {
        report.broke_off(NOT_DOWNLOADED);
        assert!(report.log.contains("GOPROXY=off"), "{report}");
        assert!(report.outcomes.is_empty(), "{report}");
    }
    // Nothing says that the provider's version 1.0.0 must be there.
    let fetched = world.fetch();
    assert!(fetched.done && fetched.success, "{fetched}");
    assert_eq!(fetched.discovered, [""; 0]);
    assert_eq!(world.listed().len(), 6);
    world.run("on").all("passed");
    let off = world.run("off");
    assert!(off.done, "{off}");
    off.is("/report.TestTotal", "failed");

    // What go.sum says of a module counts with a replaced provider as well.
    let hash = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let sums = format!("-- go.sum --\nexample.com/dep v1.1.0 {hash}\n");
    write(&world.consumer(), &sums);
    let report = world.run("on");
    report.broke_off("checksum mismatch");
    std::fs::remove_file(world.consumer().join("go.sum")).unwrap();

    // A package that go.mod lacks does not come from there, although it could.
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire example.com/prov v1.0.0\n",
    );
    assert!(world.fetch().done);
    let report = world.run("on");
    report.is(COMPILES, "failed");
    report.is("/other.TestOther", "failed");
    report.is("/report.TestTotal", "passed");

    // What cannot be had is said when it is fetched, and ends the tests before there is a
    // result. A missing module must not look like something that a patch has broken.
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire (\n\
         \texample.com/dep v1.9.0\n\texample.com/prov v1.0.0\n)\n",
    );
    let fetched = world.fetch();
    assert!(
        fetched.done && fetched.log.contains("example.com/dep@v1.9.0"),
        "{fetched}"
    );
    let report = world.run("on");
    report.broke_off("GOPROXY=off");
}

/// A consumer that only talks to the provider knows nothing of its module.
#[tokio::test]
async fn without_the_providers_module_go_mod_counts_as_it_is() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(
        adapter,
        r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/dep v1.0.0
-- vendor/modules.txt --
# example.com/dep v1.0.0
## explicit
example.com/dep
-- vendor/example.com/dep/dep.go --
package dep

const X = 3
-- a_test.go --
package cons

import (
	"os"
	"path/filepath"
	"testing"

	"example.com/dep"
)

func TestContract(t *testing.T) {
	text, err := os.ReadFile(filepath.Join(os.Getenv("MAS_FIXTURE_DIR"), "contract"))
	if err != nil || string(text) != "qty\n" || dep.X != 3 {
		t.Error(string(text), err, dep.X)
	}
}
"#,
        "-- go.mod --\nmodule example.com/prov\n-- contract --\nqty\n",
    );
    let mut world = world;
    let base = world.is_the_base();
    let expected = [COMPILES, TESTS_COMPILE, "example.com/cons.TestContract"];
    assert_eq!(base.discovered, expected);
    // The dependency cannot be had, so nobody can tell what vendor/ should be. But it builds.
    let alone = base.alone.unwrap();
    assert_eq!(alone.answer, Answer::Yes);
    assert!(alone.vendor_differs, "{}", base.log);
    let report = world.run("off");
    report.all("passed");
    report.is(OWN_GO_MOD, "passed");

    // The same for a provider in another language.
    std::fs::remove_file(world.provider().join("go.mod")).unwrap();
    world.run("on").all("passed");
}

const ITEM_1: &str = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n\
    -- item.go --\npackage prov\n\ntype Item struct{ Qty int }\n\nconst Old = true\n\n\
    func Get() Item { return Item{5} }\n";
const ITEM_2: &str = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n\
    -- item.go --\npackage prov\n\ntype Item struct{ Qty, Quantity int }\n\nconst Old = true\n\n\
    func Get() Item { return Item{5, 5} }\n";

/// Publishes a provider without the new field and one with it.
fn publish_versions(world: &World) {
    world.publish("example.com/prov", "v1.0.0", ITEM_1);
    world.publish("example.com/prov", "v1.1.0", ITEM_2);
}

/// After the merge nobody replaces anything.
#[tokio::test]
async fn a_consumer_must_also_build_with_the_version_it_names() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    world.go(&["mod", "tidy"]);
    let base = world.is_the_base();
    let yes = Alone {
        answer: Answer::Yes,
        text: String::new(),
        outside: vec![],
        vendor_differs: false,
    };
    assert_eq!(base.alone, Some(yes));
    // It is no declared test: what a machine can download must not decide about that.
    assert!(!base.discovered.contains(&OWN_GO_MOD.to_owned()));
    world.run("on").is(OWN_GO_MOD, "passed");
    world.run("off").is(OWN_GO_MOD, "passed");

    // Without the module nobody can tell, and it is no failure.
    std::fs::remove_dir_all(world.path("module-cache/cache/download")).unwrap();
    let report = world.run("on");
    assert_eq!(report.missing_for(OWN_GO_MOD), ["example.com/prov v1.0.0"]);
    report.is("/report.TestTotal", "passed");
    assert_eq!(report.outcome(OWN_GO_MOD), None);
    assert!(world.fetch().done);

    // Adapted, but still at the version that lacks the new field.
    write(&world.consumer(), ADAPTED);
    let behind = world.run("off");
    behind.is(COMPILES, "passed");
    behind.is(TESTS_COMPILE, "passed");
    behind.is("/report.TestTotal", "passed");
    behind.is(OWN_GO_MOD, "failed");
    assert!(behind.log.contains(NOT_ALONE), "{behind}");
    // Another package may be compiled first.
    let why = behind.why(OWN_GO_MOD);
    assert!(
        why.contains("report/report.go:5:40: i.Quantity undefined"),
        "{why}"
    );

    // The version is named, but go.sum was forgotten.
    world.go(&["mod", "edit", "-require=example.com/prov@v1.1.0"]);
    assert!(world.fetch().done);
    let report = world.run("off");
    report.is(OWN_GO_MOD, "failed");
    assert!(report.log.contains("missing go.sum entry"), "{report}");

    world.go(&["get", "example.com/prov@v1.1.0"]);
    assert!(world.fetch().done);
    world.run("off").all("passed");
    world.run("on").all("passed");

    // Somebody has invented a hash. The log tells what is wrong with it.
    let sums = std::fs::read_to_string(world.consumer().join("go.sum")).unwrap();
    let hash = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let invented: String = sums
        .lines()
        .map(
            |line| match line.starts_with("example.com/prov v1.1.0 h1:") {
                true => format!("example.com/prov v1.1.0 {hash}\n"),
                false => format!("{line}\n"),
            },
        )
        .collect();
    std::fs::write(world.consumer().join("go.sum"), &invented).unwrap();
    let report = world.run("off");
    report.is("/report.TestTotal", "passed");
    report.is(OWN_GO_MOD, "failed");
    assert!(report.log.contains("checksum mismatch"), "{report}");
    std::fs::write(world.consumer().join("go.sum"), &sums).unwrap();

    // With a checkout beside it, it would build for its author only.
    world.go(&["mod", "edit", "-replace=example.com/prov=../prov"]);
    let report = world.run("on");
    report.is(OWN_GO_MOD, "failed");
    report.is(COMPILES, "passed");
    let why = "go.mod has a replace that leads out of this repository: example.com/prov => ../prov";
    assert!(report.log.contains(why), "{report}");

    // Runs that are not to judge the consumer do not look.
    world.only_with_the_provider();
    let report = world.run("off");
    report.all("passed");
    assert_eq!(report.outcome(OWN_GO_MOD), None);
}

/// The runner may have no access to the versions, or the branch may have been broken before.
#[tokio::test]
async fn whatever_is_known_of_the_base_no_replace_may_lead_out() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let sums = "-- go.sum --\n\
        example.com/prov v1.0.0 h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\n\
        example.com/prov v1.0.0/go.mod h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\n";
    let mut world = World::new(adapter, &format!("{CONSUMER}{sums}"), PROVIDER).with_proxy();
    let base = world.is_the_base().alone.unwrap();
    assert_eq!(base.answer, Answer::Unknown);
    assert!(base.text.contains(NOT_DOWNLOADED), "{}", base.text);
    let report = world.run("on");
    report.all("passed");
    assert_eq!(report.outcome(OWN_GO_MOD), None);
    let why = "Not checked: whether it builds with its own go.mod. Whether it did before the \
               change is not known: the module with its own go.mod needs a module that could not";
    assert!(report.log.contains(why), "{report}");

    let go_mod = std::fs::read_to_string(world.consumer().join("go.mod")).unwrap();
    let with = |replace: &str| {
        let text = format!("{go_mod}\nreplace example.com/prov => {replace}\n");
        std::fs::write(world.consumer().join("go.mod"), text).unwrap();
    };
    with("../fixture");
    let report = world.run("off");
    report.is(OWN_GO_MOD, "failed");
    report.is(COMPILES, "failed");
    write(&world.consumer(), ADAPTED);
    let report = world.run("off");
    report.is(OWN_GO_MOD, "failed");
    report.is(COMPILES, "passed");
    report.is("/report.TestTotal", "passed");
    // Wherever it leads, others do not get what was tested.
    for replace in ["./third/prov", "example.com/fork v1.2.3"] {
        with(replace);
        let report = world.run("on");
        report.is(OWN_GO_MOD, "failed");
        let why = format!(
            "go.mod has a replace for a module of the provider's: example.com/prov => {replace}"
        );
        assert!(report.why(OWN_GO_MOD).contains(&why), "{report}");
    }
    // That is no matter for other modules.
    let text = format!("{go_mod}\nreplace example.com/more => ./more\n");
    std::fs::write(world.consumer().join("go.mod"), text).unwrap();
    assert_eq!(world.run("on").outcome(OWN_GO_MOD), None);

    // One that was there before is the owner's own.
    with("../fixture");
    let base = world.is_the_base().alone.unwrap();
    assert_eq!(base.answer, Answer::No);
    assert_eq!(base.outside, ["example.com/prov => ../fixture"]);
    let report = world.run("on");
    report.all("passed");
    assert_eq!(report.outcome(OWN_GO_MOD), None);
    assert!(
        report.log.contains("It did not before the change: "),
        "{report}"
    );
}

/// A patch must not write what it needs of the provider itself.
#[tokio::test]
async fn an_invented_provider_does_not_make_it_build_alone() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    world.go(&["mod", "tidy"]);
    assert_eq!(world.is_the_base().alone.unwrap().answer, Answer::Yes);
    let file = world.consumer().join("go.mod");
    let go_mod = std::fs::read_to_string(&file).unwrap();
    // It has the new field, and nobody fills it.
    let copy = "-- third/prov/go.mod --\nmodule example.com/prov\n\ngo 1.24\n\
                -- third/prov/a.go --\npackage prov\n\ntype Item struct{ Qty, Quantity int }\n\n\
                const Old = true\n\nfunc Get() Item { return Item{Qty: 5} }\n";
    write(&world.consumer(), &format!("{ADAPTED}{copy}"));
    let with = |replace: &str| {
        std::fs::write(&file, format!("{go_mod}\nreplace {replace}\n")).unwrap();
    };
    with("example.com/prov => ./third/prov");
    let report = world.run("off");
    report.is("/report.TestTotal", "passed");
    report.is(COMPILES, "passed");
    report.is(OWN_GO_MOD, "failed");

    // If the owner has it like that, it stays, but not in another form.
    let base = world.is_the_base().alone.unwrap();
    assert_eq!(base.answer, Answer::Yes);
    assert_eq!(base.outside, ["example.com/prov => ./third/prov"]);
    world.run("off").all("passed");
    with("example.com/prov v1.0.0 => ./third/prov");
    world.run("off").is(OWN_GO_MOD, "failed");
}

fn edit(world: &World, go_mod: &str) {
    world.go(&["mod", "edit", go_mod]);
}

/// Many repositories pin versions like that. Others have what it leads to.
#[tokio::test]
async fn a_replace_by_a_version_of_the_same_module_is_like_a_requirement() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    edit(&world, "-replace=example.com/prov=example.com/prov@v1.0.0");
    world.go(&["mod", "tidy"]);
    let base = world.is_the_base().alone.unwrap();
    assert_eq!((base.answer, base.outside.len()), (Answer::Yes, 0));
    write(&world.consumer(), ADAPTED);

    // Whoever only reads that the version is too old would raise what does not count.
    let report = world.run("off");
    report.is(OWN_GO_MOD, "failed");
    let why = "go.mod has the line \"replace example.com/prov => example.com/prov v1.0.0\", and that \
               decides which version is used, whatever it requires.\nIf this takes another one, name \
               that there, too, or take the line out.\n";
    assert!(report.why(OWN_GO_MOD).starts_with(why), "{report}");

    // That is what people do first, and it changes only the requirement.
    world.go(&["get", "example.com/prov@v1.1.0"]);
    assert!(world.fetch().done);
    let report = world.run("off");
    report.is("/report.TestTotal", "passed");
    report.is(OWN_GO_MOD, "failed");
    let why = "go.mod requires example.com/prov v1.1.0, but its line \"replace example.com/prov => \
               example.com/prov v1.0.0\" is in the way.\nThat is used instead. Name the version there, \
               too, or take the line out.\n";
    let said = report.why(OWN_GO_MOD);
    assert!(said.starts_with(why), "{said}");
    assert!(said.contains("i.Quantity undefined"), "{said}");
    assert!(report.log.contains(&format!("{NOT_ALONE}{why}")));

    edit(&world, "-replace=example.com/prov=example.com/prov@v1.1.0");
    world.go(&["mod", "tidy"]);
    assert!(world.fetch().done);
    world.run("off").all("passed");
    world.run("on").all("passed");
    // The same for one version only.
    edit(&world, "-dropreplace=example.com/prov");
    edit(&world, "-require=example.com/prov@v1.0.0");
    edit(
        &world,
        "-replace=example.com/prov@v1.0.0=example.com/prov@v1.1.0",
    );
    world.go(&["mod", "tidy"]);
    world.run("off").all("passed");

    // Anything else is told by its name, with what to do about it.
    edit(
        &world,
        "-replace=example.com/prov@v1.0.0=example.com/fork@v1.1.0",
    );
    let report = world.run("off");
    report.is(OWN_GO_MOD, "failed");
    let why = "go.mod has a replace for a module of the provider's: example.com/prov v1.0.0 => \
               example.com/fork v1.1.0.\nThe tests do not use it, as they take that module from the \
               provider's checkout.\nTake this replace out of go.mod, or have it name a published \
               version of example.com/prov";
    assert_eq!(report.why(OWN_GO_MOD), why);
    edit(&world, "-replace=example.com/prov@v1.0.0=../prov");
    let why = "go.mod has a replace that leads out of this repository: example.com/prov v1.0.0 => \
               ../prov.\nTake this replace out of go.mod, or have it name a published version of \
               example.com/prov";
    assert_eq!(world.run("off").why(OWN_GO_MOD), why);
}

/// The go command of everybody else would download that version, or fail.
#[tokio::test]
async fn a_change_must_not_ask_for_a_toolchain_that_it_was_not_tested_with() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    world.go(&["mod", "tidy"]);
    assert_eq!(world.is_the_base().alone.unwrap().answer, Answer::Yes);
    write(&world.consumer(), ADAPTED);
    world.go(&["get", "example.com/prov@v1.1.0"]);
    let file = world.consumer().join("go.mod");
    let go_mod = std::fs::read_to_string(&file).unwrap();
    let with = |toolchain: &str| {
        std::fs::write(&file, format!("{go_mod}\ntoolchain {toolchain}\n")).unwrap();
    };
    for fine in ["go1.24.1", adapter.go.version()] {
        with(fine);
        world.run("off").all("passed");
    }
    with("go1.999.0");
    assert!(world.fetch().done);
    for old in ["on", "off"] {
        let report = world.run(old);
        for test in [COMPILES, TESTS_COMPILE, "/report.TestTotal"] {
            report.is(test, "passed");
        }
        report.is(OWN_GO_MOD, "failed");
        let why = format!(
            "go.mod has the line \"toolchain go1.999.0\", but this machine has {}. ",
            adapter.go.version()
        );
        assert!(report.why(OWN_GO_MOD).starts_with(&why), "{report}");
        assert!(
            report.log.contains(&format!("{NOT_ALONE}{why}")),
            "{report}"
        );
    }
    // What the owner has written there is the owner's own.
    let base = world.is_the_base().alone.unwrap();
    assert_eq!(base.answer, Answer::Yes);
    assert_eq!(base.outside, ["toolchain go1.999.0"]);
    world.run("off").all("passed");
    with("go1.999.1");
    world.run("off").is(OWN_GO_MOD, "failed");
}

/// A consumer that goes by JSON until now builds alone. It must not start to use a version that
/// nobody has.
#[tokio::test]
async fn a_requirement_that_a_change_adds_has_to_be_true() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(
        adapter,
        "-- a.go --\npackage cons\n\nvar X = 5\n\
         -- a_test.go --\npackage cons\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n",
        PROVIDER,
    )
    .with_proxy();
    publish_versions(&world);
    let base = world.is_the_base();
    assert_eq!(base.uses_provider(), None);
    assert_eq!(base.alone.unwrap().answer, Answer::Yes);
    let require = |rest: &str| {
        let go_mod = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n";
        let code = "-- a.go --\npackage cons\n\nimport \"example.com/prov\"\n\n\
                    var X = prov.Get().Quantity\n";
        let text = format!("{go_mod}require example.com/prov {rest}\n{code}");
        write(&world.consumer(), &text);
    };
    require("v0.0.0");
    assert!(world.fetch().done);
    let report = world.run("off");
    report.is(COMPILES, "passed");
    report.is(OWN_GO_MOD, "failed");
    require("v0.0.0\n\nreplace example.com/prov => ../prov");
    world.run("off").is(OWN_GO_MOD, "failed");
    require("v1.1.0");
    world.go(&["mod", "tidy"]);
    assert!(world.fetch().done);
    world.run("off").all("passed");
}

/// Others build with the vendor directory, so it has to follow, and be what it says it is.
#[tokio::test]
async fn a_vendor_directory_is_part_of_what_a_consumer_names() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    world.go(&["mod", "tidy"]);
    world.go(&["mod", "vendor"]);
    let base = world.is_the_base().alone.unwrap();
    assert_eq!((base.answer, base.vendor_differs), (Answer::Yes, false));
    world.run("on").all("passed");
    // The provider's checkout is used in spite of it.
    world.run("off").is(COMPILES, "failed");

    // The field is only written into it, for the compiler. Nobody would fill it.
    write(&world.consumer(), ADAPTED);
    let vendored = "vendor/example.com/prov/item.go";
    let original = std::fs::read_to_string(world.consumer().join(vendored)).unwrap();
    let patched = original
        .replace("Qty int", "Qty, Quantity int")
        .replace("Item{5}", "Item{Qty: 5}");
    std::fs::write(world.consumer().join(vendored), patched).unwrap();
    let report = world.run("off");
    report.is("/report.TestTotal", "passed");
    report.is(OWN_GO_MOD, "failed");
    let why = "vendor/example.com/prov/item.go is not what \"go mod vendor\" makes of go.mod: it \
               has another content";
    assert!(report.log.contains(why), "{report}");
    std::fs::write(world.consumer().join(vendored), original).unwrap();

    world.go(&["get", "example.com/prov@v1.1.0"]);
    let report = world.run("off");
    report.is(COMPILES, "passed");
    report.is(OWN_GO_MOD, "failed");
    assert!(report.log.contains("inconsistent vendoring"), "{report}");
    world.go(&["mod", "vendor"]);
    world.run("off").all("passed");
    write(
        &world.consumer(),
        "-- vendor/example.com/prov/more.go --\npackage prov\n",
    );
    let report = world.run("off");
    report.is(OWN_GO_MOD, "failed");
    assert!(
        report
            .log
            .contains("more.go is not what \"go mod vendor\" makes"),
        "{report}"
    );

    // If it was like that before, it is left at that.
    let base = world.is_the_base();
    let alone = base.alone.unwrap();
    assert_eq!((alone.answer, alone.vendor_differs), (Answer::Yes, true));
    let report = world.run("off");
    report.is(OWN_GO_MOD, "passed");
    assert!(
        report.log.contains("Not checked: whether vendor/ is"),
        "{report}"
    );
    // The go command does not mind if it is only a link.
    std::fs::remove_file(world.consumer().join("vendor/example.com/prov/more.go")).unwrap();
    assert!(!world.is_the_base().alone.unwrap().vendor_differs);
    let dir = world.consumer().join("vendor");
    std::fs::rename(&dir, world.consumer().join("_vendor")).unwrap();
    std::os::unix::fs::symlink("_vendor", &dir).unwrap();
    world.run("off").all("passed");
    write(
        &world.consumer(),
        "-- _vendor/example.com/prov/more.go --\npackage prov\n",
    );
    world.run("off").is(OWN_GO_MOD, "failed");
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(world.consumer().join("_vendor"), &dir).unwrap();
    // Doing without it is fine.
    world.is_the_base();
    std::fs::remove_dir_all(world.consumer().join("vendor")).unwrap();
    assert!(world.fetch().done);
    world.run("off").all("passed");
}

/// Whoever cannot download a version may write it by hand. That vendor/ cannot even be compared then
/// says enough: before the change it could be.
#[tokio::test]
async fn a_vendor_directory_that_cannot_be_made_again_is_not_right() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    world.go(&["mod", "tidy"]);
    world.go(&["mod", "vendor"]);
    let base = world.is_the_base().alone.unwrap();
    assert_eq!((base.answer, base.vendor_differs), (Answer::Yes, false));
    write(&world.consumer(), ADAPTED);
    let edit = |file: &str, from: &str, to: &str| {
        let file = world.consumer().join(file);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(from), "{from}: {text}");
        std::fs::write(&file, text.replace(from, to)).unwrap();
    };
    edit(
        "vendor/example.com/prov/item.go",
        "Qty int",
        "Qty, Quantity int",
    );
    edit("vendor/example.com/prov/item.go", "Item{5}", "Item{Qty: 5}");
    let mut before = "example.com/prov v1.0.0".to_owned();
    // One that there is, and one that there is not.
    for version in ["v1.1.0", "v1.2.0"] {
        let now = format!("example.com/prov {version}");
        for file in ["go.mod", "vendor/modules.txt"] {
            edit(file, &before, &now);
        }
        before = now;
        assert!(world.fetch().done);
        let report = world.run("off");
        assert!(report.done, "{report}");
        report.is("/report.TestTotal", "passed");
        report.is(OWN_GO_MOD, "failed");
        let why = report.why(OWN_GO_MOD);
        assert!(why.contains("missing go.sum entry"), "{why}");
    }
    // With an entry nothing is wrong but that nobody has it.
    let hash = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let sums = format!("{before} {hash}\n{before}/go.mod {hash}\n");
    std::fs::write(world.consumer().join("go.sum"), sums).unwrap();
    assert!(world.fetch().done);
    let report = world.run("off");
    assert!(report.done, "{report}");
    assert_eq!(report.missing_for(OWN_GO_MOD), [&*before]);
    assert_eq!(report.outcome(OWN_GO_MOD), None);
}

/// Otherwise a run would be about the published version, and say that it was about the checkout.
#[tokio::test]
async fn what_was_taken_from_the_provider_must_still_come_from_there() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let api = "-- api/go.mod --\nmodule example.com/prov/api\n\ngo 1.24\n";
    let old = "-- api/prices/p.go --\npackage prices\n\nfunc Of() int { return 5 }\n";
    let root = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n";
    let consumer = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
         require example.com/prov/api v1.0.0\n\
         -- a.go --\npackage cons\n\nimport \"example.com/prov/api/prices\"\n\nvar X = prices.Of()\n\
         -- a_test.go --\npackage cons\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n\
         -- b/b_test.go --\npackage b\n\nimport \"testing\"\n\nfunc TestB(t *testing.T) {}\n";
    let mut world = World::new(adapter, consumer, &format!("{root}{api}{old}")).with_proxy();
    let version = "-- go.mod --\nmodule example.com/prov/api\n\ngo 1.24\n\
                   -- prices/p.go --\npackage prices\n\nfunc Of() int { return 5 }\n";
    world.publish("example.com/prov/api", "v1.0.0", version);
    world.go(&["mod", "tidy"]);
    let uses = "go.mod takes from the provider: example.com/prov/api";
    let base = world.is_the_base();
    assert_eq!(base.uses_provider(), Some(uses), "{base}");
    world.run("on").all("passed");

    // The candidate has folded the module into its root and renamed the function. The consumer
    // would get the version from before.
    std::fs::remove_file(world.provider().join("api/go.mod")).unwrap();
    let renamed = old.replace("Of()", "For()");
    write(&world.provider(), &renamed);
    for proxy in [true, false] {
        // What this machine can download makes no difference.
        if !proxy {
            std::fs::remove_dir_all(world.path("module-cache/cache/download")).unwrap();
        }
        world.only_with_the_provider();
        let report = world.run("off");
        assert!(report.done, "{report}");
        report.is(COMPILES, "failed");
        report.is(".TestA", "failed");
        report.is("/b.TestB", "passed");
        let why = "go.mod requires example.com/prov/api, which the provider no longer has.";
        assert!(report.why(COMPILES).contains(why), "{report}");
    }

    // The same with a new major version.
    write(
        &world.provider(),
        &format!("{api}{old}").replace("prov/api\n", "prov/api/v2\n"),
    );
    world.run("off").is(COMPILES, "failed");

    // A consumer that copies the provider's code has nothing of it.
    write(&world.provider(), &format!("{api}{renamed}"));
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\
         -- a.go --\npackage cons\n\nimport \"example.com/cons/prices\"\n\nvar X = prices.Of()\n\
         -- prices/p.go --\npackage prices\n\nfunc Of() int { return 5 }\n",
    );
    let report = world.run("off");
    report.is(uses, "failed");
    report.is(COMPILES, "passed");
    report.is(".TestA", "passed");
    let why = "go.mod no longer requires a module of the provider's, so nothing of it was used.";
    assert!(report.why(uses).contains(why), "{report}");

    // Another one of its modules will do.
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire example.com/prov v1.0.0\n\
         -- a.go --\npackage cons\n\nimport \"example.com/prov/lib\"\n\nvar X = lib.X\n",
    );
    write(
        &world.provider(),
        "-- lib/l.go --\npackage lib\n\nconst X = 5\n",
    );
    world.run("off").all("passed");
}

/// In real repositories there are files called go.mod that are none, and copies.
#[tokio::test]
async fn odd_modules_of_the_provider_are_left_out() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let odd = "-- hack/scaffold/go.mod --\nmodule {{ .Repo }}\n\ngo {{ .GoVersion }}\n\
        -- a/copy/go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- a/copy/c.go --\npackage none\n\
        -- zsub/go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- zsub/c.go --\npackage none\n\
        -- foo/go.mod --\nmodule gopkg.in/foo\n\
        -- v1/go.mod --\nmodule example.com/x/v1\n\
        -- empty/go.mod --\n\
        -- newer/go.mod --\nmodule example.com/prov/newer\n\ngo 1.999\n";
    let mut world = World::new(adapter, CONSUMER, &format!("{PROVIDER}{odd}"));
    let base = world.is_the_base();
    assert_eq!(
        (base.broken.as_deref(), base.uses_provider()),
        (None, Some(USES)),
        "{base}"
    );
    for said in [
        "The provider's hack/scaffold/go.mod is left out: ",
        "The provider has two modules example.com/prov. The one in ",
        "zsub is left out.",
        "a/copy is left out.",
    ] {
        assert!(base.log.contains(said), "{said}\n{base}");
    }
    world.run("on").all("passed");

    // The one at the root is another matter: it is what the provider is.
    write(&world.provider(), "-- go.mod --\nmodule {{ .Repo }}\n");
    let report = world.run("on");
    report.all("failed");
    assert!(
        report
            .log
            .contains("the provider's go.mod cannot be used: "),
        "{report}"
    );
}

/// Modules of the provider that its others need come from the checkout as well.
#[tokio::test]
async fn what_the_providers_modules_require_in_turn_is_replaced() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let module = |dir: &str, require: &str, code: &str| {
        let name = dir.trim_end_matches('/');
        format!(
            "-- {dir}go.mod --\nmodule example.com/prov/{name}\n\ngo 1.24\n{require}\n\
             -- {dir}a.go --\npackage {name}\n\n{code}\n"
        )
    };
    let require = |name: &str| {
        format!("\nrequire example.com/prov/{name} v0.0.0-00010101000000-000000000000\n")
    };
    let provider = [
        module(
            "one/",
            &require("two"),
            "import \"example.com/prov/two\"\n\nconst X = two.X",
        ),
        module(
            "two/",
            &require("three"),
            "import \"example.com/prov/three\"\n\nconst X = three.X",
        ),
        module("three/", "", "const X = 3"),
        // Nobody needs it, and it cannot be had.
        module(
            "four/",
            "\nrequire example.com/none v1.0.0\n",
            "const X = 4",
        ),
    ]
    .concat();
    let consumer = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
         require example.com/prov/one v1.0.0\n\
         -- a_test.go --\npackage cons\n\nimport (\n\t\"testing\"\n\n\t\"example.com/prov/one\"\n)\n\n\
         func TestA(t *testing.T) {\n\tif one.X != 3 {\n\t\tt.Fail()\n\t}\n}\n";
    let mut world = World::new(adapter, consumer, &provider);
    let base = world.is_the_base();
    let uses = "go.mod takes from the provider: example.com/prov/one (for tests only)";
    assert_eq!(base.uses_provider(), Some(uses));
    let on = world.run("on");
    for test in [COMPILES, TESTS_COMPILE, uses, ".TestA"] {
        on.is(test, "passed");
    }
    // There is no go.sum, so nobody else can build the test. That it was so before is no excuse.
    on.is(OWN_GO_MOD, "failed");
    let why = on.why(OWN_GO_MOD);
    assert!(why.contains("missing go.sum entry"), "{why}");
    assert!(why.contains("go get -t example.com/cons"), "{why}");
}

/// What vanishes from Go's cache during a build is reported at a position in the code. It must
/// not look like something that a change has broken, or can mend.
#[tokio::test]
async fn a_damaged_build_cache_is_no_result() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER);
    let cache = world.path("build-cache");
    let world = world.env("GOCACHE", &cache);
    let mut lost = 0;
    // Files with what the compiler knows of a package. The go command only looks whether there
    // is one of the right size.
    world.run("on").all("passed");
    for (path, content) in common::files(&cache) {
        if path.to_string_lossy().ends_with("-d") && content.starts_with(b"!<arch>\n") {
            std::fs::set_permissions(cache.join(&path), PermissionsExt::from_mode(0o600)).unwrap();
            std::fs::write(cache.join(&path), vec![b'x'; content.len()]).unwrap();
            lost += 1;
        }
    }
    assert!(lost > 0);
    write(
        &world.consumer(),
        "-- other/o.go --\npackage other\n\nimport \"fmt\"\n\nvar _ = fmt.Sprint()\n",
    );
    let report = world.run("on");
    assert!(!report.done && !report.success, "{report}");
    assert!(report.outcomes.is_empty(), "{report}");
}

/// Build tags of the realm are used in every build.
#[tokio::test]
async fn the_realms_build_tags_count_with_a_provider_too() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    publish_versions(&world);
    world.go(&["mod", "tidy"]);
    world.settings.build_tags = vec!["special".into()];
    world.is_the_base();
    write(
        &world.consumer(),
        "-- cmd/special.go --\n//go:build special\n\npackage main\n\nimport \"example.com/prov\"\n\n\
         var n = prov.Get().Quantity\n",
    );
    let report = world.run("on");
    report.is(COMPILES, "passed");
    report.is(OWN_GO_MOD, "failed");
    write(&world.consumer(), ADAPTED);
    world.settings.build_tags.clear();
    let report = world.start(Mode::Run, "on", ".");
    assert!(!report.log.contains("cmd/special.go"), "{report}");
}

/// What the compiler finds in a consumer is all that is noticed there if no test gets to what the
/// provider has. Both listings are fine otherwise.
#[tokio::test]
async fn tests_that_do_not_get_to_the_provider_are_told_from_those_that_do() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER);
    assert_eq!(world.list().reaches_provider, None, "nobody has asked");
    assert_eq!(world.is_the_base().reaches_provider, Some(true));
    // Without the test in its package, only other/ has one. The package uses the provider as
    // before.
    std::fs::remove_file(world.consumer().join("report/report_test.go")).unwrap();
    let base = world.is_the_base();
    assert_eq!(base.reaches_provider, Some(false), "{base}");
    // Through a package of its own.
    write(
        &world.consumer(),
        "-- other/more_test.go --\npackage other_test\n\nimport _ \"example.com/cons/report\"\n",
    );
    assert_eq!(world.is_the_base().reaches_provider, Some(true));
    // Nothing is known of tests that are not run.
    world.settings.skip_packages = vec!["./...".into()];
    assert_eq!(world.is_the_base().reaches_provider, None);
}
