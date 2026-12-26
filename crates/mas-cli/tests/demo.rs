//! `mas demo` as a user runs it. What it says is not looked at, but what it leaves behind.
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
use mas_core::{EventKind, Space, Template};
use mas_demo::{names, Language, CONTRACT};
use mas_server::ServerConfig;
use mas_trust::{Phase, TaskRole};
use mas_vocab::kinds::{Evidence, MergeRecord, Patch, Question, Rejection, Task};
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
    let mut public = vec![
        ("stdout".to_owned(), output.stdout.clone()),
        ("stderr".to_owned(), output.stderr.clone()),
        (
            "log".to_owned(),
            serde_json::to_vec(&space.log(0, 100_000).await.unwrap()).unwrap(),
        ),
    ];
    for file in [
        "evidence.json",
        "server.toml",
        "proposal.json",
        "world.json",
    ] {
        public.push((file.into(), std::fs::read(dir.join(file)).unwrap()));
    }
    for entry in std::fs::read_dir(dir.join("logs")).unwrap() {
        let path = entry.unwrap().path();
        public.push((path.display().to_string(), std::fs::read(path).unwrap()));
    }
    for secret in secrets(dir) {
        for (place, text) in &public {
            let text = String::from_utf8_lossy(text);
            assert!(!text.contains(&secret), "a secret in {place}");
        }
    }
    server.shutdown().await.unwrap();
}

fn git(world: &Path, realm: &str, command: &str, what: &str) -> String {
    let repository = world.join(format!("repos/{realm}.git"));
    let mut git = Command::new("git");
    let output = git.arg("--git-dir").arg(repository).args([command, what]);
    let output = output.output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_story_comes_true() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let output = mas().args(["demo", "--dir"]).arg(&dir).output().unwrap();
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
    let (dir, shadow) = (temp.path().join("demo"), temp.path().join("bin"));
    // Found before the real one. The runner asks it where the real one is, and no more.
    std::fs::create_dir(&shadow).unwrap();
    let (python, used) = (shadow.join("python3"), temp.path().join("used"));
    let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", used.display());
    std::fs::write(&python, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&python, mode).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path = std::iter::once(shadow).chain(std::env::split_paths(&path));

    let mut demo = mas();
    demo.env("PATH", std::env::join_paths(path).unwrap());
    demo.args(["demo", "--language", "go", "--dir"]).arg(&dir);
    let output = demo.output().unwrap();
    succeeded(&output);
    assert_eq!(processes(&dir), Vec::<String>::new());
    let used = std::fs::read_to_string(used).unwrap_or_default();
    assert!(used.lines().all(|l| l.contains("sys.executable")), "{used}");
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
    demo.args(["demo", "--dir"]).arg(&dir);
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
    demo.args(["demo", "--harness", "claude", "--claude-bin"]);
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
    demo.args(["demo", "--language", "go", "--harness", "claude"]);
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
    demo.args(["demo", "--harness", "claude", "--claude-bin"]);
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

#[test]
fn a_demo_says_which_program_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("demo");
    let mut demo = mas();
    demo.env("PATH", temp.path()).args(["demo", "--dir"]);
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
        demo.args(["demo", "--language", language, "--dir"]);
        let output = demo.arg(&dir).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        let told = String::from_utf8_lossy(&output.stderr);
        let part = format!("the demo needs {program}, but");
        assert!(told.contains(&part), "{told}");
        assert!(!dir.exists());
    }
}

/// Starts a demo and waits until its actors are running.
fn begun(dir: &Path) -> std::process::Child {
    let mut demo = mas();
    demo.args(["demo", "--dir"]).arg(dir);
    // What it cannot remove when it is killed goes with the test.
    demo.env("TMPDIR", dir.parent().unwrap());
    demo.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut demo = demo.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while processes(dir).len() < 10 {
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
    for signal in [Signal::SIGINT, Signal::SIGKILL] {
        let dir = temp.path().join(signal.as_str());
        let demo = begun(&dir);
        let pid = Pid::from_raw(demo.id().try_into().unwrap());
        kill(pid, signal).unwrap();
        let output = demo.wait_with_output().unwrap();
        assert!(!output.status.success());
        no_processes(&dir);
    }
}

/// Its directory has the keys of everybody in it, though only of a made-up world.
#[test]
fn an_interrupted_demo_leaves_no_directory() {
    let temp = tempfile::tempdir().unwrap();
    let run = |signal: Signal, at: Duration| {
        let tmp = temp.path().join(format!("{signal}-{}", at.as_millis()));
        std::fs::create_dir(&tmp).unwrap();
        let mut demo = mas();
        demo.arg("demo").env("TMPDIR", &tmp);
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
        assert_eq!(left(), 0, "{signal} after {at:?}");
        no_processes(&tmp);
    };
    let ignored = Command::new("sh")
        .args(["-c", "trap 'exit 3' HUP; kill -HUP $$; exit 0"])
        .status();
    let ignored = ignored.unwrap().success();
    std::thread::scope(|threads| {
        for (signal, times) in [
            (Signal::SIGTERM, [30, 600, 5_000]),
            (Signal::SIGHUP, [150, 1_500, 9_000]),
        ] {
            if signal == Signal::SIGHUP && ignored {
                continue;
            }
            threads.spawn(move || {
                for at in times {
                    run(signal, Duration::from_millis(at));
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
        demo.arg("demo").args(more).env("TMPDIR", temp.path());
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
    let demo = begun(&dir);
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
