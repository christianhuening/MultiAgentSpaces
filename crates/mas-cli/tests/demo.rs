//! `mas demo` as a user runs it, with both of its stories. What it says is hardly looked at, but
//! what it leaves behind.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mas_cli::evidence::{self, Bundle};
use mas_cli::world::WorldDir;
use mas_cli::{ledger, Participant};
use mas_client::Client;
use mas_core::{EventKind, Space, Template};
use mas_demo::{names, Language, CONTRACT};
use mas_server::ServerConfig;
use mas_trust::{Phase, TaskRole};
use mas_vocab::kinds::{
    Evidence, FollowUp, FollowUpState, Job, JobState, MergeRecord, Patch, Question, Rejection,
    Task, Ticket, TicketState,
};
use mas_vocab::{Kind, Typed};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;

fn mas() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mas"));
    command.env_remove("MAS_PROFILE").stdin(Stdio::null());
    command
}

fn fake_claude() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-claude.sh")
}

/// Whether tests that need Go are to be left out, which has to be asked for. Fails if there is
/// none otherwise.
fn without_go() -> bool {
    if std::env::var_os("MAS_TEST_WITHOUT_GO").is_some() {
        eprintln!("left out: MAS_TEST_WITHOUT_GO is set");
        return true;
    }
    let found = Command::new("go").arg("version").output();
    assert!(
        found.is_ok_and(|o| o.status.success()),
        "there is no go command. These tests need Go; set MAS_TEST_WITHOUT_GO to leave them out"
    );
    false
}

/// A text as if its lines were not broken.
fn unwrapped(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Processes that have `dir` in their command line.
fn processes(dir: &Path) -> Vec<String> {
    let out = Command::new("ps").args(["-axww", "-o", "args="]).output();
    let out = String::from_utf8_lossy(&out.unwrap().stdout).into_owned();
    let dir = dir.to_str().unwrap();
    let lines = out.lines().filter(|l| l.contains(dir));
    lines.map(str::to_owned).collect()
}

fn no_processes(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = processes(dir);
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "still running: {left:#?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn succeeded(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Everything that must stay with its owner: tokens and private keys.
fn secrets(world: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(world.join("profiles")).unwrap() {
        let p = Participant::load(&entry.unwrap().path()).unwrap();
        found.push(p.profile.token.reveal().to_owned());
    }
    for entry in std::fs::read_dir(world.join("keys")).unwrap() {
        let path = entry.unwrap().path();
        if path.ends_with("root.pub.json") {
            continue;
        }
        let key: BTreeMap<String, serde_json::Value> =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let public = key["public"].as_str().unwrap();
        let private = key.iter().filter(|(name, _)| *name != "key_id");
        let private: Vec<_> = private.filter_map(|(_, v)| v.as_str()).collect();
        assert!(private.len() > 1);
        found.extend(
            private
                .into_iter()
                .filter(|v| *v != public)
                .map(str::to_owned),
        );
    }
    assert!(found.len() > 20 && found.iter().all(|s| s.len() >= 32));
    found
}

/// The same for a group that was set up with "mas init".
fn secrets_of_setup(setup: &Path) -> Vec<String> {
    let (mut found, mut dirs) = (Vec::new(), vec![setup.to_owned()]);
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let text = std::fs::read(&path).unwrap();
            let text = String::from_utf8_lossy(&text);
            let toml = text.parse::<toml::Table>().unwrap_or_default();
            let json = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
            let token = toml.get("token").and_then(|t| t.as_str());
            let secret = json.get("secret").and_then(|s| s.as_str());
            found.extend(token.into_iter().chain(secret).map(str::to_owned));
        }
    }
    // A token for everybody, and a key for everybody who signs and for the root.
    assert_eq!(found.len(), 11 + 9);
    assert!(found.iter().all(|s| s.len() >= 32));
    found
}

/// No secret is in what the demo has said, in the log of the space, in the logs of the processes or
/// in one of these files.
async fn nothing_has_leaked(
    dir: &Path,
    output: &Output,
    space: &Client,
    files: &[&str],
    secrets: &[String],
) {
    let mut public = vec![
        ("stdout".to_owned(), output.stdout.clone()),
        ("stderr".to_owned(), output.stderr.clone()),
        (
            "log".to_owned(),
            serde_json::to_vec(&space.log(0, 100_000).await.unwrap()).unwrap(),
        ),
    ];
    for file in files {
        public.push(((*file).into(), std::fs::read(dir.join(file)).unwrap()));
    }
    for entry in std::fs::read_dir(dir.join("logs")).unwrap() {
        let path = entry.unwrap().path();
        public.push((path.display().to_string(), std::fs::read(path).unwrap()));
    }
    for secret in secrets {
        for (place, text) in &public {
            let text = String::from_utf8_lossy(text);
            assert!(!text.contains(secret), "a secret in {place}");
        }
    }
}

