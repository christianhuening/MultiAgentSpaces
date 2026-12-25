//! The program that an agent finds beside its workspace.

mod common;

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{adapter, files, launcher, served_in, write, World, SERVES};
use mas_go::{Check, Go, Settings, CHECK, NOT_ALONE, OWN_GO_MOD, TESTS_NOT_ALONE, USES_GONE};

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

/// Git in the workspace, for its author.
fn git(world: &World, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
    command.args(args).current_dir(world.consumer());
    command.env("GIT_CONFIG_GLOBAL", "/dev/null");
    let done = command.output().unwrap();
    assert!(done.status.success(), "{done:?}");
    String::from_utf8(done.stdout).unwrap().trim().to_owned()
}

/// Commits the workspace as it is: that is what the agent begins with.
fn commit(world: &World) -> String {
    git(world, &["init", "--quiet"]);
    git(world, &["add", "--all"]);
    git(
        world,
        &["commit", "--quiet", "--allow-empty", "--message=base"],
    );
    git(world, &["rev-parse", "HEAD"])
}

/// What the worker says, with the workspace as it is now for the base.
fn settings(world: &World) -> Check {
    Check {
        workspace: "cons".into(),
        provider: "prov".into(),
        module: ".".into(),
        old_path: vec!["on".into(), "off".into()],
        seconds: 300,
        base: commit(world),
        settings: Settings::default(),
        test_env: BTreeMap::new(),
    }
}

/// Makes a run directory as the worker leaves it. The person's cache of modules is the world's.
async fn run_dir(world: &World, go: &Go, check: &Check) {
    let real = go.program().display();
    let cache = world.path("module-cache");
    let script = format!("exec env GOMODCACHE='{}' '{real}' \"$@\"", cache.display());
    let dir = tempfile::tempdir().unwrap();
    let go = Go::find(&launcher(dir.path(), &script), dir.path()).await;
    let go = go.unwrap();
    go.leave_check(&world.path("."), check).await.unwrap();
}

/// The program, started from somewhere in the workspace as an agent would.
fn program(world: &World, args: &[&str]) -> Command {
    let mut command = Command::new(Path::new("..").join(CHECK));
    let proxy = format!("file://{}", world.path("proxy").display());
    command
        .args(args)
        .current_dir(world.consumer())
        .env("GOPROXY", proxy)
        .env("GOSUMDB", "off")
        // What somebody has set for all their work, by "go env -w" too.
        .env("GOFLAGS", "-run=nothing")
        .env("GOENV", world.path("go-env"));
    command
}

/// Runs it and returns its exit status and what it said.
fn run(world: &World, args: &[&str]) -> (i32, String) {
    let before = (files(&world.consumer()), files(&world.provider()));
    let output = program(world, args).output().unwrap();
    let after = (files(&world.consumer()), files(&world.provider()));
    assert_eq!(before, after, "a checkout was changed");
    let mut left: Vec<_> = files(&world.path("check")).into_keys().collect();
    let gone = Path::new(USES_GONE).file_name().map(Path::new);
    left.retain(|file| Some(file.as_path()) != gone);
    assert_eq!(left, [Path::new("run"), Path::new("settings.json")]);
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
    run_dir(&world, &adapter.go, &settings(&world)).await;
    std::fs::write(
        world.path("go-env"),
        "GOFLAGS=-tags=mas_old_path_off\nGOOS=plan9\n",
    )
    .unwrap();

    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &[
            "GOFLAGS (-run=nothing) is not used. Build tags are set by build_tags in the table go",
            "== tests with MAS_OLD_PATH=on\n",
            "1 passed, 0 failed, 1 skipped\n",
            "== tests with MAS_OLD_PATH=off\n",
            "a.go:5:20: prov.Get().Qty undefined",
            "FAILED go build ./...\n",
            "FAILED example.com/cons.TestX\n",
            "FAILED go vet ./...\n",
            "0 passed, 4 failed, 0 skipped\n",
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
    // Without a go.sum it did not build alone before either. That is not for the agent to mend.
    assert!(
        !said.contains("Not checked") && !said.contains(NOTE),
        "{said}"
    );
    says(
        &said,
        &["1 passed, 0 failed, 1 skipped\n", "== all passed\n"],
    );

    // The provider's module cannot be had, so whether it did is open.
    let sums = format!("-- go.sum --\n{}", sums("prov"));
    write(&world.consumer(), &sums);
    run_dir(&world, &adapter.go, &settings(&world)).await;
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
    says(
        &said,
        &[
            "== tests with MAS_OLD_PATH=off\n",
            "Not checked: whether this also builds without the provider's checkout",
            "could not be downloaded",
            "1 passed, 0 failed, 1 skipped\n",
            "== all passed\n",
        ],
    );
    assert_eq!(said.matches("Not checked").count(), 1, "{said}");

    // Whatever is known of it, this is wrong.
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire example.com/prov v1.0.0\n\n\
         replace example.com/prov => ../prov\n",
    );
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    let why = "go.mod has a replace that leads out of this repository: example.com/prov => ../prov";
    says(
        &said,
        &[NOTE, why, "FAILED", OWN_GO_MOD, "1 passed, 1 failed"],
    );
}

