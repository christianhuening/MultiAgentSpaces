//! The commands as a user types them, against a hub in a process of its own.
#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use mas_cli::world::WorldDir;
use mas_demo::names;
use mas_trust::{FixtureRef, TaskRole};
use mas_vocab::kinds::Task;
use mas_vocab::out_kind;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde_json::{json, Value};
use tempfile::TempDir;

/// A child that does not outlive the test.
struct Running(Child);

impl Running {
    fn signal(&self, signal: Signal) {
        kill(Pid::from_raw(self.0.id().try_into().unwrap()), signal).unwrap();
    }

    /// Sends SIGTERM and returns the exit status.
    fn stop(self) -> Option<i32> {
        self.stop_with(Signal::SIGTERM)
    }

    fn stop_with(mut self, signal: Signal) -> Option<i32> {
        self.signal(signal);
        self.0.wait().unwrap().code()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct World {
    temp: TempDir,
    dir: WorldDir,
}

/// Whether this process, and with it every child, was started with SIGHUP ignored.
fn hangup_is_ignored() -> bool {
    let test = ["-c", "trap 'exit 3' HUP; kill -HUP $$; exit 0"];
    Command::new("sh").args(test).status().unwrap().success()
}

fn mas() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mas"));
    command.env_remove("MAS_PROFILE").stdin(Stdio::null());
    command
}

impl World {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = common::world(&temp).await;
        World { temp, dir }
    }

    fn serve(&self) -> Running {
        self.serve_by(mas())
    }

    /// The hub, by a command that runs `mas` with further arguments.
    fn serve_by(&self, mut serve: Command) -> Running {
        serve
            .arg("serve")
            .arg("--config")
            .arg(self.dir.server_config());
        let serve = serve.arg("--print-ready").stdout(Stdio::piped());
        let mut hub = Running(serve.stderr(Stdio::null()).spawn().unwrap());
        let mut line = String::new();
        let stdout = hub.0.stdout.take().unwrap();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        assert!(line.starts_with("ready http://127.0.0.1:"), "{line:?}");
        hub
    }

    fn as_(&self, principal: &str) -> Command {
        let mut command = mas();
        // By the variable, as one would set it in a shell.
        command.env("MAS_PROFILE", self.dir.profile_path(principal));
        // What is killed leaves something behind.
        command.env("TMPDIR", self.temp.path());
        command
    }