/// Opens the space the demo has left and checks how the story ended.
async fn check_outcome(dir: &Path, output: &Output, provider: &str) {
    let (_, replay) = mas_kernel::check_database(dir.join("hub/space.sqlite")).unwrap();
    assert!(replay.is_ok(), "{:?}", replay.differences);

    let world = WorldDir::open(dir).unwrap();
    let config = ServerConfig::load(world.server_config()).unwrap();
    let server = mas_server::serve(config).await.unwrap();
    let admin = world.participant(names::ADMIN).unwrap();
    let space = admin.space();
    let events = |kind: &'static str| async move {
        let template = Template::new("dev", kind);
        let batch = space.events(&template, 0, 10_000, Duration::ZERO).await;
        batch.unwrap().events
    };

    // Who merged what, and whose patch it was.
    let mut patches = BTreeMap::new();
    for event in events(Patch::KIND).await {
        let patch = Typed::<Patch>::try_from(event.tuple).unwrap();
        patches.insert(patch.id(), patch);
    }
    let mut merges = Vec::new();
    for event in events(MergeRecord::KIND).await {
        let record = Typed::<MergeRecord>::try_from(event.tuple).unwrap();
        let patch = &patches[&record.patch];
        merges.push((
            record.realm.clone(),
            record.role,
            patch.author.clone(),
            patch.round,
            record.candidate.clone(),
        ));
    }
    let mut short: Vec<_> = merges
        .iter()
        .map(|(realm, role, author, round, _)| (realm.as_str(), *role, author.as_str(), *round))
        .collect();
    short.sort();
    let mut expected = vec![
        ("a", TaskRole::Expand, "alice", 1),
        ("a", TaskRole::Contract, "alice", 1),
        ("b", TaskRole::Adapt, "bob", 1),
        ("c", TaskRole::Adapt, "carol", 2),
        ("d", TaskRole::Adapt, "alice", 1),
    ];
    expected.sort();
    assert_eq!(short, expected);
    let removal = merges.last().unwrap();
    assert_eq!(removal.1, TaskRole::Contract, "the removal comes last");

    // Bob's first worker was killed: the lease ran out, the second attempt succeeded.
    let of_bob = |kind| {
        move |e: &mas_core::Event| e.kind == kind && e.tuple.tuple.get_str("realm") == Some("b")
    };
    let tasks = events(Task::KIND).await;
    let claims = tasks.iter().filter(|e| of_bob(EventKind::Claimed)(e));
    let attempts: Vec<_> = claims.map(|e| e.tuple.envelope.attempt).collect();
    assert_eq!(attempts, [0, 1]);
    assert_eq!(
        tasks
            .iter()
            .filter(|e| of_bob(EventKind::Expired)(e))
            .count(),
        1
    );
    // The removal task is the flow rules' doing, after the question was answered.
    let removal_task = tasks
        .iter()
        .find(|e| e.tuple.tuple.get_str("role") == Some("contract"))
        .unwrap();
    assert_eq!(removal_task.tuple.envelope.author, names::FLOW);
    let answered = events(Question::KIND).await;
    let answered = answered
        .iter()
        .find(|e| e.tuple.tuple.get_str("state") == Some("closed"));
    assert!(answered.unwrap().rev < removal_task.rev);

    // Carol's first agent cheated.
    let rejections = events(Rejection::KIND).await;
    let rejections: Vec<_> = rejections
        .iter()
        .map(|e| ["realm", "reason"].map(|f| e.tuple.tuple.get_str(f).unwrap()))
        .collect();
    assert_eq!(rejections, [["c", "forbidden-path"]]);

    // The removal was verified against every consumer.
    let mut proven = Vec::new();
    for event in events(Evidence::KIND).await {
        let evidence = Typed::<Evidence>::try_from(event.tuple).unwrap();
        if evidence.request.phase == Phase::ProviderVerify {
            proven.push(evidence.request.realm.clone());
        }
    }
    proven.sort();
    assert_eq!(proven, ["b", "c", "d"]);

    // Alice paid for the work in dave's service; dave paid for nothing.
    let (usage, _) = ledger::ledger(space, "dev", None).await.unwrap();
    assert!(usage.iter().all(|u| u.person != "dave"));
    let in_d: Vec<_> = usage.iter().filter(|u| u.realm == "d").collect();
    assert_eq!(in_d.len(), 1);
    assert_eq!(
        (in_d[0].person.as_str(), in_d[0].provider.as_str()),
        ("alice", provider)
    );

    // The repositories have what the records say, and the old field is gone.
    for realm in ["a", "b", "c", "d"] {
        let last = merges.iter().rfind(|m| m.0 == realm).unwrap();
        assert_eq!(git(dir, realm, "rev-parse", "main"), last.4.as_str());
    }
    let language = world.world.language();
    let contract = format!("main:{}", language.contract_file());
    let contract = git(dir, "a", "show", &contract);
    let [old, new] = match language {
        Language::Python => ["\"qty\"", "\"quantity\""],
        Language::Go => ["qty:", "quantity:"],
    };
    assert!(contract.contains(new) && !contract.contains(old));

    // The exported evidence holds, and nobody else's root key will do.
    let bundle = Bundle::load(&dir.join("evidence.json")).unwrap();
    assert_eq!(bundle.contract, CONTRACT);
    let root = evidence::read_root_key(&world.root_key()).unwrap();
    let report = evidence::verify(&bundle, &root);
    assert!(report.verified, "{report}");
    assert_eq!(report.merges.len(), 5);

    // No secret has got anywhere.
    let files = [
        "evidence.json",
        "server.toml",
        "proposal.json",
        "world.json",
    ];
    nothing_has_leaked(dir, output, space, &files, &secrets(dir)).await;
    server.shutdown().await.unwrap();
}

