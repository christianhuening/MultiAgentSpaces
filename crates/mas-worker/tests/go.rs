//! The worker in realms whose repositories are in Go.

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use common::*;
use mas_core::{OutOpts, Space, Step};
use mas_demo::names;
use mas_harness::{HarnessEvent, MockHarness};
use mas_trust::{FixtureRef, TaskRole};
use mas_vocab::kinds::{GoSettings, IssueState, OpenTo, Patch, Problem, Realm, Task, Usage};
use mas_vocab::{
    BranchName, BuildTag, CommitId, Framework, Git, Kind, PackagePattern, RepoDir, RepoUrl,
    TestsUseWhatIsGone, DEFAULT_SPACE,
};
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

/// Uses the field that is to go, which [`INDIFFERENT`] does not.
const TEST_OF_THE_OLD: &str = r#"package report

import (
	"testing"

	inventory "example.com/inventory.git"
)

func TestTotal(t *testing.T) {
	if (inventory.Item{Qty: 5}).Qty != Total() {
		t.Fail()
	}
}
"#;

/// Listens on a socket in its own directory, and adds which that is to the file `$NOTED`.
const SERVING_TEST: &str = r#"package serves

import (
	"net"
	"os"
	"path/filepath"
	"testing"
)

func TestServesOnASocket(t *testing.T) {
	path := filepath.Join(t.TempDir(), "server.sock")
	file, err := os.OpenFile(os.Getenv("NOTED"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	file.WriteString(path + "\n")
	file.Close()
	l, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	l.Close()
}
"#;

/// Notes what a test sees of the environment, in the file `$NOTED`.
const NOTING_TEST: &str = r#"package report

import (
	"os"
	"testing"
)

func TestEnvironment(t *testing.T) {
	file, err := os.OpenFile(os.Getenv("NOTED"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	for _, variable := range os.Environ() {
		file.WriteString(variable + "\n")
	}
	file.Close()
}
"#;

/// What a person has set, whom tests should not get at.
const PERSONS_OWN: &str = "/home/somebody/.kube/config";

/// Whether there is a Go to test with. Nothing that these tests start downloads anything,
/// unless they say from where.
fn has_go() -> bool {
    static PREPARED: Once = Once::new();
    PREPARED.call_once(|| {
        std::env::set_var("GOPROXY", "off");
        std::env::set_var("KUBECONFIG", PERSONS_OWN);
        std::env::set_var("CLUSTER_OF_SOMEBODY", PERSONS_OWN);
    });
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
        Self::with(consumer, GoSettings::default()).await
    }

    async fn with(consumer: &[(&str, &str)], go: GoSettings) -> Self {
        let s = Setup::new().await;
        // Go takes a path that ends like this for the one of a repository.
        let provider = s.dir.path().join("go/inventory.git");
        let none = GoSettings::default();
        let old = declare(&s, ("a", "alice"), &provider, PROVIDER, none).await;
        git_ok(&provider, &["tag", "v1.0.0"]);
        let repo = s.dir.path().join("go/report");
        declare(&s, ("b", "bob"), &repo, consumer, go).await;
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
    go: GoSettings,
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
        go,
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
                .envs(&brief.env)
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

/// A consumer that has its provider's code in `vendor`, as nobody gives it a checkout: work for a
/// ticket is not about the provider.
#[tokio::test(flavor = "multi_thread")]
async fn tests_and_code_for_a_ticket_need_no_provider() {
    if !has_go() {
        return;
    }
    let vendored = [
        ("vendor/example.com/inventory.git/item.go", PROVIDER[1].1),
        (
            "vendor/modules.txt",
            "# example.com/inventory.git v1.0.0\n## explicit; go 1.24\nexample.com/inventory.git\n",
        ),
    ];
    let g = GoSetup::new(&[CONSUMER, &vendored].concat()).await;
    g.s.out(&ticket_task("b", "1", TaskRole::Test, None)).await;
    let script = "
        test ! -e ../fixture
        ../check/run > ../said || { cat ../said; exit 1; }
        cat > count_test.go <<'END'
package report

import \"testing\"

func TestCount(t *testing.T) {
	if Count() != 2 {
		t.Fail()
	}
}
END
        if ../check/run > ../said; then exit 1; fi
        grep -q 'undefined: Count' ../said; grep -q 'some tests failed' ../said
        grep -q 'FAILED example.com/report.TestCount' ../said";
    let (harness, prompt) = agent(script, &[]);
    assert_patched(&g.work(g.s.config("bob", harness)).await);
    assert_eq!(g.touched().await, ["count_test.go"]);
    assert_told(
        &prompt,
        &[
            "which are those that match `**/*_test.go` or `**/testdata/**`",
            "- To test your change, run `../check/run`.",
        ],
    );
    for other in ["MAS_OLD_PATH", "mas_old_path_off", "MAS_FIXTURE_DIR"] {
        assert!(!prompt.lock().unwrap().contains(other), "{other}");
    }

    let tests = g.s.all::<Patch>().await.remove(0);
    let with_tests = g.s.publish_tests(&tests).await;
    let code = ticket_task("b", "1", TaskRole::Code, Some(with_tests));
    g.s.out(&code).await;
    let script = "
        if ../check/run > ../said; then exit 1; fi
        cat > count.go <<'END'
package report

import inventory \"example.com/inventory.git\"

func Count() int { return len(inventory.Stock()) }
END
        ../check/run > ../said || { cat ../said; exit 1; }
        grep -q 'all passed' ../said";
    let (harness, _) = agent(script, &[]);
    assert_patched(&g.work(g.s.config("bob", harness)).await);
    let mut patches = g.s.all::<Patch>().await;
    patches.retain(|p| p.role == TaskRole::Code);
    assert_eq!(patches[0].touched, ["count.go"]);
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
        grep -q \"\\\"base\\\": \\\"$(git rev-parse HEAD)\\\"\" ../check/settings.json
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
    // Whoever misses one of them can find out where it is.
    assert_eq!(
        g.s.all::<Patch>().await[0].summary,
        "Left out of the patch: cover.out (a record of what tests cover), go.work (it leads out \
         of the repository), report (a program built by Go)."
    );
    assert_told(
        &prompt,
        &[
            "- To test your change, run `../check/run`.",
            "- The provider has example.com/inventory.git, which go.mod requires.",
            "neither a `replace` nor a go.work",
            &format!(
                "run `go get example.com/inventory.git@{}`, then `go mod tidy`.",
                g.expanded
            ),
            "as if that had been taken out of the provider's code",
            "neither MAS_OLD_PATH nor a build tag that you find in its files belongs into",
        ],
    );
    let prompt = prompt.lock().unwrap();
    assert!(!prompt.contains("check.py") && !prompt.contains("mas_old_path_off"));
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
        echo "$PROMPT" | grep 'run `go get' | grep -o '`go [^`]*`' | tr -d '`' > ../todo
        test "$(wc -l < ../todo)" = 2
        sh -ex ../todo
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

/// No patch may change tests, so an agent can do nothing about those that use the old. The owner
/// hears of it at once, and nobody's agent is paid for it again.
#[tokio::test(flavor = "multi_thread")]
async fn tests_that_use_what_is_to_go_are_for_their_owner() {
    if !has_go() {
        return;
    }
    let mut consumer = CONSUMER.to_vec();
    consumer[1].1 = INDIFFERENT;
    consumer[2].1 = TEST_OF_THE_OLD;
    let g = GoSetup::new(&consumer).await;
    let task = g.out_task().await;
    // What an agent leaves behind says nothing: only it could have written it.
    let script = "echo nonsense > ../check/uses-gone";
    let work = || g.work(g.s.config("bob", agent(script, &[]).0));
    let uses = TestsUseWhatIsGone {
        contract: &task.contract,
        realm: "b",
        owner: Some("bob"),
        branch: "main",
        provider: "a",
        provider_commit: g.expanded.as_str(),
        only_tests: true,
    };
    let expected = Outcome::Failed {
        task: task.key(),
        reason: uses.reason(),
    };
    assert_eq!(work().await, expected);
    assert_eq!(g.s.release_reasons().await, [uses.reason()]);
    assert!(g.s.fail_reasons().await.is_empty());
    assert_eq!(g.s.all::<Usage>().await.len(), 1);
    assert!(g.s.runs("bob").is_empty());
    let mut problems = g.s.all::<Problem>().await;
    assert_eq!(problems.len(), 1);
    let problem = problems.remove(0);
    let key = Problem::tests_use_what_is_gone(&task.contract, "b", &task.target);
    assert_eq!((&problem.key, problem.state), (&key, IssueState::Open));
    let (text, lines) = problem.text.split_once("\n\n").unwrap();
    assert_eq!(text, format!("{} The compiler says:", uses.text()));
    let complaint =
        "report_test.go:10:21: unknown field Qty in struct literal of type inventory.Item";
    assert!(lines.contains(complaint), "{lines}");

    // Until he closes it. The next round would be about the same tests.
    assert_eq!(work().await, Outcome::Idle);
    let bob = g.s.handle(&names::owner("bob"));
    let close = Step::new().take(problem.this());
    bob.step(&close, NOW).await.unwrap().unwrap();
    assert_eq!(work().await, expected);
}

/// The merge actor has seen what a runner has signed. It says the same in the same words, and that
/// keeps everybody's agents off, unlike what a stranger says.
#[tokio::test(flavor = "multi_thread")]
async fn the_merge_actors_word_holds_a_task_back() {
    let g = GoSetup::new(CONSUMER).await;
    let task = g.out_task().await;
    let config = || WorkerConfig {
        go: "/nonexistent/go".into(),
        verifier: Some(g.s.world.verifier().clone()),
        ..g.s.config("bob", agent("exit 1", &[]).0)
    };
    for key in [
        Problem::nothing_to_adapt(&task),
        Problem::tests_use_what_is_gone(&task.contract, "b", &task.target),
    ] {
        for (who, counts) in [("a", false), ("b", true)] {
            let problem = Problem {
                key: key.clone(),
                state: IssueState::Open,
                text: "see to it".into(),
            };
            let actor = g.s.handle(&names::merge_actor(who));
            let tuple = problem.to_tuple(DEFAULT_SPACE).unwrap();
            let id = actor.out(tuple, OutOpts::new()).await.unwrap().tuple.id();
            let outcome = g.work(config()).await;
            assert_eq!(outcome == Outcome::Idle, counts, "{who}: {outcome}");
            let mut problems = g.s.all::<Problem>().await;
            problems.retain(|p| p.id() == id);
            let close = Step::new().take(problems[0].this());
            actor.step(&close, NOW).await.unwrap().unwrap();
        }
    }
}

/// The system allows a path of 107 characters for a socket, and tests often have one in a
/// directory of their own. Those are as good as where a plain `go test` makes them, for the agent
/// and for the worker in its place.
#[tokio::test(flavor = "multi_thread")]
async fn tests_can_listen_on_a_socket_in_their_directory() {
    if !has_go() {
        return;
    }
    let mut consumer = CONSUMER.to_vec();
    consumer[1].1 = INDIFFERENT;
    consumer.push(("serves/a_test.go", SERVING_TEST));
    let g = GoSetup::new(&consumer).await;
    g.out_task().await;
    let noted = g.s.dir.path().join("noted");
    for script in [
        "",
        "../check/run > ../said || { cat ../said; exit 1; }; echo x > notes.txt",
    ] {
        // As long as that of an actor. With its name, `mas` would take it for rubbish.
        let root = tempfile::Builder::new()
            .prefix("mas-tests-worker-")
            .tempdir()
            .unwrap();
        let config = WorkerConfig {
            workspace_root: root.path().to_owned(),
            test_env: [("NOTED".to_owned(), noted.to_str().unwrap().to_owned())].into(),
            ..g.s.config("bob", agent(script, &[]).0)
        };
        let outcome = g.work(config).await;
        match (&outcome, script) {
            (Outcome::Failed { reason, .. }, "") => {
                assert_eq!(reason, "there is nothing to adapt, the tests pass already");
                let bob = g.s.handle(&names::owner("bob"));
                let close = Step::new().take(g.s.all::<Problem>().await[0].this());
                bob.step(&close, NOW).await.unwrap().unwrap();
            }
            _ => assert_patched(&outcome),
        }
        let paths = std::fs::read_to_string(&noted).unwrap();
        std::fs::remove_file(&noted).unwrap();
        for path in paths.lines() {
            let (dir, _) = path.split_once("/TestServesOnASocket").unwrap();
            let usual = std::env::temp_dir().as_os_str().len();
            assert!(dir.len() <= usual + 40, "{path}");
            assert!(!Path::new(dir).exists(), "{path}");
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}

/// A repository that takes long can be tested by its agent if it can by a runner.
#[tokio::test(flavor = "multi_thread")]
async fn the_person_says_how_long_tests_may_take() {
    if !has_go() {
        return;
    }
    let slow = "package report\n\nimport (\n\t\"testing\"\n\t\"time\"\n)\n\n\
        func TestSlow(t *testing.T) { time.Sleep(time.Minute) }\n";
    let consumer = [CONSUMER, &[("slow_test.go", slow)]].concat();
    let seconds = |n: u64| Duration::from_secs(n);
    // Never more than there is.
    for (run_timeout, max_wall_clock, limit) in [
        (None, seconds(3600), "300"),
        (Some(seconds(900)), seconds(3600), "900"),
        (Some(seconds(900)), seconds(100), "[89][0-9]"),
        (Some(seconds(2)), seconds(3600), "2"),
    ] {
        let g = GoSetup::new(&consumer).await;
        g.out_task().await;
        let is_short = limit == "2";
        let run = "if ../check/run on > ../said; then exit 1; fi; cat ../said
            grep -q 'The limit of 2 s for each step is run_timeout in the table .worker.' ../said";
        let script = format!(
            "grep -x '  \"seconds\": {limit},' ../check/settings.json; echo {limit} > notes.txt
            {}",
            if is_short { run } else { "" }
        );
        let (harness, prompt) = agent(&script, &[]);
        let mut config = WorkerConfig {
            max_wall_clock,
            ..g.s.config("bob", harness)
        };
        if let Some(run_timeout) = run_timeout {
            config.run_timeout = run_timeout;
        }
        assert_patched(&g.work(config).await);
        // It must not give up before that.
        let told = format!("A step is cut off after {limit} s, not before.");
        assert!(limit.contains('[') || prompt.lock().unwrap().contains(&told));
    }
}

/// Tests of controllers work on whatever cluster they find. The worker runs them by itself after
/// an agent that has changed nothing, and an agent does so all the time.
#[tokio::test(flavor = "multi_thread")]
async fn tests_get_nothing_of_the_persons_environment() {
    if !has_go() {
        return;
    }
    let mut consumer = [CONSUMER, &[("noting_test.go", NOTING_TEST)]].concat();
    // Compiles without the old behaviour, too.
    consumer[1].1 = INDIFFERENT;
    for script in ["", "../check/run > ../said || true; echo x > notes.txt"] {
        let g = GoSetup::new(&consumer).await;
        g.out_task().await;
        let noted = g.s.dir.path().join("noted");
        let env = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let config = WorkerConfig {
            test_env: [
                env("NOTED", noted.to_str().unwrap()),
                env("KUBEBUILDER_ASSETS", "/opt/assets"),
            ]
            .into(),
            ..g.s.config("bob", agent(script, &[]).0)
        };
        let outcome = g.work(config).await;
        assert_eq!(
            matches!(outcome, Outcome::Patched { .. }),
            !script.is_empty()
        );

        let noted = std::fs::read_to_string(&noted).unwrap();
        // What the worker wants to know is only what they do without the old behaviour.
        let with_the_old = usize::from(!script.is_empty());
        let count = |line: &str| noted.lines().filter(|l| *l == line).count();
        assert_eq!(count("MAS_OLD_PATH=on"), with_the_old, "{noted}");
        assert_eq!(count("MAS_OLD_PATH=off"), 1);
        assert_eq!(count("KUBEBUILDER_ASSETS=/opt/assets"), 1 + with_the_old);
        let home = noted.lines().find_map(|l| l.strip_prefix("HOME=")).unwrap();
        let runs = std::fs::canonicalize(g.s.dir.path().join("runs/bob")).unwrap();
        assert!(Path::new(home).starts_with(runs), "{home}");
        assert!(!noted.contains(PERSONS_OWN) && !noted.contains("KUBECONFIG"));
    }
}

/// The program builds like the runner will, and leaves out the tests that it leaves out.
#[tokio::test(flavor = "multi_thread")]
async fn the_settings_of_the_realm_are_those_of_the_program() {
    if !has_go() {
        return;
    }
    let failing = "import \"testing\"\n\nfunc TestIt(t *testing.T) { t.Fail() }\n";
    let special = format!("//go:build special\n\npackage report\n\n{failing}");
    let e2e = format!("package e2e\n\n{failing}");
    let consumer = [
        CONSUMER,
        &[("special_test.go", &*special), ("e2e/it_test.go", &*e2e)],
    ]
    .concat();
    let settings = GoSettings {
        build_tags: vec![BuildTag::new("special").unwrap()],
        skip_packages: vec![PackagePattern::new("./e2e/...").unwrap()],
    };
    let g = GoSetup::with(&consumer, settings).await;
    g.out_task().await;
    let script = "
        if ../check/run on > ../said; then exit 1; fi
        cat ../said
        grep -q 'FAILED example.com/report.TestIt' ../said
        if grep -q 'report/e2e.TestIt' ../said; then exit 1; fi
        echo x > notes.txt";
    let (harness, prompt) = agent(script, &[]);
    assert_patched(&g.work(g.s.config("bob", harness)).await);
    assert_told(&prompt, &["`-tags=special`", "match `./e2e/...` are"]);
}

/// Such as the tools that a Makefile installs in bin/. They would not be in the patch in any
/// case.
#[tokio::test(flavor = "multi_thread")]
async fn what_git_ignores_is_not_worth_a_word() {
    if !has_go() {
        return;
    }
    let consumer = [CONSUMER, &[(".gitignore", "/bin/\n")]].concat();
    let g = GoSetup::new(&consumer).await;
    g.out_task().await;
    let cover = "printf 'mode: set\nexample.com/x/y.go:3.24,5.2 1 0\n'";
    let script = format!(
        "mkdir bin sub; {cover} > bin/a; {cover} > sub/b; echo x > notes.txt; echo '*' > .git/info/exclude"
    );
    assert_patched(&g.work(g.s.config("bob", agent(&script, &[]).0)).await);
    assert_eq!(g.touched().await, ["notes.txt"]);
    let summary = &g.s.all::<Patch>().await[0].summary;
    assert_eq!(
        summary,
        "Left out of the patch: sub/b (a record of what tests cover)."
    );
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
        (
            Path::new("/nonexistent/go"),
            "there is no program /nonexistent/go",
        ),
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