    /// Runs a command that must succeed and returns its JSON.
    fn json(&self, principal: &str, args: &[&str]) -> Value {
        let output = self.as_(principal).arg("--json").args(args).output();
        let output = output.unwrap();
        assert_eq!(code(&output), 0, "{args:?}: {}", stderr(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn run(&self, principal: &str, args: &[&str]) -> Output {
        self.as_(principal).args(args).output().unwrap()
    }

    /// Starts an actor. What it says goes to the file returned.
    fn actor(&self, principal: &str, args: &[&str]) -> (Running, PathBuf) {
        let log = self
            .dir
            .world
            .work_dir()
            .join(principal)
            .with_extension("log");
        let mut command = self.as_(principal);
        command.arg("run").args(args);
        command.stderr(std::fs::File::create(&log).unwrap());
        (Running(command.spawn().unwrap()), log)
    }

    /// Starts a worker of alice with an agent that runs until it is killed, and waits until
    /// it does.
    fn worker_with_endless_agent(&self) -> (Running, Pid) {
        let file = self.dir.world.work_dir().join("agent.pid");
        let _ = std::fs::remove_file(&file);
        let script = format!("echo $$ > '{}'; sleep 600", file.display());
        let command = ["worker", "--harness", "command", "--", "sh", "-c", &script];
        let (worker, _) = self.actor("agent-alice", &command);
        until("the agent runs", || {
            std::fs::read_to_string(&file).is_ok_and(|text| text.ends_with('\n'))
        });
        let pid = std::fs::read_to_string(&file).unwrap();
        (worker, Pid::from_raw(pid.trim().parse().unwrap()))
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "waiting: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn file(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn a_space_by_hand() {
    let w = World::new().await;
    let hub = w.serve();
    let dir = w.dir.world.work_dir();
    assert_eq!(
        code(&mas().args(["world", "seed"]).arg(dir).output().unwrap()),
        0
    );
    let (alice, bob, agent) = ("owner-alice", "owner-bob", "agent-alice");
    let admin = names::ADMIN;

    let info = w.json(alice, &["info"]);
    assert_eq!(info["principal"]["owner"], "alice");
    let since = info["rev"].to_string();

    // The proposal, and the task it brings.
    let proposal = w.dir.proposal();
    let proposal = proposal.to_str().unwrap();
    w.json(alice, &["propose", proposal]);
    let again = w.run(alice, &["propose", proposal]);
    assert_eq!(code(&again), 1);
    assert!(
        stderr(&again).contains("the change starts from"),
        "{}",
        stderr(&again)
    );

    let found = w.json(admin, &["scan", "task", "realm=a", "role=expand"]);
    assert_eq!(found["tuples"].as_array().unwrap().len(), 1);
    let found = w.json(admin, &["scan", "task", r#"realm={"in":["b","c"]}"#]);
    assert_eq!(found["tuples"], json!([]));
    assert_eq!(code(&w.run(admin, &["rd", "task", "realm=b"])), 3);
    assert_eq!(code(&w.run(admin, &["rd", "task", "realm"])), 1);
    assert_eq!(code(&w.run(admin, &["rd"])), 2);

    // Leases.
    let claimed = w.json(agent, &["claim", "task", "@leased=false", "--lease", "30s"]);
    let id = claimed["tuple"]["envelope"]["id"].to_string();
    let fence = claimed["fence"].to_string();
    assert_eq!(code(&w.run(agent, &["claim", "task"])), 3);
    let lease = w.json(agent, &["renew", &id, &fence, "--lease", "40s"]);
    assert_eq!(lease["holder"], agent);
    w.json(agent, &["release", &id, &fence, "--reason", "lunch"]);
    let late = w.run(agent, &["fail", &id, &fence]);
    assert_eq!(code(&late), 1);
    let claimed = w.json(agent, &["claim", "task"]);
    w.json(agent, &["fail", &id, &claimed["fence"].to_string()]);
    let task = w.json(admin, &["rd", "task"]);
    assert_eq!(task["envelope"]["attempt"], 1);

    // Tuples of the vocabulary are checked before they are sent, and have their own key.
    let question = ["out", "question", "contract=inventory", "locus=x"];
    let payload = ["--payload", r#"{"text":"why?"}"#];
    let with = |state| [&question[..], &[state], &payload[..]].concat();
    let made = w.json(bob, &with("state=open"));
    assert_eq!(made["created"], true);
    assert_eq!(w.json(bob, &with("state=open"))["created"], false);
    let wrong = w.run(bob, &with("state=opne"));
    assert_eq!(code(&wrong), 1);
    assert!(stderr(&wrong).contains("opne"), "{}", stderr(&wrong));

    // A transaction from standard input.
    let step = json!({
        "guards": [{ "take": { "space": "dev", "kind": "question", "fields": { "locus": "x" } } }],
        "ops": [],
    });
    let mut step_command = w.as_(bob);
    step_command.args(["--json", "step"]).stdin(Stdio::piped());
    let mut child = step_command.stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(step.to_string().as_bytes()).unwrap();
    drop(stdin);
    let commit: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(commit["taken"].as_array().unwrap().len(), 1);

    // Questions, and what the status makes of them.
    w.json(bob, &["ask", "inventory", "item.quantity", "Always there?"]);
    assert_eq!(
        code(&w.run(bob, &["ask", "inventory", "item.quantity", "Again?"])),
        1
    );
    let status = w.json(admin, &["status", "inventory"]);
    assert_eq!(status["questions"], json!(["item.quantity"]));
    let blockers = &status["changes"][0]["removal"]["blocked"];
    assert!(blockers.to_string().contains("item.quantity"), "{status}");
    w.json(alice, &["close", "inventory", "item.quantity", "Yes."]);
    let status = w.json(admin, &["status", "inventory"]);
    assert_eq!(status["questions"], json!([]));
    assert_eq!(
        code(&w.run(alice, &["close", "inventory", "other", "Yes."])),
        1
    );

    // Only the owner of a realm delegates.
    let delegate = |realm| {
        [
            "delegate",
            realm,
            "bob",
            "--contract",
            "inventory",
            "--path",
            "src/**",
        ]
    };
    assert_eq!(code(&w.run(alice, &delegate("d"))), 1);
    assert_eq!(w.json(alice, &delegate("a"))["created"], true);

    // Blobs.
    let text = file(dir, "blob", "some bytes\n");
    let digest = w.json(alice, &["blob", "put", text.to_str().unwrap()]);
    let digest = digest["digest"].as_str().unwrap();
    assert_eq!(
        stdout(&w.run(bob, &["blob", "get", digest])),
        "some bytes\n"
    );
    let unknown = format!("sha256:{}", "0".repeat(64));
    assert_eq!(code(&w.run(bob, &["blob", "get", &unknown])), 1);

    // The log, for admins only, and the same as a stream of events.
    let log = w.run(admin, &["log", "--from", &since, "--limit", "1"]);
    let said = stdout(&log);
    assert!(said.contains("owner-alice put out change #"), "{said}");
    assert_eq!(code(&w.run(bob, &["log"])), 1);
    let mut watch = w.as_(admin);
    watch.args(["--json", "watch", "task", "--from", "0"]);
    let mut watch = Running(watch.stdout(Stdio::piped()).spawn().unwrap());
    let lines = BufReader::new(watch.0.stdout.take().unwrap()).lines();
    let kinds: Vec<_> = lines
        .take(5)
        .map(|l| {
            let event: Value = serde_json::from_str(&l.unwrap()).unwrap();
            event["kind"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(kinds, ["out", "claimed", "released", "claimed", "failed"]);
    assert_eq!(watch.stop(), Some(0));

    // Actors that find nothing to do.
    let runner = w.run(
        names::RUNNER,
        &["run", "runner", "--once", "--wait", "100ms"],
    );
    assert_eq!(code(&runner), 3, "{}", stderr(&runner));
    let flow = w.run(names::FLOW, &["run", "flow", "--once"]);
    assert_eq!(code(&flow), 3, "{}", stderr(&flow));

    // The database is not to be read while the hub is running, and is sound afterwards.
    let replay = || {
        let mut replay = mas();
        replay.args(["replay", "--database"]).arg(w.dir.database());
        replay.output().unwrap()
    };
    let busy = replay();
    assert_eq!(code(&busy), 1);
    assert!(
        stderr(&busy).contains("must be stopped"),
        "{}",
        stderr(&busy)
    );
    // Nor can a second hub use it.
    let config = std::fs::read_to_string(w.dir.server_config()).unwrap();
    let line = config.lines().find(|l| l.starts_with("listen = ")).unwrap();
    let second = config.replace(line, "listen = \"127.0.0.1:0\"");
    let second = file(dir, "second.toml", &second);
    let second = mas().args(["serve", "--config"]).arg(second).output();
    let second = second.unwrap();
    assert_eq!(code(&second), 1);
    let said = stderr(&second);
    assert!(said.contains("perhaps a hub is running on it"), "{said}");
    assert_eq!(hub.stop(), Some(0));
    assert_eq!(code(&replay()), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let w = World::new().await;
    let path = w.dir.profile_path("owner-alice");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&w.dir.server_config()), 0o600);
    assert_eq!(mode(w.dir.world.work_dir()), 0o700);

    let participant = w.dir.participant("owner-alice").unwrap();
    let token = participant.profile.token.reveal().to_owned();
    assert!(!format!("{:?}", participant.profile).contains(&token));
    let config = std::fs::read_to_string(w.dir.server_config()).unwrap();
    assert!(!config.contains(&token), "the hub knows hashes only");

    let refused = |output: Output, why: &str| {
        assert_eq!(code(&output), 1);
        let said = stderr(&output) + &stdout(&output);
        assert!(said.contains(why), "{said}");
        assert!(!said.contains(&token));
    };
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o640)).unwrap();
    refused(w.run("owner-alice", &["info"]), "chmod 600");
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();
    refused(w.run("owner-alice", &["info"]), "unavailable");

    let _hub = w.serve();
    assert_eq!(
        w.json("owner-alice", &["info"])["principal"]["name"],
        "owner-alice"
    );
    // A token the hub does not know.
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        text.replace(&token, &token.replace(|c| c != '0', "1")),
    )
    .unwrap();
    let output = w.run("owner-alice", &["info"]);
    assert!(stderr(&output).contains("The token in your profile"));
    refused(output, "this token is not known to the server");
    std::fs::write(&path, text.replace("mas-demo", "another")).unwrap();
    refused(w.run("owner-alice", &["info"]), "the profile is for space");
    refused(mas().arg("info").output().unwrap(), "MAS_PROFILE");
}

/// Somebody who has the profile, the key it names and nothing else of the world.
#[tokio::test(flavor = "multi_thread")]
async fn a_profile_works_elsewhere() {
    let w = World::new().await;
    let elsewhere = tempfile::tempdir().unwrap();
    let mut profile = w.dir.participant("owner-dave").unwrap().profile;
    let key = elsewhere.path().join("dave.json");
    std::fs::copy(w.dir.world.key_path("owner-dave").unwrap(), &key).unwrap();
    profile.key = Some("dave.json".into());
    let path = elsewhere.path().join("profile.toml");
    profile.save(&path).unwrap();

    let _hub = w.serve();
    w.dir.seed().await.unwrap();
    let mut delegate = mas();
    delegate.args(["delegate", "d", "alice", "--contract", "inventory"]);
    delegate.args(["--path", "**", "--for", "1h", "--profile"]);
    let output = delegate.arg(&path).current_dir("/").output().unwrap();
    assert_eq!(code(&output), 0, "{}", stderr(&output));
}

/// Actors may be there before the hub, and before anybody has put a trust policy out.
#[tokio::test(flavor = "multi_thread")]
async fn actors_wait_for_the_hub() {
    let w = World::new().await;
    let actor = |principal: &str, args: &[&str]| {
        let mut command = w.as_(principal);
        command.arg("run").args(args).stderr(Stdio::null());
        Running(command.spawn().unwrap())
    };
    let agents = w.dir.world.agents();
    let expand = ["worker", "--harness", "command", "--"];
    let expand = [&expand[..], &[agents.expand.to_str().unwrap()]].concat();
    let actors = [
        actor(names::FLOW, &["flow"]),
        actor(names::RUNNER, &["runner"]),
        actor("merge-a", &["merge"]),
        actor("agent-alice", &expand),
    ];
    std::thread::sleep(Duration::from_millis(300));
    let hub = w.serve();
    std::thread::sleep(Duration::from_millis(1_200));
    w.dir.seed().await.unwrap();
    w.json(
        "owner-alice",
        &["propose", w.dir.proposal().to_str().unwrap()],
    );
    let begun = Instant::now();
    w.json(
        names::ADMIN,
        &["rd", "merge-record", "role=expand", "--wait", "30s"],
    );
    assert!(begun.elapsed() < Duration::from_secs(30));
    for actor in actors {
        assert_eq!(actor.stop(), Some(0));
    }
    assert_eq!(hub.stop(), Some(0));
}

/// Answers of a model that runs `command` and then says that it is done.
async fn api(command: &str) -> wiremock::MockServer {
    api_with("run_command", json!({ "command": command })).await
}

/// The same for a model that uses another tool.
async fn api_with(tool: &str, input: Value) -> wiremock::MockServer {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let answer = |name: &str, input: Value| {
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg", "type": "message", "role": "assistant", "model": "test-model",
            "content": [{ "type": "tool_use", "id": name, "name": name, "input": input }],
            "stop_reason": "tool_use", "stop_details": null,
            "usage": { "input_tokens": 100, "output_tokens": 10 },
        }))
    };
    let server = MockServer::start().await;
    let post = || Mock::given(method("POST")).and(path("/v1/messages"));
    let first = post().and(header("x-api-key", API_KEY));
    let first = first.respond_with(answer(tool, input));
    first.up_to_n_times(1).mount(&server).await;
    let last = answer(
        "finish",
        json!({ "status": "completed", "summary": "Done." }),
    );
    post().respond_with(last).mount(&server).await;
    server
}

const API_KEY: &str = "0123456789-not-a-key";

/// The key is read from the variable that is named, whatever its name, and goes nowhere but
/// to the API.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_with_an_api_key() {
    let w = World::new().await;
    let _hub = w.serve();
    w.dir.seed().await.unwrap();
    w.json(
        "owner-alice",
        &["propose", w.dir.proposal().to_str().unwrap()],
    );
    let work = |url: String, allow: bool| {
        let mut worker = w.as_("agent-alice");
        worker.args([
            "run",
            "worker",
            "--once",
            "--wait",
            "10s",
            "--harness",
            "api",
        ]);
        worker.args(["--model", "test-model", "--key-env", "MAS_TEST_ACCOUNT"]);
        worker
            .args(["--api-url", &url])
            .env("MAS_TEST_ACCOUNT", API_KEY);
        if allow {
            worker.arg("--allow-commands");
        }
        worker.output().unwrap()
    };

    // A model that has got hold of the key does not get it into the space.
    let leak = format!("echo {API_KEY} >> inventory_api/__init__.py");
    let server = api(&leak).await;
    let output = work(server.uri(), true);
    let said = stderr(&output);
    assert!(said.contains("the value of a configured secret"), "{said}");
    assert!(!said.contains(API_KEY));
    assert_eq!(code(&w.run(names::ADMIN, &["rd", "patch"])), 3);

    let expand = w.dir.world.agents().expand.display().to_string();
    let server = api(&format!("sh '{expand}'")).await;
    let output = work(server.uri(), true);
    assert_eq!(code(&output), 0, "{}", stderr(&output));
    assert!(!stderr(&output).contains(API_KEY));
    w.json(
        names::ADMIN,
        &["rd", "patch", "author=alice", "role=expand"],
    );
    let ledger = w.json(names::ADMIN, &["ledger"]);
    assert!(ledger.to_string().contains("api"), "{ledger}");
    let log = stdout(&w.run(names::ADMIN, &["--json", "log"]));
    assert!(log.contains("\"patch\"") && !log.contains(API_KEY));

    // Without --allow-commands the model can still read the provider's code, but not run any.
    let world = &w.dir.world;
    let task = Task {
        realm: "b".into(),
        fixture: Some(FixtureRef {
            realm: "a".into(),
            commit: world.realm("a").unwrap().head.to_string(),
        }),
        role: TaskRole::Adapt,
        ..world.expand_task()
    };
    let flow = w.dir.participant(names::FLOW).unwrap();
    out_kind(flow.space(), "dev", &task).await.unwrap();
    let file = json!({ "path": "../fixture/inventory_api/__init__.py" });
    let server = api_with("read_file", file).await;
    let mut worker = w.as_("agent-bob");
    worker.args(["run", "worker", "--once", "--wait", "10s"]);
    worker.args(["--harness", "api", "--model", "test-model"]);
    worker.args(["--key-env", "MAS_TEST_ACCOUNT", "--api-url", &server.uri()]);
    let output = worker.env("MAS_TEST_ACCOUNT", API_KEY).output().unwrap();
    let said = stderr(&output);
    assert!(said.contains("the agent changed nothing"), "{said}");
    let asked = server.received_requests().await.unwrap();
    let asked: Vec<Value> = asked.iter().map(|r| r.body_json().unwrap()).collect();
    let brief = asked[0]["messages"][0]["content"].to_string();
    assert!(
        brief.contains("../fixture") && !brief.contains("check.py"),
        "{brief}"
    );
    let result = &asked[1]["messages"][2]["content"][0];
    assert_eq!(result["is_error"], false, "{result}");
    assert!(
        result["content"].as_str().unwrap().contains("def "),
        "{result}"
    );

    // Without the variable there is nothing to start with.
    let mut worker = w.as_("agent-alice");
    worker.args(["run", "worker", "--once", "--harness", "api"]);
    worker.args(["--model", "test-model", "--key-env", "MAS_TEST_ACCOUNT"]);
    let output = worker.output().unwrap();
    assert_eq!(code(&output), 1);
    assert!(
        stderr(&output).contains("MAS_TEST_ACCOUNT"),
        "{}",
        stderr(&output)
    );
}

/// A program that `nohup` has started, or a shell that leaves its children running, goes on
/// when the terminal is closed.
#[tokio::test(flavor = "multi_thread")]
async fn a_hub_started_with_nohup_outlives_the_terminal() {
    let w = World::new().await;
    let mut nohup = Command::new("sh");
    nohup.args(["-c", "trap '' HUP; exec \"$0\" \"$@\""]);
    nohup.arg(env!("CARGO_BIN_EXE_mas")).stdin(Stdio::null());
    let hub = w.serve_by(nohup);
    hub.signal(Signal::SIGHUP);
    for _ in 0..10 {
        w.json(names::ADMIN, &["info"]);
    }
    assert_eq!(hub.stop(), Some(0));
    // Otherwise it ends as with SIGTERM.
    if !hangup_is_ignored() {
        assert_eq!(w.serve().stop_with(Signal::SIGHUP), Some(0));
    }
}

/// Whoever stops a worker, or closes its terminal, gives its task back, and takes its agent
/// along.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_worker_gives_its_task_back() {
    let w = World::new().await;
    let _hub = w.serve();
    w.dir.seed().await.unwrap();
    w.json(
        "owner-alice",
        &["propose", w.dir.proposal().to_str().unwrap()],
    );
    for signal in [Signal::SIGTERM, Signal::SIGHUP] {
        if signal == Signal::SIGHUP && hangup_is_ignored() {
            continue;
        }
        let (worker, agent) = w.worker_with_endless_agent();
        // Like `timeout`, which sends its signal to the process and to its group.
        worker.signal(signal);
        assert_eq!(worker.stop_with(signal), Some(0), "{signal}");
        // Not after its lease has run out, and without an attempt less.
        let task = w.json(names::ADMIN, &["rd", "task", "@leased=false"]);
        assert_eq!(task["envelope"]["attempt"], 0, "{signal}");
        until("the agent ends", || kill(agent, None).is_err());
    }
}

/// Whoever does not want to wait until the hub has taken the task back need not.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_signal_ends_a_process_at_once() {
    let w = World::new().await;
    let hub = w.serve();
    w.dir.seed().await.unwrap();
    w.json(
        "owner-alice",
        &["propose", w.dir.proposal().to_str().unwrap()],
    );
    for (first, second, status) in [
        (Signal::SIGINT, Signal::SIGINT, 130),
        (Signal::SIGHUP, Signal::SIGTERM, 143),
    ] {
        if first == Signal::SIGHUP && hangup_is_ignored() {
            continue;
        }
        let (mut worker, agent) = w.worker_with_endless_agent();
        // It takes connections, but answers nothing, and the worker waits for five seconds.
        hub.signal(Signal::SIGSTOP);
        worker.signal(first);
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(worker.0.try_wait().unwrap(), None);
        let begun = Instant::now();
        assert_eq!(worker.stop_with(second), Some(status));
        assert!(begun.elapsed() < Duration::from_secs(2));
        until("the agent ends", || kill(agent, None).is_err());
        hub.signal(Signal::SIGCONT);
        // Then the lease runs out.
        let free = ["rd", "task", "@leased=false", "--wait", "20s"];
        w.json(names::ADMIN, &free);
    }
}