/// What an agent is told if go.mod has not followed.
const NOTE: &str =
    "Without the provider's checkout this does not build, but before your change it \
                    did. go.mod has to name a version of the provider that has what you use now";

#[tokio::test]
async fn an_agent_has_to_name_a_newer_version() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    let version = |fields: &str, values: &str| {
        format!(
            "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- item.go --\npackage prov\n\n\
             type Item struct{{ {fields} int }}\n\nfunc Get() Item {{ return Item{{{values}}} }}\n"
        )
    };
    world.publish("example.com/prov", "v1.0.0", &version("Qty", "5"));
    world.publish(
        "example.com/prov",
        "v1.1.0",
        &version("Qty, Quantity", "5, 5"),
    );
    world.go(&["mod", "tidy"]);
    // Conversions of the person's own must not change what the base is.
    write(&world.consumer(), "-- .gitattributes --\n*.go ident\n");
    run_dir(&world, &adapter.go, &settings(&world)).await;
    let (_, said) = run(&world, &[]);
    // It fails anyway, for a reason that is told.
    assert!(!said.contains(NOTE), "{said}");

    write(&world.consumer(), ADAPTED);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &[
            NOTE,
            "It does not build with its own go.mod: ./a.go:5:20: prov.Get().Quantity undefined",
            "FAILED go build -mod=readonly ./...\n",
            "1 passed, 1 failed, 1 skipped\n",
            "== some tests failed\n",
        ],
    );
    // It is no matter of the old behaviour, so it is said once, at the end.
    assert_eq!(said.matches(NOTE).count(), 1, "{said}");
    world.go(&["get", "example.com/prov@v1.1.0"]);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
    assert!(
        !said.contains(NOTE) && !said.contains("Not checked"),
        "{said}"
    );

    // Neither may it do without the provider.
    write(
        &world.consumer(),
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\
         -- a.go --\npackage cons\n\nvar X = 5\n",
    );
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &["FAILED go.mod takes from the provider: example.com/prov\n"],
    );
}

/// What does not show when it is built: a field of something that comes as JSON, for example.
#[tokio::test]
async fn an_agent_has_to_pass_the_tests_with_the_version_it_names() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let consumer = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- a.go --
package cons

import (
	"strings"

	"example.com/prov"
)

func Has(field string) bool { return strings.Contains(prov.Get(), field) }

const Field = "cents"
-- a_test.go --
package cons

import "testing"

