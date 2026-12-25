//! The program that an agent finds beside its workspace.

mod common;

use std::path::Path;
use std::process::Command;

use common::{adapter, files, write, World};
use mas_go::{Check, CHECK};

const CONSUMER: &str = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- a.go --
package cons

import "example.com/prov"

var X = prov.Get().Qty
-- a_test.go --
package cons

import "testing"

func TestX(t *testing.T) {
	if X != 5 {
		t.Errorf("X is %d", X)
	}
}
func TestSkipped(t *testing.T) { t.Skip() }
"#;

const ADAPTED: &str = r#"
-- a.go --
package cons

import "example.com/prov"

var X = prov.Get().Quantity
"#;

const PROVIDER: &str = r#"
-- go.mod --
module example.com/prov

go 1.24
-- old.go --
//go:build !mas_old_path_off

package prov

type Item struct{ Qty, Quantity int }

func Get() Item { return Item{5, 5} }
-- new.go --
//go:build mas_old_path_off

package prov

type Item struct{ Quantity int }

func Get() Item { return Item{5} }
"#;

/// The go.sum of somebody who once had version 1.0.0 of a module.
fn sums(module: &str) -> String {
    let hash = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let module = format!("example.com/{module} v1.0.0");
    format!("{module} {hash}\n{module}/go.mod {hash}\n")
}

/// A run directory as the worker leaves it.
async fn run_dir(world: &World, go: &mas_go::Go, module: &str) {
    let check = Check {
        workspace: "cons".into(),
        provider: "prov".into(),
        module: module.into(),
        old_path: vec!["on".into(), "off".into()],
        seconds: 300,
    };
    go.leave_check(&world.path("."), &check).await.unwrap();
}

/// Runs it from somewhere in the workspace and returns its exit status and what it said.
fn run(world: &World, args: &[&str]) -> (i32, String) {
    let before = (files(&world.consumer()), files(&world.provider()));
    let output = Command::new(Path::new("..").join(CHECK))
        .args(args)
        .current_dir(world.consumer())
        .env(
            "GOPROXY",
            format!("file://{}", world.path("proxy").display()),
        )
        .env("GOSUMDB", "off")
        .env("GOMODCACHE", world.path("module-cache"))
        // What somebody has set for all their work, by "go env -w" too.
        .env("GOFLAGS", "-run=nothing")
        .env("GOENV", world.path("go-env"))
        .output()
        .unwrap();
    let after = (files(&world.consumer()), files(&world.provider()));
    assert_eq!(before, after, "a checkout was changed");
    let mut said = String::from_utf8(output.stdout).unwrap();
    said.push_str(std::str::from_utf8(&output.stderr).unwrap());
    (output.status.code().unwrap(), said)
}

#[track_caller]
fn says(said: &str, texts: &[&str]) {
    let mut rest = said;
    for text in texts {
        let Some((_, after)) = rest.split_once(text) else {
            panic!("no {text:?} after what comes before it:\n{said}");
        };
        rest = after;
    }
}

#[tokio::test]
async fn an_agent_sees_what_the_runner_will_see() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    run_dir(&world, &adapter.go, ".").await;
    std::fs::write(
        world.path("go-env"),
        "GOFLAGS=-tags=mas_old_path_off\nGOOS=plan9\n",
    )
    .unwrap();
    let left: Vec<_> = files(&world.path("check")).into_keys().collect();
    assert_eq!(left, [Path::new("run"), Path::new("settings.json")]);

    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &[
            "== tests with MAS_OLD_PATH=on\n",
            "1 passed, 0 failed, 1 skipped\n",
            "== tests with MAS_OLD_PATH=off\n",
            "a.go:5:20: prov.Get().Qty undefined",
            "FAILED example.com/cons.TestX\n",
            "FAILED go build ./...\n",
            "0 passed, 3 failed, 0 skipped\n",
            "== some tests failed\n",
        ],
    );
    let (status, said) = run(&world, &["on"]);
    assert_eq!(status, 0, "{said}");
    assert!(!said.contains("=off"), "{said}");
    assert_eq!(run(&world, &["off"]).0, 1);
    let (status, said) = run(&world, &["maybe"]);
    assert_eq!(status, 1);
    says(&said, &["say on or off, for MAS_OLD_PATH, not \"maybe\""]);

    write(&world.consumer(), ADAPTED);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
    // No go.sum at all is something that a consumer can do something about.
    says(&said, &["Note:", "missing go.sum entry", "== all passed"]);
    // The provider's module cannot be had, so whether go.mod is right is open.
    write(
        &world.consumer(),
        &format!("-- go.sum --\n{}", sums("prov")),
    );
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
    says(
        &said,
        &[
            "== tests with MAS_OLD_PATH=off\n",
            "1 passed, 0 failed, 1 skipped\n",
            "Not checked: whether this also builds without the provider's checkout",
            "== all passed\n",
        ],
    );
    assert_eq!(said.matches("Not checked").count(), 1, "{said}");
}