const ACTORS: [(&str, &[&str]); 4] = [
    (names::FLOW, &["flow"]),
    (names::RUNNER, &["runner"]),
    ("merge-a", &["merge"]),
    ("agent-alice", &["worker", "--harness", "command"]),
];

/// A hub that never comes is no reason to wait for longer than one was told to, whether it
/// has been there before or not.
#[tokio::test(flavor = "multi_thread")]
async fn an_actor_does_not_wait_for_longer_than_it_was_told_to() {
    let w = World::new().await;
    let start = |wait| {
        ACTORS.map(|(principal, run)| {
            let once = ["--once", "--wait", wait];
            // What follows the harness is the agent, which is never needed.
            let agent: &[&str] = if run.len() > 1 { &["--", "true"] } else { &[] };
            w.actor(principal, &[run, &once, agent].concat())
        })
    };
    let begun = Instant::now();
    for (mut actor, log) in start("1s") {
        assert_eq!(actor.0.wait().unwrap().code(), Some(3), "{log:?}");
        let said = std::fs::read_to_string(&log).unwrap();
        for part in ["waiting for the hub at http://127.0.0.1:", "any longer"] {
            assert!(said.contains(part), "{said}");
        }
    }
    let waited = begun.elapsed();
    assert!(waited >= Duration::from_secs(1) && waited < Duration::from_secs(15));

    let hub = w.serve();
    w.dir.seed().await.unwrap();
    // One pass over the rules is all that flow does.
    let mut actors = start("4s").into_iter().skip(1).collect::<Vec<_>>();
    for (_, log) in &actors {
        until("it has joined", || {
            std::fs::read_to_string(log)
                .unwrap()
                .contains(" running as ")
        });
    }
    drop(hub);
    for (actor, log) in &mut actors {
        assert_eq!(actor.0.wait().unwrap().code(), Some(3), "{log:?}");
    }
    assert!(begun.elapsed() < Duration::from_secs(60));
}