func TestAmount(t *testing.T) {
	if !Has(Field) {
		t.Errorf("there is no %s in it", Field)
	}
}
"#;
    let provider = |answer: &str| {
        format!(
            "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- get.go --\npackage prov\n\n\
             func Get() string {{ return \"{answer}\" }}\n"
        )
    };
    let world = World::new(adapter, consumer, &provider("amount cents")).with_proxy();
    world.publish("example.com/prov", "v1.0.0", &provider("cents"));
    world.publish("example.com/prov", "v1.1.0", &provider("cents amount"));
    world.go(&["mod", "tidy"]);
    run_dir(&world, &adapter.go, &settings(&world)).await;
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");

    let adapted = consumer.replace("Field = \"cents\"", "Field = \"amount\"");
    let adapted = &adapted[adapted.find("-- a.go").unwrap()..];
    write(&world.consumer(), adapted);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &[
            "== tests with MAS_OLD_PATH=on\n",
            "1 passed, 0 failed, 0 skipped\n",
            "== tests with MAS_OLD_PATH=off\n",
            TESTS_NOT_ALONE,
            "with example.com/prov v1.0.0, which go.mod names:\nexample.com/cons.TestAmount\n",
            "go.mod has to require a version of the provider that has what they need",
            "there is no amount in it",
            &format!("FAILED {OWN_GO_MOD}\n"),
            "1 passed, 1 failed, 0 skipped\n",
            "== some tests failed\n",
        ],
    );
    assert!(!said.contains(NOTE) && !said.contains(NOT_ALONE), "{said}");
    assert_eq!(said.matches(TESTS_NOT_ALONE).count(), 1, "{said}");
    // Whoever only asks for one half gets that.
    let (status, said) = run(&world, &["off"]);
    assert_eq!(status, 0, "{said}");

    world.go(&["get", "example.com/prov@v1.1.0"]);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");

    // A runner does not look either if the branch did not build alone before.
    let go_mod = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
                  require example.com/prov v1.0.0\n";
    write(&world.consumer(), consumer);
    std::fs::remove_file(world.consumer().join("go.sum")).unwrap();
    run_dir(&world, &adapter.go, &settings(&world)).await;
    write(&world.consumer(), &format!("{adapted}{go_mod}"));
    world.go(&["mod", "tidy"]);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
}

/// A runner has a new checkout for each run, and a copy for the tests that run again in it.
#[tokio::test]
async fn tests_of_an_agent_do_not_find_what_others_have_left() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let consumer = r#"
-- go.mod --
module example.com/cons

go 1.24

require example.com/prov v1.0.0
-- db/seed.txt --
0
-- db/db_test.go --
package db

import (
	"os"
	"os/exec"
	"strings"
	"testing"

	"example.com/prov"
)

func TestCreates(t *testing.T) {
	prov.Get()
	file, err := os.OpenFile("test.db", os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	file.Close()
	seed, err := os.ReadFile("seed.txt")
	if err != nil || string(seed) != "0\n" {
		t.Errorf("%q %v", seed, err)
	}
	os.WriteFile("seed.txt", []byte("more"), 0o600)
	// Some look for the root of the repository.
	root, err := exec.Command("git", "rev-parse", "--show-toplevel").Output()
	dir, _ := os.Getwd()
	if err != nil || strings.TrimSpace(string(root))+"/db" != dir {
		t.Errorf("%s is the root for %s: %v", root, dir, err)
	}
	home, _ := os.UserHomeDir()
	for _, dir := range []string{home, os.TempDir()} {
		if err := os.Mkdir(dir+"/state", 0o700); err != nil {
			t.Error(err)
		}
	}
}
"#;
    let provider =
        "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- get.go --\npackage prov\n\n\
                    func Get() {}\n";
    let world = World::new(adapter, consumer, provider).with_proxy();
    world.publish("example.com/prov", "v1.0.0", provider);
    world.go(&["mod", "tidy"]);
    run_dir(&world, &adapter.go, &settings(&world)).await;
    let check = || {
        let done = program(&world, &[]).output().unwrap();
        let said = String::from_utf8(done.stdout).unwrap();
        (done.status.code(), said)
    };
    let (status, said) = check();
    assert_eq!(status, Some(0), "{said}");
    let once = "1 passed, 0 failed, 0 skipped\n";
    let left = "In your workspace this has changed while the tests ran: db/seed.txt, db/test.db. \
                If it is they that did it, undo it before you run them again";
    says(&said, &[once, once, left, "== all passed\n"]);
    // It is the agent's, who may have been writing there itself.
    let seed = world.consumer().join("db/seed.txt");
    assert_eq!(std::fs::read_to_string(&seed).unwrap(), "more");
    std::fs::write(&seed, "0\n").unwrap();
    std::fs::remove_file(world.consumer().join("db/test.db")).unwrap();
    assert_eq!(check().0, Some(0));
    let names = |dir: &str| std::fs::read_dir(world.path(dir)).unwrap().count();
    assert_eq!(names("check"), 2);
}

