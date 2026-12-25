//! The worker in realms whose repositories are in Go.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use common::*;
use mas_core::{Space, Step};
use mas_demo::names;
use mas_harness::{HarnessEvent, MockHarness};
use mas_trust::{FixtureRef, TaskRole};
use mas_vocab::kinds::{OpenTo, Patch, Problem, Realm, Task, Usage};
use mas_vocab::{BranchName, CommitId, Framework, Git, Kind, RepoDir, RepoUrl, DEFAULT_SPACE};
use mas_worker::{Outcome, WorkerConfig, COULD_NOT_WORK};

const NOW: Duration = Duration::ZERO;

/// Tells how many there are of each thing.
const PROVIDER: &[(&str, &str)] = &[
    ("go.mod", "module example.com/inventory.git\n\ngo 1.24\n"),
    (
        "item.go",
        r#"package inventory

type Item struct {
	Name string
	Qty  int
}

func Stock() []Item { return []Item{{Name: "nut", Qty: 2}, {Name: "bolt", Qty: 3}} }
"#,
    ),
    (
        "item_test.go",
        r#"package inventory

import "testing"

func TestStock(t *testing.T) {
	if len(Stock()) != 2 {
		t.Fail()
	}
}
"#,
    ),
];

/// Gives the number a second name, in the way the brief describes.
const EXPAND: &str = r#"
cat > item.go <<'END'
package inventory

func Stock() []Item { return []Item{item("nut", 2), item("bolt", 3)} }
END
cat > item_old.go <<'END'
//go:build !mas_old_path_off

package inventory

type Item struct {
	Name     string
	Quantity int
	// Deprecated: use Quantity.
	Qty int
}

func item(name string, n int) Item { return Item{Name: name, Quantity: n, Qty: n} }
END
cat > item_new.go <<'END'
//go:build mas_old_path_off

package inventory

type Item struct {
	Name     string
	Quantity int
}

func item(name string, n int) Item { return Item{Name: name, Quantity: n} }
END
"#;

const CONSUMER: &[(&str, &str)] = &[
    (
        "go.mod",
        "module example.com/report\n\ngo 1.24\n\nrequire example.com/inventory.git v1.0.0\n",
    ),
    (
        "report.go",
        r#"package report

import inventory "example.com/inventory.git"

func Total() (n int) {
	for _, item := range inventory.Stock() {
		n += item.Qty
	}
	return n
}
"#,
    ),
    (
        "report_test.go",
        r#"package report

import "testing"

func TestTotal(t *testing.T) {
	if Total() != 5 {
		t.Fail()
	}
}
"#,
    ),
    (
        "cmd/report/main.go",
        r#"package main

import "example.com/report"

func main() { println(report.Total()) }
"#,
    ),
];

/// Makes [`CONSUMER`] use only what stays.
const INDIFFERENT: &str = r#"package report

import inventory "example.com/inventory.git"

func Total() int { return len(inventory.Stock()) + 3 }
"#;

/// Whether there is a Go to test with. Nothing that these tests start downloads anything,
/// unless they say from where.
fn has_go() -> bool {
    static OFFLINE: Once = Once::new();
    OFFLINE.call_once(|| std::env::set_var("GOPROXY", "off"));
    if std::env::var_os("MAS_TEST_WITHOUT_GO").is_some() {
        return false;
    }
    let version = std::process::Command::new("go").arg("version").output();
    assert!(
        version.is_ok_and(|v| v.status.success()),
        "these tests need Go; set MAS_TEST_WITHOUT_GO to do without them"
    );
    true
}

/// Two realms in Go: `a` of alice, which provides, and `b` of bob, which consumes.
struct GoSetup {
    s: Setup,
    /// The provider's repository, its commit before the change and the one with both versions.
    provider: PathBuf,
    old: CommitId,
    expanded: CommitId,
}

impl GoSetup {
    async fn new(consumer: &[(&str, &str)]) -> Self {
        let s = Setup::new().await;
        // Go takes a path that ends like this for the one of a repository.
        let provider = s.dir.path().join("go/inventory.git");
        let old = declare(&s, ("a", "alice"), &provider, PROVIDER).await;
        git_ok(&provider, &["tag", "v1.0.0"]);
        declare(&s, ("b", "bob"), &s.dir.path().join("go/report"), consumer).await;
        let expanded = expand(s.dir.path(), &provider);
        GoSetup {
            s,
            provider,
            old,
            expanded,
        }
    }

    /// The task to adapt the consumer to the provider's new version.
    async fn out_task(&self) -> Task {
        let task = Task {
            fixture: Some(FixtureRef {
                realm: "a".into(),
                commit: self.expanded.to_string(),
            }),
            ..self.s.task("b", OpenTo::Owner)
        };
        self.s.out(&task).await;
        task
    }