/// What it has claimed, it finishes, and says what keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn claimed_work_outlasts_the_wait() {
    let w = World::new().await;
    let hub = w.serve();
    w.dir.seed().await.unwrap();
    let proposal = w.dir.proposal();
    w.json("owner-alice", &["propose", proposal.to_str().unwrap()]);
    let expand = w.dir.world.agents().expand.clone();
    let worker = ["worker", "--once", "--harness", "command", "--"];
    let worker = [&worker[..], &[expand.to_str().unwrap()]].concat();
    let (mut worker, _) = w.actor("agent-alice", &worker);
    assert_eq!(worker.0.wait().unwrap().code(), Some(0));
    let _merge = w.actor("merge-a", &["merge"]);

    // A Python that waits until it may start.
    let dir = w.dir.world.work_dir();
    let (started, go) = (dir.join("started"), dir.join("go"));
    let python = file(
        dir,
        "python",
        &format!(
            "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nexec python3 \"$@\"\n",
            started.display(),
            go.display()
        ),
    );
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&python, mode).unwrap();
    let profile = w.dir.profile_path(names::RUNNER);
    let text = std::fs::read_to_string(&profile).unwrap();
    let python = format!("[runner]\npython = {python:?}");
    std::fs::write(&profile, text.replace("[runner]", &python)).unwrap();

    let (mut runner, log) = w.actor(names::RUNNER, &["runner", "--once", "--wait", "2s"]);
    until("the tests are being run", || started.exists());
    let begun = Instant::now();
    drop(hub);
    std::fs::write(&go, "").unwrap();
    until("it says what it waits for", || {
        let said = std::fs::read_to_string(&log).unwrap();
        said.contains("waiting for the space, to release the request")
    });
    std::thread::sleep(Duration::from_secs(3).saturating_sub(begun.elapsed()));
    assert_eq!(runner.0.try_wait().unwrap(), None);
    let _hub = w.serve();
    assert_eq!(runner.0.wait().unwrap().code(), Some(0));
    // It cannot tell any more whether its key is still good, so another runner is to do it.
    // The lease has not run out.
    let free = ["rd", "verify-request", "@leased=false"];
    assert_eq!(w.json(names::ADMIN, &free)["envelope"]["attempt"], 0);
}