/// Then the agent has done all it can, and the worker can tell whose turn it is.
#[tokio::test]
async fn an_agent_is_told_if_it_is_the_tests_that_use_what_is_gone() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let test = "-- old_test.go --\npackage cons\n\nimport (\n\t\"testing\"\n\n\
                \t\"example.com/prov\"\n)\n\n\
                func TestOld(t *testing.T) { _ = prov.Item{Qty: 1} }\n";
    let world = World::new(adapter, &format!("{CONSUMER}{test}"), PROVIDER).with_proxy();
    run_dir(&world, &adapter.go, &settings(&world)).await;
    let gone = world.path(USES_GONE);
    // First the code has to compile.
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    assert!(!gone.exists() && !said.contains("Not for you"), "{said}");

    write(&world.consumer(), ADAPTED);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    let complaint = "old_test.go:9:44: unknown field Qty in struct literal of type prov.Item";
    says(
        &said,
        &[
            "== tests with MAS_OLD_PATH=off\n",
            "FAILED go vet ./...\n",
            "0 passed, 4 failed, 0 skipped\n",
            "Not for you to mend: these tests use what the provider no longer has",
            complaint,
            "== some tests failed\n",
        ],
    );
    assert!(!said.contains("FAILED go build ./..."), "{said}");
    let told = std::fs::read_to_string(&gone).unwrap();
    assert!(
        told.contains(complaint) && !told.contains("Not for"),
        "{told}"
    );

    // It is about the last time.
    let (status, said) = run(&world, &["on"]);
    assert_eq!(status, 0, "{said}");
    assert!(!gone.exists());
}

/// Whoever runs the worker can give it more time, and has to know where.
#[tokio::test]
async fn it_is_told_where_the_time_limit_comes_from() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let files = "-- a_test.go --\npackage cons\n\nimport (\n\t\"testing\"\n\t\"time\"\n)\n\n\
                 func TestSleeps(t *testing.T) { time.Sleep(time.Hour) }\n";
    let world = World::new(adapter, files, PROVIDER).with_proxy();
    let check = Check {
        seconds: 10,
        ..settings(&world)
    };
    run_dir(&world, &adapter.go, &check).await;
    let (status, said) = run(&world, &["on"]);
    assert_eq!(status, 1, "{said}");
    says(
        &said,
        &[
            "There is no time left after 10s.\n",
            "the tests could not be run to the end: the tests took too long\n",
            "The limit of 10 s for each step is run_timeout in the table [worker] of the profile",
            "== some tests failed\n",
        ],
    );
}

/// The same that a runner turns down, as it knows the state before the change as well.
#[tokio::test]
async fn an_agent_has_to_go_on_using_the_provider() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let uses = "go.mod takes from the provider: example.com/prov";
    let world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    let whole = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- item.go --\npackage prov\n\n\
                 type Item struct{ Qty, Quantity int }\n\n\
                 func Get() (i Item) { return Item{5, 5} }\n";
    world.publish("example.com/prov", "v1.0.0", whole);
    world.go(&["mod", "tidy"]);
    run_dir(&world, &adapter.go, &settings(&world)).await;
    write(&world.consumer(), ADAPTED);
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");

    // Its old code is copied, and what tests import does not count for the code.
    let copied = "-- a.go --\npackage cons\n\nvar X = 5\n";
    let test = "-- b/b_test.go --\npackage b\n\nimport _ \"example.com/prov\"\n";
    for (test, why) in [("", "Nothing of the provider's"), (test, "Only tests use")] {
        write(&world.consumer(), &format!("{copied}{test}"));
        let (status, said) = run(&world, &[]);
        assert_eq!(status, 1, "{said}");
        says(
            &said,
            &[why, &format!("FAILED {uses}\n"), "some tests failed"],
        );
        assert!(!said.contains(NOTE), "{said}");
    }

    // Or all of it, under its own name.
    std::fs::remove_dir_all(world.consumer().join("b")).unwrap();
    let go_mod = std::fs::read_to_string(world.consumer().join("go.mod")).unwrap();
    write(
        &world.consumer(),
        &format!(
            "{ADAPTED}-- go.mod --\n{go_mod}\nreplace example.com/prov => ./copy\n\
             -- copy/a.go --\npackage prov\n\ntype Item struct{{ Quantity int }}\n\n\
             func Get() Item {{ return Item{{5}} }}\n-- copy/go.mod --\nmodule example.com/prov\n"
        ),
    );
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 1, "{said}");
    let why = "go.mod has a replace for a module of the provider's: example.com/prov => ./copy";
    says(&said, &[NOTE, why, &format!("FAILED {OWN_GO_MOD}\n")]);

    // Nobody has to do more than before.
    let world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    write(&world.consumer(), &format!("{copied}{test}"));
    run_dir(&world, &adapter.go, &settings(&world)).await;
    write(
        &world.consumer(),
        "-- a.go --\npackage cons\n\nvar X = 2 + 3\n",
    );
    let (status, said) = run(&world, &[]);
    assert_eq!(status, 0, "{said}");
}