    async fn work(&self, config: WorkerConfig) -> Outcome {
        let person = config.person.clone();
        let worker = self.s.worker_with(&person, config);
        worker.work_one(NOW, &token()).await.unwrap()
    }

    /// What the patch that is on offer changes.
    async fn touched(&self) -> Vec<String> {
        let mut patches = self.s.all::<Patch>().await;
        assert_eq!(patches.len(), 1);
        patches.remove(0).item.touched
    }
}

/// Makes a repository with these files and has the realm's owner say that it is the realm's.
async fn declare(
    s: &Setup,
    (realm, person): (&str, &str),
    repo: &Path,
    files: &[(&str, &str)],
) -> CommitId {
    let source = s.dir.path().join("source").join(realm);
    for (path, text) in files {
        let path = source.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let branch = BranchName::new("main").unwrap();
    let head = Git::new().init_bare_from_dir(&source, repo, &branch).await;
    let declared = Realm {
        repo_url: RepoUrl::new(repo.to_str().unwrap()).unwrap(),
        branch,
        framework: Framework::GoTest.name().into(),
        test_dir: RepoDir::new(".").unwrap(),
        ..s.world.realm(realm).unwrap().tuple.clone()
    };
    let step = Step::new()
        .take(Realm::template().realm(realm).into())
        .out(declared.to_tuple(DEFAULT_SPACE).unwrap());
    let owner = s.handle(&names::owner(person));
    owner.step(&step, NOW).await.unwrap().unwrap();
    head.unwrap()
}

/// Merges the provider's first patch.
fn expand(dir: &Path, repo: &Path) -> CommitId {
    let copy = tempfile::tempdir_in(dir).unwrap();
    let copy = copy.path();
    git_ok(copy, &["clone", "-q", repo.to_str().unwrap(), "."]);
    let edited = std::process::Command::new("/bin/sh")
        .args(["-ec", EXPAND])
        .current_dir(copy)
        .status();
    assert!(edited.unwrap().success());
    git_ok(copy, &["add", "-A"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@t.invalid"];
    git_ok(
        copy,
        &[&who[..], &["commit", "-q", "-m", "expand"]].concat(),
    );
    git_ok(copy, &["push", "-q", "origin", "HEAD"]);
    CommitId::new(git_ok(copy, &["rev-parse", "HEAD"]).trim()).unwrap()
}

/// An agent that runs a script, which finds what it was told in `$PROMPT`. That is returned as
/// well.
fn agent(script: &str, env: &[(&'static str, String)]) -> (MockHarness, Arc<Mutex<String>>) {
    let prompt = Arc::new(Mutex::new(String::new()));
    let (script, env) = (script.to_owned(), env.to_vec());
    let harness = MockHarness::from_fn({
        let prompt = prompt.clone();
        move |brief, workspace| {
            let told = brief.render_prompt();
            let done = std::process::Command::new("/bin/sh")
                .args(["-ec", &script])
                .envs(env.iter().map(|(n, v)| (n, v)))
                .env("PROMPT", &told)
                .current_dir(workspace)
                .output()
                .unwrap();
            *prompt.lock().unwrap() = told;
            if done.status.success() {
                return Vec::new();
            }
            let mut said = done.stdout;
            said.extend(done.stderr);
            let error = String::from_utf8_lossy(&said).into_owned();
            vec![HarnessEvent::Failed { error }]
        }
    });
    (harness, prompt)
}

fn assert_patched(outcome: &Outcome) {
    assert!(matches!(outcome, Outcome::Patched { .. }), "{outcome}");
}

fn assert_told(prompt: &Mutex<String>, texts: &[&str]) {
    let prompt = prompt.lock().unwrap();
    for text in texts {
        assert!(prompt.contains(text), "{text:?} is not in {prompt}");
    }
}

/// The program sees what the compiler does: that a field is gone. What the agent and the go
/// command have left lying around does not get into the patch.
#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_adapts_by_the_program_it_is_given() {
    if !has_go() {
        return;
    }
    let g = GoSetup::new(CONSUMER).await;
    g.out_task().await;
    let script = "
        if ../check/run > ../said; then exit 1; fi
        grep -q 'MAS_OLD_PATH=on' ../said; grep -q 'MAS_OLD_PATH=off' ../said
        grep -q 'item.Qty undefined' ../said; grep -q 'some tests failed' ../said
        sed -i s/Qty/Quantity/ report.go
        (cd cmd; ../../check/run) > ../said || { cat ../said; exit 1; }
        grep -q 'all passed' ../said
        go work init . ../fixture
        go build ./cmd/report; test -x report
        go test -coverprofile=cover.out . > /dev/null; test -s cover.out
        echo mine > notes.out";
    let (harness, prompt) = agent(script, &[]);
    assert_patched(&g.work(g.s.config("bob", harness)).await);
    assert_eq!(g.touched().await, ["notes.out", "report.go"]);
    assert_told(
        &prompt,
        &[
            "- To test your change, run `../check/run`.",
            "- The provider has example.com/inventory.git, which go.mod requires.",
            "neither a `replace` nor a go.work",
            &format!("`go get example.com/inventory.git@{}`.", g.expanded),
            "So does the build tag mas_old_path_off",
        ],
    );
    assert!(!prompt.lock().unwrap().contains("check.py"));
}

/// The command in the brief does what the brief says if Go can reach the provider.
#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_can_raise_the_version_of_its_provider() {
    if !has_go() {
        return;
    }
    let g = GoSetup::new(CONSUMER).await;
    g.out_task().await;
    let repos = g.provider.parent().unwrap().display();
    let cache = g.s.dir.path().join("modules").display().to_string();
    let env = [
        ("GOMODCACHE", cache),
        ("GOPROXY", "direct".into()),
        ("GOPRIVATE", "example.com/*".into()),
        ("GIT_CONFIG_COUNT", "1".into()),
        ("GIT_CONFIG_KEY_0", format!("url.file://{repos}/.insteadOf")),
        ("GIT_CONFIG_VALUE_0", "https://example.com/".into()),
        // Nothing else is to be reached.
        ("HTTPS_PROXY", "http://127.0.0.1:1".into()),
    ];
    let script = r#"
        trap 'go clean -modcache' EXIT
        sed -i s/Qty/Quantity/ report.go
        if go build ./...; then exit 1; fi
        $(echo "$PROMPT" | sed -n 's/.*`\(go get [^`]*\)`.*/\1/p')
        go build ./...
        ../check/run"#;
    let (harness, _) = agent(script, &env);
    assert_patched(&g.work(g.s.config("bob", harness)).await);
    assert_eq!(g.touched().await, ["go.mod", "go.sum", "report.go"]);
    let patch = &g.s.all::<Patch>().await[0];
    let diff = g.s.blobs().get(&patch.diff).await.unwrap();
    let version = format!("-{}\n", &g.expanded.as_str()[..12]);
    assert!(String::from_utf8(diff).unwrap().contains(&version));
}

/// A provider is its own, and has nothing to require of itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_has_both_and_can_leave_the_old_out() {
    if !has_go() {
        return;
    }
    let g = GoSetup::new(CONSUMER).await;
    let main = ["update-ref", "refs/heads/main", g.old.as_str()];
    git_ok(&g.provider, &main);
    let task = Task {
        role: TaskRole::Expand,
        obligation: None,
        fixture: None,
        ..g.s.task("a", OpenTo::Owner)
    };
    g.s.out(&task).await;
    let script = format!(
        "{EXPAND}
        ../check/run > ../said || {{ cat ../said; exit 1; }}
        grep -q 'MAS_OLD_PATH=on' ../said
        if grep -q 'MAS_OLD_PATH=off' ../said; then exit 1; fi
        ../check/run off > ../said || {{ cat ../said; exit 1; }}
        grep -q 'MAS_OLD_PATH=off' ../said
        # Only then is this file compiled.
        echo 'var _ = Item{{}}.Qty' >> item_new.go
        ../check/run > ../said
        if ../check/run off > ../said; then exit 1; fi
        sed -i '$d' item_new.go"
    );
    let (harness, prompt) = agent(&script, &[]);
    assert_patched(&g.work(g.s.config("alice", harness)).await);
    assert_eq!(g.touched().await, ["item.go", "item_new.go", "item_old.go"]);
    assert_told(
        &prompt,
        &[
            "`../check/run off` without",
            "`//go:build !mas_old_path_off`",
        ],
    );
    assert!(!prompt.lock().unwrap().contains("go get"));
}

/// What the worker finds out by itself when an agent has changed nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_consumer_with_nothing_to_adapt_costs_one_run() {
    if !has_go() {
        return;
    }
    let mut indifferent = CONSUMER.to_vec();
    indifferent[1].1 = INDIFFERENT;
    let mut untested = indifferent.clone();
    untested.retain(|(path, _)| *path != "report_test.go");
    let done = "there is nothing to adapt, the tests pass already";
    let unknown = "no test shows whether there is anything to adapt";
    for (files, why, problems) in [
        (CONSUMER, "the agent changed nothing", 0),
        (&indifferent, done, 1),
        (&untested, unknown, 1),
    ] {
        let g = GoSetup::new(files).await;
        let task = g.out_task().await;
        let (harness, _) = agent("", &[]);
        let expected = Outcome::Failed {
            task: task.key(),
            reason: why.into(),
        };
        assert_eq!(g.work(g.s.config("bob", harness)).await, expected);
        assert_eq!(g.s.all::<Problem>().await.len(), problems);
        assert_eq!(g.s.release_reasons().await.len(), problems);
        assert_eq!(g.s.fail_reasons().await.len(), 1 - problems);
        assert_eq!(g.s.all::<Usage>().await.len(), 1);
        assert!(g.s.runs("bob").is_empty());
    }
}

fn write_program(path: &Path, script: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(path, mode).unwrap();
}

/// No agent is paid for work that it cannot test. Somebody else can take the task, or the same
/// person on another machine.
#[tokio::test(flavor = "multi_thread")]
async fn without_go_the_task_is_given_back_and_the_reason_told() {
    let g = GoSetup::new(CONSUMER).await;
    g.out_task().await;
    let old = g.s.dir.path().join("old-go");
    write_program(&old, "echo '{\"GOVERSION\": \"go1.20\"}'");
    for (go, why) in [
        (Path::new("/nonexistent/go"), "No such file"),
        (&old, "is go1.20, but the tests need Go 1."),
    ] {
        let (harness, prompt) = agent("exit 1", &[]);
        let config = WorkerConfig {
            go: go.into(),
            ..g.s.config("bob", harness)
        };
        let worker = g.s.worker_with("bob", config);
        let outcome = worker.work_one(NOW, &token()).await.unwrap();
        let Outcome::Failed { reason, .. } = outcome else {
            panic!("{outcome}")
        };
        for text in [COULD_NOT_WORK, "cannot be run on this machine", why] {
            assert!(reason.contains(text), "{reason}");
        }
        assert_eq!(g.s.release_reasons().await.last(), Some(&reason));
        assert!(prompt.lock().unwrap().is_empty(), "the agent ran");
        // It does not ask again at once.
        assert_eq!(worker.work_one(NOW, &token()).await.unwrap(), Outcome::Idle);
    }
    assert!(g.s.fail_reasons().await.is_empty());
    assert!(g.s.all::<Usage>().await.is_empty());

    // An agent that runs no programs has no use for Go, but has to know about go.mod.
    let (harness, prompt) = agent("sed -i s/Qty/Quantity/ report.go", &[]);
    let config = WorkerConfig {
        go: "/nonexistent/go".into(),
        harness: Arc::new(Blind(harness)),
        ..g.s.config("bob", command(Path::new("/nonexistent")))
    };
    assert_patched(&g.work(config).await);
    assert_told(&prompt, &["which go.mod requires"]);
    assert!(!prompt.lock().unwrap().contains("check/run"));
}

/// The first time, it can take minutes.
#[tokio::test(flavor = "multi_thread")]
async fn building_the_program_ends_with_the_time_and_the_worker() {
    let g = GoSetup::new(CONSUMER).await;
    g.out_task().await;
    let (go, begun) = (g.s.dir.path().join("slow-go"), g.s.dir.path().join("begun"));
    let script = format!(
        "case $1 in
         env) echo '{{\"GOVERSION\": \"go1.99\"}}' ;;
         build) touch '{}'; exec sleep 60 ;;
         esac",
        begun.display()
    );
    write_program(&go, &script);
    let config = |max_wall_clock| WorkerConfig {
        go: go.clone(),
        max_wall_clock,
        ..g.s.config("bob", agent("exit 1", &[]).0)
    };
    let start = Instant::now();
    let outcome = g.work(config(Duration::from_secs(1))).await;
    assert!(
        matches!(&outcome, Outcome::Failed { reason, .. } if reason.contains("took too long")),
        "{outcome}"
    );

    std::fs::remove_file(&begun).unwrap();
    let worker = g.s.worker_with("bob", config(Duration::from_secs(60)));
    let cancel = token();
    let (outcome, ()) = tokio::join!(worker.work_one(NOW, &cancel), async {
        until("the build", || begun.exists()).await;
        cancel.cancel();
    });
    let outcome = outcome.unwrap();
    assert!(
        matches!(outcome, Outcome::Cancelled { task: Some(_) }),
        "{outcome}"
    );
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(g.s.release_reasons().await.len(), 2);
    assert!(g.s.fail_reasons().await.is_empty());
    assert!(g.s.runs("bob").is_empty());
}
