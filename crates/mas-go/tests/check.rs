//! The program that an agent finds beside its workspace.

mod common;

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{adapter, files, launcher, write, World};
use mas_go::{Check, Go, Settings, CHECK, OWN_GO_MOD};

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
    let left: Vec<_> = files(&world.path("check")).into_keys().collect();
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
    let version = |fields: &str| {
        format!(
            "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n-- item.go --\npackage prov\n\n\
             type Item struct{{ {fields} int }}\n\nfunc Get() (i Item) {{ return }}\n"
        )
    };
    world.publish("example.com/prov", "v1.0.0", &version("Qty"));
    world.publish("example.com/prov", "v1.1.0", &version("Qty, Quantity"));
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