/// The person's environment is the way to their clusters and accounts. What an agent has written
/// must not find it.
#[tokio::test]
async fn tests_get_nothing_of_the_persons_environment() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(
        adapter,
        "-- a_test.go --
package cons

import (
	\"os\"
	\"os/exec\"
	\"path/filepath\"
	\"strings\"
	\"testing\"
)

func TestEnvironment(t *testing.T) {
	for _, variable := range os.Environ() {
		name, _, _ := strings.Cut(variable, \"=\")
		t.Log(\"has \" + name + \".\")
	}
	t.Log(\"PATH is \" + os.Getenv(\"PATH\") + \".\")
	home, err := os.UserHomeDir()
	inside, err2 := os.ReadDir(home)
	for _, entry := range inside {
		// The go command keeps notes there.
		if entry.Name() != \".config\" {
			t.Error(entry)
		}
	}
	if err != nil || err2 != nil {
		t.Error(home, err, err2)
	}
	if os.TempDir() == \"/tmp\" || filepath.Dir(os.TempDir()) != filepath.Dir(home) {
		t.Error(os.TempDir())
	}
	if out, err := exec.Command(\"go\", \"env\", \"GOPROXY\").Output(); string(out) != \"off\\n\" {
		t.Error(string(out), err)
	}
	// A log is only shown of what failed.
	if os.Getenv(\"MAS_OLD_PATH\") == \"off\" {
		t.Fail()
	}
}
-- special_test.go --
//go:build special

package cons

import \"testing\"

func TestSpecial(t *testing.T) {}
-- e2e/e_test.go --
package e2e

import \"testing\"

func TestCluster(t *testing.T) { t.Fail() }
",
        PROVIDER,
    )
    .with_proxy();
    let check = Check {
        settings: Settings {
            build_tags: vec!["special".into()],
            skip_packages: vec!["./e2e/...".into()],
        },
        test_env: BTreeMap::from([("ASSETS".into(), "/opt/assets".into())]),
        ..settings(&world)
    };
    run_dir(&world, &adapter.go, &check).await;
    let output = program(&world, &[])
        .env("KUBECONFIG", "/home/somebody/.kube/config")
        .env("AWS_PROFILE", "production")
        .env("SSH_AUTH_SOCK", "/run/agent")
        .output()
        .unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(1), "{said}");
    says(
        &said,
        &[
            "2 passed, 0 failed, 0 skipped\n",
            "1 passed, 1 failed, 0 skipped\n",
        ],
    );
    let mut names: Vec<_> = said
        .lines()
        .filter_map(|line| line.split_once(": has ")?.1.strip_suffix('.'))
        // The go command's own, for the tests.
        .filter(|name| !name.starts_with("GO") && !["PWD", "CC", "CXX", "AR"].contains(name))
        .collect();
    names.sort_unstable();
    let expected = [
        "ASSETS",
        "HOME",
        "MAS_FIXTURE_DIR",
        "MAS_OLD_PATH",
        "PATH",
        "TMPDIR",
    ];
    assert_eq!(names, expected, "{said}");
    let bin = adapter.go.program().parent().unwrap().display().to_string();
    assert!(said.contains("PATH is ") && said.contains(&bin), "{said}");
    assert!(said.contains("/usr/local/bin:/usr/bin:/bin"), "{said}");
}