#[tokio::test]
async fn an_agent_is_told_to_name_a_newer_version() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    run_dir(&world, &adapter.go, ".").await;
    let version = |fields: &str| {
        format!(
            "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- item.go --\npackage prov\n\n\
             type Item struct{{ {fields} int }}\n\nfunc Get() (i Item) {{ return }}\n"
        )
    };
    world.publish("example.com/prov", "v1.0.0", &version("Qty"));
    world.publish("example.com/prov", "v1.1.0", &version("Qty, Quantity"));
    world.go(&["mod", "tidy"]);
    let (_, said) = run(&world, &[]);
    // It fails anyway, for a reason that is told.
    assert!(!said.contains("Note:"), "{said}");

    write(&world.consumer(), ADAPTED);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
    says(
        &said,
        &[
            "Note: without the provider's checkout, with the versions that go.mod names, this \
             does not build. If it did before your change, go.mod has to name a version",
            "Get().Quantity undefined",
            "== all passed\n",
        ],
    );
    world.go(&["get", "example.com/prov@v1.1.0"]);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
    assert!(
        !said.contains("Note:") && !said.contains("Not checked"),
        "{said}"
    );
}

#[tokio::test]
async fn nothing_to_run_and_no_end_have_their_own_answers() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, "", PROVIDER).with_proxy();
    run_dir(&world, &adapter.go, "sub").await;
    write(
        &world.consumer(),
        "-- sub/go.mod --\nmodule example.com/cons\n\ngo 1.24\n-- sub/a.go --\npackage cons\n",
    );
    let nothing = "== nothing was tested: there are no tests, or all were skipped\n";
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 5, "{said}");
    says(&said, &["0 passed, 0 failed, 0 skipped\n", nothing]);
    write(
        &world.consumer(),
        "-- sub/a_test.go --\npackage cons\n\nimport \"testing\"\n\n\
         func TestA(t *testing.T) { t.Skip(\"not here\") }\n",
    );
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 5, "{said}");
    says(
        &said,
        &["not here", "0 passed, 0 failed, 1 skipped\n", nothing],
    );

    write(
        &world.consumer(),
        "-- sub/a_test.go --\npackage cons\n\nimport (\n\t\"syscall\"\n\t\"testing\"\n)\n\n\
         func TestA(t *testing.T) { syscall.Kill(syscall.Getpid(), syscall.SIGKILL) }\n",
    );
    let (status, said) = run(&world, &["on"]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &[
            "the tests could not be run to the end: the tests of example.com/cons were killed, or",
            "== some tests failed\n",
        ],
    );

    // Somebody has to do something about a module that cannot be had.
    write(
        &world.consumer(),
        &format!("-- sub/go.sum --\n{}", sums("dep")),
    );
    write(
        &world.consumer(),
        "-- sub/go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire example.com/dep v1.0.0\n\
         -- sub/a.go --\npackage cons\n\nimport _ \"example.com/dep\"\n",
    );
    let (status, said) = run(&world, &["on"]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &["example.com/dep@v1.0.0", "no such file or directory"],
    );
    says(
        &said,
        &[
            "0 passed, 0 failed, 0 skipped\n",
            "the tests could not be run to the end",
        ],
    );
}
