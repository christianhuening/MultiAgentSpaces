//! Consumers with the module of a provider, in its checkout and by its versions.

mod common;

use common::{adapter, write, World};
use mas_go::{COMPILES, OWN_GO_MOD};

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
    let world = World::new(adapter, CONSUMER, PROVIDER);
    let mut listed = world.listed();
    listed.sort();
    let expected = [
        "/other.TestOther",
        "/report.TestSetting",
        "/report.TestTotal",
        COMPILES,
    ];
    assert_eq!(listed, expected);
    world.run("on").all("passed");
    let control = world.run("off");
    assert!(control.done, "{control}");
    control.is(COMPILES, "failed");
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
            "cannot find module providing package example.com/none/of/these",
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
        report.is(COMPILES, "failed");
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
        off.log.contains("build constraints exclude all Go files"),
        "{off}"
    );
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
        assert_eq!(listed.len(), 4, "{replace}: {listed:?}");
        world.run("on").all("passed");
    }

    // One that this Go does not understand is the machine's fault, not the consumer's.
    let provider = PROVIDER.replace("go 1.24", "go 1.999");
    let world = World::new(adapter, CONSUMER, &provider);
    for report in [world.list(), world.run("on")] {
        report.broke_off("requires go >= 1.999");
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
        report.broke_off("");
        assert!(report.log.contains("GOPROXY=off"), "{report}");
        assert!(report.outcomes.is_empty(), "{report}");
    }
    // Nothing says that the provider's version 1.0.0 must be there.
    let fetched = world.fetch();
    assert!(fetched.done && fetched.success, "{fetched}");
    assert_eq!(fetched.discovered, [""; 0]);
    assert_eq!(world.listed().len(), 4);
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
    )
    .with_own_go_mod();
    assert_eq!(world.listed(), [COMPILES, ".TestContract"]);
    world.run("off").all("passed");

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

/// After the merge nobody replaces anything.
#[tokio::test]
async fn a_consumer_must_also_build_with_the_version_it_names() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER)
        .with_proxy()
        .with_own_go_mod();
    world.publish("example.com/prov", "v1.0.0", ITEM_1);
    world.go(&["mod", "tidy"]);
    std::fs::remove_dir_all(world.path("module-cache/cache/download")).unwrap();

    // Without the module nobody can tell, so it is not asked; and later it is no failure.
    assert!(!world.listed().contains(&OWN_GO_MOD.to_owned()));
    let report = world.run("on");
    report.broke_off("the module with its own go.mod needs a module that could not be downloaded");
    report.is("/report.TestTotal", "passed");
    assert_eq!(report.outcomes.get(OWN_GO_MOD), None);

    assert!(world.fetch().done);
    assert!(world.listed().contains(&OWN_GO_MOD.to_owned()));
    world.run("on").all("passed");
    world.run("off").is(OWN_GO_MOD, "passed");

    // Adapted, but still at the version that lacks the new field.
    write(&world.consumer(), ADAPTED);
    let behind = world.run("off");
    behind.is(COMPILES, "passed");
    behind.is("/report.TestTotal", "passed");
    behind.is(OWN_GO_MOD, "failed");
    assert!(
        behind.log.contains("does not build with its own go.mod"),
        "{behind}"
    );
    assert!(behind.log.contains("i.Quantity undefined"), "{behind}");
    // Such a repository has never passed it.
    assert!(!world.listed().contains(&OWN_GO_MOD.to_owned()));

    // The version is named, but go.sum was forgotten.
    world.publish("example.com/prov", "v1.1.0", ITEM_2);
    world.go(&["mod", "edit", "-require=example.com/prov@v1.1.0"]);
    assert!(world.fetch().done);
    let report = world.run("off");
    report.is(OWN_GO_MOD, "failed");
    assert!(report.log.contains("missing go.sum entry"), "{report}");

    world.go(&["get", "example.com/prov@v1.1.0"]);
    assert!(world.fetch().done);
    world.run("off").all("passed");
    world.run("on").all("passed");

    // With a checkout beside it, it would build for its author only.
    world.go(&["mod", "edit", "-replace=example.com/prov=../prov"]);
    let report = world.run("on");
    report.is(OWN_GO_MOD, "failed");
    report.is(COMPILES, "passed");
    let why = "go.mod replaces example.com/prov by ../prov, which is not in this repository";
    assert!(report.log.contains(why), "{report}");
}

/// Others build with the vendor directory, so it has to follow.
#[tokio::test]
async fn a_vendor_directory_is_part_of_what_a_consumer_names() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER)
        .with_proxy()
        .with_own_go_mod();
    world.publish("example.com/prov", "v1.0.0", ITEM_1);
    world.publish("example.com/prov", "v1.1.0", ITEM_2);
    world.go(&["mod", "tidy"]);
    world.go(&["mod", "vendor"]);
    assert!(world.fetch().done);
    assert!(world.listed().contains(&OWN_GO_MOD.to_owned()));
    world.run("on").all("passed");
    // The provider's checkout is used in spite of it.
    world.run("off").is(COMPILES, "failed");

    write(&world.consumer(), ADAPTED);
    world.go(&["get", "example.com/prov@v1.1.0"]);
    let report = world.run("off");
    report.is(COMPILES, "passed");
    report.is(OWN_GO_MOD, "failed");
    assert!(report.log.contains("inconsistent vendoring"), "{report}");
    world.go(&["mod", "vendor"]);
    world.run("off").all("passed");
}