fn git(world: &Path, realm: &str, command: &str, what: &str) -> String {
    git_in(&world.join(format!("repos/{realm}.git")), &[command, what])
}

fn git_in(repository: &Path, args: &[&str]) -> String {
    let mut git = Command::new("git");
    let output = git.arg("--git-dir").arg(repository).args(args);
    let output = output.output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Go's tests have to do without Python. What is found before the real one is asked where the real
/// one is, and no more. Returns a `PATH` for that, and the file that says what it was asked.
fn without_python(temp: &Path) -> (std::ffi::OsString, PathBuf) {
    let shadow = temp.join("bin");
    std::fs::create_dir(&shadow).unwrap();
    let (python, used) = (shadow.join("python3"), temp.join("used"));
    let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", used.display());
    std::fs::write(&python, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&python, mode).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path = std::iter::once(shadow).chain(std::env::split_paths(&path));
    (std::env::join_paths(path).unwrap(), used)
}

fn python_was_not_used(used: &Path) {
    let used = std::fs::read_to_string(used).unwrap_or_default();
    assert!(used.lines().all(|l| l.contains("sys.executable")), "{used}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_story_comes_true() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let output = mas()
        .args(["demo", "contract", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    succeeded(&output);
    assert_eq!(processes(&dir), Vec::<String>::new());
    check_outcome(&dir, &output, "mock").await;
}

/// The same with services in Go. What it needs Python for otherwise, it does with Go.
#[tokio::test(flavor = "multi_thread")]
async fn the_story_comes_true_in_go() {
    if without_go() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let (path, used) = without_python(temp.path());
    let mut demo = mas();
    demo.env("PATH", path);
    demo.args(["demo", "contract", "--language", "go", "--dir"])
        .arg(&dir);
    let output = demo.output().unwrap();
    succeeded(&output);
    assert_eq!(processes(&dir), Vec::<String>::new());
    python_was_not_used(&used);
    check_outcome(&dir, &output, "mock").await;

    let told = unwrapped(&output.stdout);
    for part in [
        "the spec of an item has displayName, qty, quantity; with the build tag mas_old_path_off \
         displayName, quantity.",
        // What the compiler says, and what the tests say.
        "b uses ItemSpec.Qty. Without the old field, and without the patch, it does not compile.",
        "stockreport/stockreport.go:15:22: item.Spec.Qty undefined",
        "c reads \"qty\" in the JSON. Without the old field, and without the patch, it still \
         compiles, but fails when it runs.",
        "item bolt has no number in spec.qty",
        "changed reordercheck/reordercheck_test.go.",
        // In the end.
        "the spec of an item has displayName, quantity b ",
        "uses ItemSpec.Quantity c ",
        "reads \"quantity\" in the JSON d ",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let to = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy(&path, &to);
        } else {
            std::fs::copy(&path, &to).unwrap();
        }
    }
}

/// What it says about the services is what their code does. No policy says anything about the
/// file that describes the contract, so an agent may leave wrong things in there.
#[test]
fn the_story_is_told_by_what_the_code_does() {
    let temp = tempfile::tempdir().unwrap();
    let fixtures = temp.path().join("fixtures");
    copy(&mas_demo::repo_fixtures_dir(), &fixtures);
    for agent in ["a-expand.sh", "a-contract.sh"] {
        let path = fixtures.join("agents").join(agent);
        let script = std::fs::read_to_string(&path).unwrap();
        let (code, description) = script.split_once("cat > contract/inventory.json").unwrap();
        assert!(description.trim_end().ends_with("JSON"));
        let other = r#"echo '{"fields": [{"name": "qty"}, {"name": "zebra"}]}'"#;
        let script = format!("{code}{other} > contract/inventory.json\n");
        std::fs::write(&path, script).unwrap();
    }
    let dir = temp.path().join("demo");
    let mut demo = mas();
    demo.args(["demo", "contract", "--dir"]).arg(&dir);
    let output = demo.arg("--fixtures").arg(&fixtures).output().unwrap();
    succeeded(&output);
    let told = unwrapped(&output.stdout);
    for part in [
        "By the code on main of a, an item has id, name, quantity, qty; with MAS_OLD_PATH=off \
         id, name, quantity.",
        "The agent is gone, too.",
        "inventory.json still mentions qty",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    assert!(!told.contains("zebra"), "{told}");
    // It is to be typed as it stands there, also by those who have no "mas" in their PATH.
    let look = format!("{} evidence verify", env!("CARGO_BIN_EXE_mas"));
    assert!(told.contains(&look), "{told}");
}

/// The same with the harness for the Claude CLI, and a script in place of the CLI.
#[tokio::test(flavor = "multi_thread")]
async fn the_story_comes_true_with_a_cli_agent() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let mut demo = mas();
    demo.args(["demo", "contract", "--harness", "claude", "--claude-bin"]);
    let output = demo.arg(fake_claude()).arg("--dir").arg(&dir).output();
    let output = output.unwrap();
    succeeded(&output);
    assert_eq!(processes(&dir), Vec::<String>::new());
    let told = unwrapped(&output.stdout);
    assert!(
        told.contains("SUBSCRIPTION"),
        "it must be said what it costs"
    );
    let limits = "each with at most 60 turns and 15 minutes";
    assert!(told.contains(limits), "{told}");
    let alice = WorldDir::open(&dir).unwrap();
    let alice = alice.participant("agent-alice").unwrap().profile.worker;
    assert_eq!(alice.max_turns, Some(60));
    let quarter = Duration::from_secs(15 * 60);
    assert_eq!(alice.max_wall_clock.map(|s| s.0), Some(quarter));
    check_outcome(&dir, &output, "anthropic").await;
}

/// Interrupts a demo when it has told up to some step.
fn interrupted_at(mut demo: std::process::Child, step: &'static str) -> Output {
    let told = std::io::BufReader::new(demo.stdout.take().unwrap());
    let (reached, wait) = mpsc::channel();
    // Reads on until the end, or the demo could not go on telling.
    let reader = std::thread::spawn(move || {
        for line in told.lines() {
            if line.unwrap().starts_with(step) {
                let _ = reached.send(());
            }
        }
    });
    let reached = wait.recv_timeout(Duration::from_secs(180));
    kill(Pid::from_raw(demo.id().try_into().unwrap()), Signal::SIGINT).unwrap();
    let output = demo.wait_with_output().unwrap();
    reader.join().unwrap();
    let why = String::from_utf8_lossy(&output.stderr);
    assert!(reached.is_ok(), "{step} was not reached: {why}");
    output
}

/// In Go it is another program that runs the tests, and the CLI has to be allowed to use it. The
/// rest of the story depends neither on the agent nor on that.
#[test]
fn a_cli_agent_can_run_the_tests_in_go() {
    if without_go() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let mut demo = mas();
    demo.args([
        "demo",
        "contract",
        "--language",
        "go",
        "--harness",
        "claude",
    ]);
    demo.arg("--claude-bin").arg(fake_claude());
    demo.env("TMPDIR", temp.path());
    demo.stdout(Stdio::piped()).stderr(Stdio::piped());
    // The agent's patch is merged by then. The consumers' tests are being built.
    let output = interrupted_at(demo.spawn().unwrap(), "3. ");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    no_processes(temp.path());
}

/// Nobody has to wait for an agent that will not work, and to look for the reason in a log.
#[test]
fn a_demo_whose_agent_cannot_work_ends_soon() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let claude = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/logged-out-claude.sh");
    let mut demo = mas();
    demo.args(["demo", "contract", "--harness", "claude", "--claude-bin"]);
    demo.arg(claude).arg("--dir").arg(&dir);
    demo.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut demo = demo.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while demo.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            // It takes its processes with it.
            kill(Pid::from_raw(demo.id().try_into().unwrap()), Signal::SIGINT).unwrap();
            demo.wait().unwrap();
            panic!("the demo goes on");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = demo.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let told = String::from_utf8_lossy(&output.stderr);
    for part in ["agent-alice cannot work", "Not logged in", "log in"] {
        assert!(told.contains(part), "{part}: {told}");
    }
    no_processes(&dir);
}

/// Not after a page about what is about to happen.
#[test]
fn a_demo_that_cannot_begin_says_only_why() {
    let temp = tempfile::tempdir().unwrap();
    let (full, free) = (temp.path().join("full"), temp.path().join("free"));
    std::fs::create_dir_all(full.join("agents")).unwrap();
    for (story, name) in [("tickets", "demo/tickets"), ("contract", "demo/fixtures")] {
        // It is there, but it is not what the story needs.
        let wrong = [Path::new("--fixtures"), &full, Path::new("--dir"), &free];
        let taken = [Path::new("--dir"), &full];
        let hint = format!("name the directory {name} of a checkout");
        for (args, says) in [(&wrong[..], &*hint), (&taken, "full is not empty")] {
            let output = mas().arg("demo").arg(story).args(args).output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            let told = String::from_utf8_lossy(&output.stderr);
            assert!(told.contains(says), "{story}: {told}");
            let begun = String::from_utf8_lossy(&output.stdout);
            assert_eq!(begun, "", "{story}");
            assert!(!free.exists());
        }
    }
}

#[test]
fn a_demo_says_which_program_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let mut demo = mas();
    demo.env("PATH", temp.path())
        .args(["demo", "contract", "--dir"]);
    let output = demo.arg(&dir).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let told = String::from_utf8_lossy(&output.stderr);
    assert!(told.contains("the demo needs git"), "{told}");
    assert!(!dir.exists());

    // Only one of the languages is needed.
    let path = std::env::var_os("PATH").unwrap();
    let git = std::env::split_paths(&path).map(|dir| dir.join("git"));
    let git = git.into_iter().find(|git| git.is_file()).unwrap();
    std::os::unix::fs::symlink(git, temp.path().join("git")).unwrap();
    for (language, program) in [("python", "python3"), ("go", "go")] {
        let mut demo = mas();
        demo.env("PATH", temp.path());
        demo.args(["demo", "contract", "--language", language, "--dir"]);
        let output = demo.arg(&dir).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let told = String::from_utf8_lossy(&output.stderr);
        let part = format!("the demo needs {program}, but");
        assert!(told.contains(&part), "{told}");
        assert!(!dir.exists());
    }
}

/// The stories, and how many processes with their directory in the arguments each has at least
/// once it has begun.
const STORIES: [(&str, usize); 2] = [("tickets", 8), ("contract", 10)];

/// Starts a demo and waits until its actors are running.
fn begun(dir: &Path, (story, actors): (&str, usize)) -> std::process::Child {
    let mut demo = mas();
    demo.args(["demo", story, "--dir"]).arg(dir);
    // What it cannot remove when it is killed goes with the test.
    demo.env("TMPDIR", dir.parent().unwrap());
    demo.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut demo = demo.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while processes(dir).len() < actors {
        if let Some(status) = demo.try_wait().unwrap() {
            panic!("the demo has ended with {status}");
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    demo
}

#[test]
fn an_interrupted_demo_takes_everything_with_it() {
    let temp = tempfile::tempdir().unwrap();
    for story in STORIES {
        for signal in [Signal::SIGINT, Signal::SIGKILL] {
            let dir = temp.path().join(format!("{}-{signal}", story.0));
            let demo = begun(&dir, story);
            let pid = Pid::from_raw(demo.id().try_into().unwrap());
            kill(pid, signal).unwrap();
            let output = demo.wait_with_output().unwrap();
            assert!(!output.status.success());
            no_processes(&dir);
        }
    }
}

/// Its directory has the keys of everybody in it, though only of a made-up world.
#[test]
fn an_interrupted_demo_leaves_no_directory() {
    let temp = tempfile::tempdir().unwrap();
    let run = |story: &str, signal: Signal, at: Duration| {
        let name = format!("{story}-{signal}-{}", at.as_millis());
        let tmp = temp.path().join(name);
        std::fs::create_dir(&tmp).unwrap();
        let mut demo = mas();
        demo.args(["demo", story]).env("TMPDIR", &tmp);
        demo.stdout(Stdio::null()).stderr(Stdio::piped());
        let demo = demo.spawn().unwrap();
        let left = || std::fs::read_dir(&tmp).unwrap().count();
        let deadline = Instant::now() + Duration::from_secs(30);
        while left() == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        // In the middle of whatever it is doing by then.
        std::thread::sleep(at);
        kill(Pid::from_raw(demo.id().try_into().unwrap()), signal).unwrap();
        let output = demo.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(left(), 0, "{story}: {signal} after {at:?}");
        no_processes(&tmp);
    };
    let ignored = Command::new("sh")
        .args(["-c", "trap 'exit 3' HUP; kill -HUP $$; exit 0"])
        .status();
    let ignored = ignored.unwrap().success();
    std::thread::scope(|threads| {
        for (story, signal, times) in [
            ("contract", Signal::SIGTERM, &[30, 600, 5_000][..]),
            ("contract", Signal::SIGHUP, &[150, 1_500, 9_000]),
            // The last is in the middle of the wait for the lease.
            ("tickets", Signal::SIGTERM, &[30, 300, 800, 1_500, 4_500]),
        ] {
            if signal == Signal::SIGHUP && ignored {
                continue;
            }
            threads.spawn(move || {
                for at in times {
                    run(story, signal, Duration::from_millis(*at));
                }
            });
        }
    });
}

/// If it had no chance to clean up, the next one does, but not what somebody wanted to keep.
#[test]
fn what_a_killed_demo_leaves_goes_with_the_next() {
    let temp = tempfile::tempdir().unwrap();
    let demo = |more: &[&str]| {
        let mut demo = mas();
        demo.args(["demo", "contract"]).args(more);
        demo.env("TMPDIR", temp.path());
        demo.stdout(Stdio::null()).stderr(Stdio::piped());
        demo.spawn().unwrap()
    };
    let left = || {
        let entries = std::fs::read_dir(temp.path()).unwrap();
        let paths: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
        paths
    };
    let mut killed = demo(&[]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !left().iter().any(|dir| dir.join("world").exists()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    killed.kill().unwrap();
    killed.wait().unwrap();
    no_processes(temp.path());
    let rubbish = left();
    assert_eq!(rubbish.len(), 1);
    let mode = std::fs::metadata(&rubbish[0]).unwrap().permissions();
    let mode = std::os::unix::fs::PermissionsExt::mode(&mode);
    assert_eq!(mode & 0o777, 0o700);
    // The next has the same path, and nothing of this.
    std::fs::write(rubbish[0].join("rest"), "").unwrap();

    let kept = demo(&["--keep"]).wait_with_output().unwrap();
    succeeded(&kept);
    let kept = left();
    assert!(kept.len() == 1 && !kept[0].join("rest").exists());
    let next = demo(&["--fixtures", "/does-not-exist"]);
    assert!(!next.wait_with_output().unwrap().status.success());
    assert_eq!(left(), kept);
    assert!(kept[0].join("world/evidence.json").exists());
}

#[test]
fn a_demo_that_goes_wrong_says_why() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let demo = begun(&dir, STORIES[1]);
    // The merge actor of service a; without it nothing ever merges.
    let out = Command::new("ps")
        .args(["-axww", "-o", "pid=,args="])
        .output();
    let out = String::from_utf8_lossy(&out.unwrap().stdout).into_owned();
    let profile = dir.join("profiles/merge-a.toml");
    let line = out.lines().find(|l| l.contains(profile.to_str().unwrap()));
    let pid = line.unwrap().split_whitespace().next().unwrap();
    kill(Pid::from_raw(pid.parse().unwrap()), Signal::SIGKILL).unwrap();
    let output = demo.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let told = String::from_utf8_lossy(&output.stderr);
    for part in [
        "merge-a ended with signal",
        "contract inventory",
        "merge-a.log",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    no_processes(&dir);
}

// --- tickets -------------------------------------------------------------------------------------

/// The ticket of the issue that the story begins with.
const TICKET: &str = "acme.shop.1";
/// Whoever plays with this may have a token for the real GitHub.
const NOT_FOR_THE_DEMO: &str = "ghp_real";

/// `mas demo` without a story, with everything in `dir`.
fn tickets(dir: &Path) -> Command {
    let mut demo = mas();
    demo.arg("demo").arg("--dir").arg(dir);
    demo.env("MAS_GITHUB_TOKEN", NOT_FOR_THE_DEMO);
    demo
}

/// Opens the space that the story of the ticket has left and checks how it ended. `provider` is who
/// the agents are billed by, and `by_ben` what the worker of ben has got done before it was killed.
async fn check_ticket(dir: &Path, output: &Output, provider: &str, by_ben: &[TaskRole]) {
    let setup = dir.join("setup");
    let (_, replay) = mas_kernel::check_database(setup.join("hub/space.sqlite")).unwrap();
    assert!(replay.is_ok(), "{:?}", replay.differences);
    let config = ServerConfig::load(setup.join("hub/server.toml")).unwrap();
    let server = mas_server::serve(config).await.unwrap();
    let admin = Participant::load(&setup.join("operator/admin.toml")).unwrap();
    let space = admin.space();
    let events = |kind: &'static str| async move {
        let template = Template::new("dev", kind);
        let batch = space.events(&template, 0, 10_000, Duration::ZERO).await;
        batch.unwrap().events
    };

    // The issue in the shop needed something in pricing, and both are done.
    let tickets = events(Ticket::KIND).await;
    let last = Typed::<Ticket>::try_from(tickets.last().unwrap().tuple.clone()).unwrap();
    assert_eq!((&*last.ticket, last.state), (TICKET, TicketState::Done));
    let mut jobs = BTreeMap::new();
    for event in events(Job::KIND).await {
        let job = Typed::<Job>::try_from(event.tuple).unwrap();
        jobs.insert(job.job.clone(), job);
    }
    let short: Vec<_> = jobs.values().map(|j| (&*j.realm, j.state)).collect();
    assert_eq!(
        short,
        [("shop", JobState::Done), ("pricing", JobState::Done)]
    );
    assert_eq!(jobs["1"].needs, ["2"]);
    // What it did not need is an issue, and no job.
    let follow_ups = events(FollowUp::KIND).await;
    let filed = Typed::<FollowUp>::try_from(follow_ups.last().unwrap().tuple.clone()).unwrap();
    assert_eq!((&*filed.realm, filed.state), ("shop", FollowUpState::Filed));
    assert!(filed.url.as_ref().unwrap().ends_with("/acme/shop/issues/2"));

    // Who has had which task. The last one that ben's worker had was finished by cleo's.
    let tasks = events(Task::KIND).await;
    let of = |kind| tasks.iter().filter(move |e| e.kind == kind);
    let claims = |realm: &'static str| {
        let own = of(EventKind::Claimed).filter(move |e| {
            assert_eq!(e.tuple.tuple.get_str("contract"), Some(TICKET));
            e.tuple.tuple.get_str("realm") == Some(realm)
        });
        let own = own.map(|e| {
            (
                e.principal.clone().unwrap(),
                e.tuple.tuple.get_str("role").unwrap().to_owned(),
                e.tuple.envelope.attempt,
            )
        });
        own.collect::<Vec<_>>()
    };
    let claim = |who: &str, role: &str, attempt| (who.to_owned(), role.to_owned(), attempt);
    let mut in_pricing = Vec::new();
    for role in [TaskRole::Test, TaskRole::Code] {
        let name = serde_json::to_value(role).unwrap();
        let name = name.as_str().unwrap();
        let done = by_ben.contains(&role);
        let is_cut_off = !done && in_pricing.iter().all(|(_, _, attempt)| *attempt == 0);
        if done || is_cut_off {
            in_pricing.push(claim("agent-ben", name, 0));
        }
        if !done {
            in_pricing.push(claim("agent-cleo", name, u32::from(is_cut_off)));
        }
    }
    assert_eq!(claims("pricing"), in_pricing);
    let in_shop = ["test", "test", "code"].map(|role| claim("agent-ann", role, 0));
    assert_eq!(claims("shop"), in_shop);
    assert_eq!(of(EventKind::Expired).count(), 1);
    assert!(events(Rejection::KIND).await.is_empty());
    let (usage, _) = ledger::ledger(space, "dev", None).await.unwrap();
    assert!(!usage.is_empty() && usage.iter().all(|u| u.provider == provider));

    // Each repository has got tests and code, in this order, and is where the records say.
    for (realm, job) in [("shop", "1"), ("pricing", "2")] {
        let repository = dir.join(format!("git/{realm}.git"));
        let log = ["log", "--reverse", "--format=%s", "main"];
        let subjects = git_in(&repository, &log);
        let subjects: Vec<_> = subjects.lines().skip(1).collect();
        let expected = ["tests", "code"].map(|what| format!("{TICKET} job {job}: {what}"));
        assert_eq!(subjects, expected);
        let files = |commit: &str| {
            let of = ["show", "--format=", "--name-only", commit];
            git_in(&repository, &of).to_ascii_lowercase()
        };
        assert!(files("main~1").contains("test") && !files("main").contains("test"));
        let commit = jobs[job].result.as_ref().unwrap().commit.as_ref().unwrap();
        assert_eq!(git_in(&repository, &["rev-parse", "main"]), commit.as_str());
    }

    let bundle = Bundle::load(&dir.join("evidence.json")).unwrap();
    assert_eq!(bundle.contract, TICKET);
    let root = evidence::read_root_key(&setup.join("root.pub.json")).unwrap();
    let report = evidence::verify(&bundle, &root);
    assert!(report.verified, "{report}");
    assert_eq!(report.merges.len(), 2);

    let files = [
        "evidence.json",
        "space.toml",
        "setup/hub/server.toml",
        "setup/HANDOUT.txt",
    ];
    let mut secrets = secrets_of_setup(&setup);
    secrets.extend([mas_github::fake::TOKEN, NOT_FOR_THE_DEMO].map(str::to_owned));
    nothing_has_leaked(dir, output, space, &files, &secrets).await;
    server.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_ticket_is_done() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let output = tickets(&dir).output().unwrap();
    succeeded(&output);
    assert_eq!(processes(&dir), Vec::<String>::new());
    check_ticket(&dir, &output, "mock", &[TaskRole::Test]).await;

    let told = unwrapped(&output.stdout);
    for part in [
        "acme/shop#1 on GitHub: | Customers can use a voucher [mas]",
        // The comment on the way and at the end.
        "- [ ] 1 Customers can use a voucher (shop): waits for 2",
        "| Done. | | - [x] 1 Customers can use a voucher (shop): done with acme/shop@",
        "TypeError: quote() got an unexpected keyword argument 'voucher'",
        "Cleo's worker took it as attempt 2.",
        "12.05 EUR is printed as 12.5 EUR [no label]",
        "25 signatures hold, and for 2 merges",
        // To be typed as it stands there.
        &format!(
            "{} evidence verify evidence.json",
            env!("CARGO_BIN_EXE_mas")
        ),
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    // The marks in comments are not for people, and there is no simulated GitHub any more.
    for part in ["<!--", "<sub>", "**", "http://127.0.0.1"] {
        assert!(!told.contains(part), "{part}: {told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_ticket_is_done_in_go() {
    if without_go() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let (path, used) = without_python(temp.path());
    let mut demo = tickets(&dir);
    let output = demo.args(["--language", "go"]).env("PATH", path).output();
    let output = output.unwrap();
    succeeded(&output);
    assert_eq!(processes(&dir), Vec::<String>::new());
    python_was_not_used(&used);
    check_ticket(&dir, &output, "mock", &[TaskRole::Test]).await;

    let told = unwrapped(&output.stdout);
    for part in [
        "They do not even compile without the code",
        "quotes/voucher_test.go:6:54: unknown field Voucher in struct literal of type Request",
        "checkout/voucher_test.go:10:46: unknown field Voucher in struct literal of type Basket",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
}

/// The agent of ben is a script that gets nothing done here, as the scripts would not fit to what
/// another agent does.
#[tokio::test(flavor = "multi_thread")]
async fn the_ticket_is_done_with_a_cli_agent() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let mut demo = tickets(&dir);
    demo.args(["--harness", "claude", "--claude-bin"]);
    let output = demo.arg(fake_claude()).output().unwrap();
    succeeded(&output);
    assert_eq!(processes(&dir), Vec::<String>::new());
    let told = unwrapped(&output.stdout);
    for part in [
        "CONSUME YOUR SUBSCRIPTION",
        "each with at most 60 turns and 15 minutes",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    for person in ["ann", "ben", "cleo"] {
        let agent = dir.join(format!("setup/people/{person}/agent.toml"));
        let agent = Participant::load(&agent).unwrap().profile.worker;
        assert_eq!(agent.max_turns, Some(60));
        let quarter = Duration::from_secs(15 * 60);
        assert_eq!(agent.max_wall_clock.map(|s| s.0), Some(quarter));
    }
    check_ticket(&dir, &output, "anthropic", &[]).await;
}

/// The repositories and agents of the story, to be changed.
fn own_tickets(temp: &Path, agent: &str, change: impl Fn(&str) -> String) -> PathBuf {
    let fixtures = temp.join("fixtures");
    copy(&Language::Python.tickets_dir(), &fixtures);
    let path = fixtures.join("agents").join(agent);
    let script = std::fs::read_to_string(&path).unwrap();
    let changed = change(&script);
    assert_ne!(changed, script);
    std::fs::write(&path, changed).unwrap();
    fixtures
}

/// A model may see a way to do without the others. The story does not hang then, and does not say
/// that something has happened which has not.
#[test]
fn an_agent_that_needs_nobody_is_done_sooner() {
    let temp = tempfile::tempdir().unwrap();
    let knows = "field=${field:-discount_cents}\nif [ -z \"$field\" ]; then";
    let fixtures = own_tickets(temp.path(), "test.sh", |script| {
        script.replace("if [ -z \"$field\" ]; then", knows)
    });
    let dir = temp.path().join("demo");
    let output = tickets(&dir).arg("--fixtures").arg(&fixtures).output();
    let output = output.unwrap();
    succeeded(&output);
    let told = unwrapped(&output.stdout);
    assert!(told.contains("| Done. | | - [x] 1 Customers"), "{told}");
    for part in ["Job 2", "job 2", "killed, as if", "has to change first"] {
        assert!(!told.contains(part), "{part}: {told}");
    }
    let repository = dir.join("git/pricing.git");
    let commits = git_in(&repository, &["rev-list", "--count", "main"]);
    assert_eq!(commits, "1");
}

#[test]
fn a_ticket_that_needs_a_person_ends_the_demo() {
    let temp = tempfile::tempdir().unwrap();
    let fixtures = own_tickets(temp.path(), "code.sh", |_| {
        "#!/bin/sh\necho 'No idea.'\n".into()
    });
    let dir = temp.path().join("demo");
    let begun = Instant::now();
    let output = tickets(&dir).arg("--fixtures").arg(&fixtures).output();
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(1));
    // Not only when patience is at its end.
    assert!(begun.elapsed() < Duration::from_secs(50));
    let told = String::from_utf8_lossy(&output.stderr);
    for part in [
        "job 2 in pricing needs a person",
        "No idea.",
        "ticket acme.shop.1, realm shop, open",
        "worker-cleo.log",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    no_processes(&dir);
}

/// At its worst moment: one worker was killed, and everybody waits for its lease to end.
#[test]
fn a_ticket_is_interrupted_while_a_lease_runs_out() {
    let temp = tempfile::tempdir().unwrap();
    let mut demo = mas();
    demo.arg("demo").env("TMPDIR", temp.path());
    demo.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = interrupted_at(demo.spawn().unwrap(), "4. ");
    assert_eq!(output.status.code(), Some(1));
    let told = String::from_utf8_lossy(&output.stderr);
    assert!(told.contains("all processes are stopped"), "{told}");
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    no_processes(temp.path());
}

/// What would have no effect is refused, and so is what belongs to the other story, before anything
/// is made.
#[test]
fn options_that_make_no_sense_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let refused = |args: &[&str], status, part: &str| {
        let mut demo = mas();
        demo.arg("demo").args(args).env("TMPDIR", temp.path());
        let output = demo.output().unwrap();
        let told = unwrapped(&output.stderr);
        assert_eq!(output.status.code(), Some(status), "{args:?}: {told}");
        assert!(told.contains(part), "{args:?}: {told}");
        assert_eq!(output.stdout, b"", "{args:?}");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    };
    refused(&["voucher"], 2, "[possible values: tickets, contract]");
    for story in ["tickets", "contract"] {
        let part = "--model is for --harness claude";
        refused(&[story, "--model", "x"], 1, part);
        let part = "--claude-bin is for --harness claude";
        refused(&[story, "--claude-bin", "claude"], 1, part);
    }
    let of = |dir: PathBuf| dir.to_str().unwrap().to_owned();
    let (contract, own) = (Language::Go.fixtures_dir(), Language::Go.tickets_dir());
    let part = "name the directory demo/tickets of a checkout with --fixtures";
    refused(&["--fixtures", &of(contract)], 1, part);
    let full = &["--dir", &of(own)];
    refused(full, 1, "tickets-go is not empty");
}