/// The directory of a test may be 40 characters longer than with `go test`. The worker needs up to
/// 26 of them for that of the run: `/tmp/`, a name with something random, and another one.
#[tokio::test]
async fn tests_of_an_agent_can_listen_on_a_socket_too() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let files = SERVES.replace("l.Close()", "l.Close()\n\tt.Fail()");
    let world = World::new(adapter, &files, PROVIDER).with_proxy();
    run_dir(&world, &adapter.go, &settings(&world)).await;
    let (_, said) = run(&world, &["on"]);
    says(
        &said,
        &[
            "listens on ",
            "FAILED example.com/cons/serves.TestServesOnASocket\n",
        ],
    );
    let dirs = served_in(&said);
    let above = world.path(".").as_os_str().len() - "/.".len();
    assert!(dirs[0].len() - above <= "/tmp".len() + 40 - 26, "{dirs:?}");
}

/// The worker stops its agent, with everything that it has started, by signals.
#[tokio::test]
async fn a_stopped_check_leaves_nothing_outside() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(
        adapter,
        "-- a_test.go --\npackage cons\n\nimport (\n\t\"os\"\n\t\"testing\"\n\t\"time\"\n)\n\n\
         func TestSleeps(t *testing.T) {\n\
         \tos.WriteFile(os.Getenv(\"READY\"), nil, 0o600)\n\ttime.Sleep(time.Hour)\n}\n",
        PROVIDER,
    )
    .with_proxy();
    let ready = world.path("ready");
    let check = Check {
        test_env: BTreeMap::from([("READY".into(), ready.display().to_string())]),
        ..settings(&world)
    };
    run_dir(&world, &adapter.go, &check).await;
    let outside = world.path("outside");
    std::fs::create_dir(&outside).unwrap();
    for signal in ["TERM", "INT", "KILL"] {
        let mut child = program(&world, &["on"])
            .env("TMPDIR", &outside)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        while !ready.exists() {
            assert_eq!(child.try_wait().unwrap(), None);
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_file(&ready).unwrap();
        // Nobody can clean up after being killed, so the worker kills the whole group.
        let id = match signal {
            "KILL" => format!("-{}", child.id()),
            _ => child.id().to_string(),
        };
        let mut kill = Command::new("kill");
        assert!(kill
            .args(["-s", signal, "--", &id])
            .status()
            .unwrap()
            .success());
        let status = child.wait().unwrap();
        assert!(!status.success());
        // Whatever cannot be cleaned up is where the worker will remove it.
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "{signal}");
        if signal != "KILL" {
            let left = std::fs::read_dir(world.path("check")).unwrap().count();
            assert_eq!(left, 2, "{signal}");
        }
    }
}

#[tokio::test]
async fn nothing_to_run_and_no_end_have_their_own_answers() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(
        adapter,
        "-- sub/go.mod --\nmodule example.com/cons\n\ngo 1.24\n-- sub/a.go --\npackage cons\n",
        PROVIDER,
    )
    .with_proxy();
    let check = Check {
        module: "sub".into(),
        ..settings(&world)
    };
    run_dir(&world, &adapter.go, &check).await;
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

/// It is told in one sentence, as for the runner.
#[tokio::test]
async fn a_go_that_is_too_old_is_told() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    let go_mod = std::fs::read_to_string(world.consumer().join("go.mod")).unwrap();
    let newer = go_mod.replace("go 1.24", "go 1.999");
    std::fs::write(world.consumer().join("go.mod"), newer).unwrap();
    run_dir(&world, &adapter.go, &settings(&world)).await;
    let (status, said) = run(&world, &["on"]);
    assert_eq!(status, 1, "{said}");
    let version = adapter.go.version().trim_start_matches("go");
    let why = format!(
        "the tests could not be run to the end: go.mod asks for Go 1.999, but this machine has Go \
         {version}. Install Go 1.999 or newer\n"
    );
    says(&said, &["0 passed, 0 failed, 0 skipped\n", &why]);
}
