//! A group of people, their files and their processes.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use mas_core::Step;
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde_json::Value;
use tempfile::TempDir;

pub const A_MINUTE: Duration = Duration::from_secs(60);

/// The files beside this one.
pub fn own_files() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/own_repos")
}

pub fn code(output: &Output) -> i32 {
    output.status.code().unwrap()
}

/// All that a command has printed.
pub fn said(output: &Output) -> String {
    [&output.stdout[..], &output.stderr[..]]
        .map(String::from_utf8_lossy)
        .concat()
}

/// A child that does not outlive the test.
struct Running {
    name: String,
    child: Child,
}

impl Running {
    /// Kills it as a crash would. What it has started has to notice by itself.
    fn crash(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn stop(mut self) {
        let pid = Pid::from_raw(self.child.id().try_into().unwrap());
        kill(pid, Signal::SIGTERM).unwrap();
        let status = self.child.wait().unwrap();
        assert_eq!(status.code(), Some(0), "{}", self.name);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Asks first, so that an actor ends what it has started itself.
        if let Ok(pid) = self.child.id().try_into() {
            let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Group {
    /// Has their repositories, kits and scripted agents.
    files: PathBuf,
    // Before the directory they work in.
    actors: Vec<Running>,
    hub: Option<Running>,
    /// What commands have in their environment besides.
    pub env: BTreeMap<String, String>,
    /// Everything that any command has printed.
    printed: RefCell<Vec<u8>>,
    dir: TempDir,
}

impl Group {
    /// The people's repositories, and nothing of MAS.
    pub fn new() -> Self {
        Self::with(own_files())
    }

    /// The same with other files than those beside this one.
    pub fn with(files: PathBuf) -> Self {
        let g = Self::empty(files);
        for realm in ["catalog", "invoice", "shop"] {
            g.repository(realm, &format!("repos/{realm}"));
        }
        g
    }

    /// No repositories yet.
    pub fn empty(files: PathBuf) -> Self {
        Group {
            files,
            actors: Vec::new(),
            hub: None,
            env: BTreeMap::new(),
            printed: RefCell::default(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// One of the files that the group was made with.
    pub fn given(&self, path: &str) -> PathBuf {
        self.files.join(path)
    }

    /// Without symbolic links, as the commands print it.
    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.root().join(path)
    }

    pub fn git(&self, args: &[&str]) -> String {
        let mut git = Command::new("git");
        git.current_dir(self.root())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=dev",
                "-c",
                "user.email=dev@example.invalid",
            ])
            .args(args);
        let output = git.output().unwrap();
        assert!(output.status.success(), "git {args:?}: {}", said(&output));
        String::from_utf8(output.stdout).unwrap()
    }

    /// Makes the bare repository `git/NAME.git` with one commit from the directory `like` of the
    /// files that the group was made with.
    pub fn repository(&self, name: &str, like: &str) {
        let (from, to) = (self.given(like), format!("src/{name}"));
        copy(&from, &self.path(&to));
        self.git(&["-c", "init.defaultBranch=main", "init", "-q", &to]);
        self.git(&["-C", &to, "add", "-A"]);
        self.git(&["-C", &to, "commit", "-qm", "First version"]);
        self.git(&["clone", "-q", "--bare", &to, &format!("git/{name}.git")]);
    }

    /// Somebody commits a file to main by hand.
    pub fn commit(&self, realm: &str, file: &str, text: &str) {
        let path = self.path(&format!("src/{realm}/{file}"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        self.commit_all(realm);
    }

    /// Somebody commits everything in the working copy to main.
    pub fn commit_all(&self, realm: &str) {
        let (copy, repo) = (
            format!("src/{realm}"),
            self.path(&format!("git/{realm}.git")),
        );
        self.git(&["-C", &copy, "add", "-A"]);
        self.git(&["-C", &copy, "commit", "-qm", "By hand"]);
        self.git(&["-C", &copy, "push", "-q", repo.to_str().unwrap(), "main"]);
    }

    pub fn file_on_main(&self, realm: &str, file: &str) -> String {
        let repo = format!("git/{realm}.git");
        self.git(&["-C", &repo, "show", &format!("main:{file}")])
    }

    /// The mode of an entry on main and what it is: `120000 blob` for a symbolic link.
    pub fn kind_on_main(&self, realm: &str, path: &str) -> String {
        let repo = format!("git/{realm}.git");
        let line = self.git(&["-C", &repo, "ls-tree", "main", path]);
        let words: Vec<&str> = line.split_whitespace().take(2).collect();
        words.join(" ")
    }

    /// The commit main is at.
    pub fn head_of(&self, realm: &str) -> String {
        let repo = format!("git/{realm}.git");
        self.git(&["-C", &repo, "rev-parse", "main"]).trim().into()
    }

    /// Puts a script into a repository that git runs there, `update` before main is moved.
    pub fn hook(&self, realm: &str, name: &str, script: &str) {
        let hooks = self.path(&format!("git/{realm}.git/hooks"));
        std::fs::create_dir_all(&hooks).unwrap();
        write_script(&hooks.join(name), script);
    }

    /// The owner sets main back to a commit.
    pub fn put_back(&self, realm: &str, commit: &str) {
        let repo = format!("git/{realm}.git");
        self.git(&["-C", &repo, "update-ref", "refs/heads/main", commit]);
    }

    /// Somebody makes keys at home. Returns the public halves.
    pub fn own_keys(&self, person: &str) -> BTreeMap<String, String> {
        std::fs::create_dir(self.path(person)).unwrap();
        ["owner", "agent"]
            .map(|role| {
                let file = format!("{person}/{role}.json");
                let made = self.ok_json(&["key", "new", &file]);
                let shown = self.ok_json(&["key", "show", &file]);
                assert_eq!(made, shown);
                assert_eq!(made["file"], self.path(&file).to_str().unwrap());
                (role.to_owned(), made["public"].as_str().unwrap().to_owned())
            })
            .into()
    }

    pub fn write_manifest(&self, ben: &BTreeMap<String, String>) {
        let port = free_port();
        let at = self.root();
        let at = at.display();
        let (owner, agent) = (&ben["owner"], &ben["agent"]);
        let text = format!(
            r#"
space_id = "acme-dev"
trust_domain = "acme"
[hub]
url = "http://127.0.0.1:{port}"
listen = "127.0.0.1:{port}"
[[people]]
name = "ann"
[[people]]
name = "ben"
owner_key = {{ public = "{owner}", file = "{at}/ben/owner.json" }}
agent_key = {{ public = "{agent}", file = "{at}/ben/agent.json" }}
[[realms]]
name = "catalog"
owner = "ann"
repo = "{at}/git/catalog.git"
source_paths = ["prices/**", "contract/**"]
provides = ["price"]
[[realms]]
name = "invoice"
owner = "ann"
repo = "{at}/git/invoice.git"
consumes = ["price"]
[realms.policy]
min_green_runs = 3
[[realms]]
name = "shop"
owner = "ben"
repo = "{at}/git/shop.git"
consumes = ["price"]
[contracts.price]
file = "contract/price.json"
"#
        );
        std::fs::write(self.path("space.toml"), text).unwrap();
    }

    /// The same group without contracts, for work that comes as tickets. `github` is what the
    /// manifest says under `[github]`. The issues of `acme/catalog` and `acme/shop` are about the
    /// realms of these names.
    pub fn write_ticket_manifest(&self, ben: &BTreeMap<String, String>, github: &str) {
        self.write_manifest(ben);
        self.replace("space.toml", "consumes = [\"price\"]\n", "");
        self.replace("space.toml", "provides = [\"price\"]\n", "");
        let contract = "[contracts.price]\nfile = \"contract/price.json\"\n";
        self.replace("space.toml", contract, "");
        self.with_github(github);
    }

    /// Adds GitHub to the manifest.
    pub fn with_github(&self, github: &str) {
        let table = format!("[github]\n{github}\n[[people]]\nname = \"ann\"");
        self.replace("space.toml", "[[people]]\nname = \"ann\"", &table);
        for realm in ["catalog", "shop"] {
            let name = format!("name = \"{realm}\"\n");
            let more = format!("{name}github = \"acme/{realm}\"\n");
            self.replace("space.toml", &name, &more);
        }
    }

    pub fn append(&self, file: &str, more: &str) {
        let path = self.path(file);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}\n{more}")).unwrap();
    }

    /// Changes a file, in which there has to be something to change.
    pub fn replace(&self, file: &str, from: &str, to: &str) {
        let path = self.path(file);
        let text = std::fs::read_to_string(&path).unwrap();
        let changed = text.replace(from, to);
        assert_ne!(text, changed, "{file} has no {from:?}");
        std::fs::write(&path, changed).unwrap();
    }

    /// Lets the hub offer a task again without the usual pause after a failed attempt.
    pub fn retry_at_once(&self) {
        let (usual, fast) = ("backoff_base_ms = 1000", "backoff_base_ms = 10");
        self.replace("setup/hub/server.toml", usual, fast);
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mas"));
        command
            .current_dir(self.root())
            .env_remove("MAS_PROFILE")
            .env_remove("MAS_GITHUB_TOKEN")
            .env("ANTHROPIC_API_KEY", "must-not-be-passed-on")
            // No test may need the network.
            .env("GOPROXY", "off")
            .envs(&self.env)
            .stdin(Stdio::null())
            .args(args);
        command
    }

    pub fn mas(&self, args: &[&str]) -> Output {
        let output = self.command(args).output().unwrap();
        let mut printed = self.printed.borrow_mut();
        printed.write_all(&output.stdout).unwrap();
        printed.write_all(&output.stderr).unwrap();
        output
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let output = self.mas(args);
        assert_eq!(code(&output), 0, "{args:?}: {}", said(&output));
        said(&output)
    }

    pub fn ok_json(&self, args: &[&str]) -> Value {
        let args = [&["--json"], args].concat();
        let output = self.mas(&args);
        assert_eq!(code(&output), 0, "{args:?}: {}", said(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// The principals whose files are somewhere.
    pub fn everybody(&self) -> Vec<String> {
        let names = [
            "admin",
            "flow",
            "runner",
            "merge-catalog",
            "merge-invoice",
            "merge-shop",
            "owner-ann",
            "agent-ann",
            "owner-ben",
            "agent-ben",
        ];
        names.map(String::from).to_vec()
    }

    pub fn profile(&self, principal: &str) -> String {
        let (role, name) = principal.split_once('-').unwrap_or((principal, ""));
        let path = match role {
            "admin" | "flow" => format!("setup/operator/{role}.toml"),
            "runner" | "bridge" => format!("setup/{role}/{role}.toml"),
            "merge" => format!("setup/merge/{name}/merge.toml"),
            // Where ben may have put his.
            _ if self.path(&format!("{name}/mas")).exists() => format!("{name}/mas/{role}.toml"),
            _ => format!("setup/people/{name}/{role}.toml"),
        };
        assert!(self.path(&path).exists(), "{path}");
        path
    }

    pub fn run(&self, principal: &str, args: &[&str]) -> Output {
        let profile = self.profile(principal);
        self.mas(&[&["--profile", &profile], args].concat())
    }

    /// Starts a command with a directory for temporary files, sends SIGINT once `running` is
    /// there, and waits for its end.
    pub fn interrupt(&self, principal: &str, args: &[&str], temp: &Path, running: &Path) -> Output {
        let profile = self.profile(principal);
        let mut command = self.command(&[&["--profile", &profile], args].concat());
        command.env("TMPDIR", temp).stdout(Stdio::piped());
        let child = command.stderr(Stdio::piped()).spawn().unwrap();
        let pid = Pid::from_raw(child.id().try_into().unwrap());
        let deadline = Instant::now() + A_MINUTE;
        while !running.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        kill(pid, Signal::SIGINT).unwrap();
        child.wait_with_output().unwrap()
    }

    pub fn json(&self, principal: &str, args: &[&str]) -> Value {
        let profile = self.profile(principal);
        self.ok_json(&[&["--profile", &profile], args].concat())
    }

    /// Has a principal do something to the space that no command is meant for.
    pub fn step(&self, principal: &str, step: &Step) -> Value {
        let profile = self.profile(principal);
        let mut command = self.command(&["--json", "--profile", &profile, "step"]);
        let command = command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let step = serde_json::to_vec(step).unwrap();
        child.stdin.take().unwrap().write_all(&step).unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(code(&output), 0, "{}", said(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// Starts the hub, again if it runs.
    pub fn serve(&mut self) {
        if let Some(hub) = self.hub.take() {
            hub.stop();
        }
        let mut serve = self.command(&[
            "serve",
            "--config",
            "setup/hub/server.toml",
            "--print-ready",
        ]);
        serve.stdout(Stdio::piped()).stderr(self.log("hub"));
        let mut child = serve.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        self.hub = Some(Running {
            name: "hub".into(),
            child,
        });
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        assert!(line.starts_with("ready http://127.0.0.1:"), "{line:?}");
    }

    fn log(&self, name: &str) -> std::fs::File {
        let path = self.path(&format!("{name}.log"));
        let mut options = std::fs::File::options();
        options.create(true).append(true).open(path).unwrap()
    }

    /// What an actor has said so far.
    pub fn log_of(&self, principal: &str) -> String {
        std::fs::read_to_string(self.path(&format!("{principal}.log"))).unwrap()
    }

    fn actor(&mut self, principal: &str, args: &[&str]) {
        let profile = self.profile(principal);
        let mut run = self.command(&[&["--profile", &profile, "run"], args].concat());
        let (stdout, stderr) = (self.log(principal), self.log(principal));
        let child = run.stdout(stdout).stderr(stderr).spawn().unwrap();
        self.actors.push(Running {
            name: principal.into(),
            child,
        });
    }

    pub fn start(&mut self, principals: &[&str]) {
        for principal in principals {
            let actor = principal.split('-').next().unwrap();
            self.actor(principal, &[actor]);
        }
    }

    /// Adds a program to `agents` for one test.
    pub fn agent(&self, name: &str, script: &str) {
        let dir = self.path("agents");
        if dir.is_symlink() {
            std::fs::remove_file(&dir).unwrap();
        }
        if !dir.exists() {
            copy(&self.given("agents"), &dir);
        }
        write_script(&dir.join(format!("{name}.sh")), script);
    }

    /// A worker with these programs of `agents`, by role.
    pub fn worker_with(&mut self, person: &str, programs: &[(&str, &str)]) {
        // By relative paths, though they start in a checkout elsewhere.
        let link = self.path("agents");
        if !link.exists() {
            std::os::unix::fs::symlink(self.given("agents"), &link).unwrap();
        }
        let mut args = vec!["worker".to_owned(), "--harness".into(), "command".into()];
        for (role, program) in programs {
            args.extend([format!("--{role}"), format!("agents/{program}.sh")]);
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.actor(&format!("agent-{person}"), &args);
    }

    /// A worker with the scripted agents for these roles.
    pub fn worker(&mut self, person: &str, roles: &[&str]) {
        let programs: Vec<(&str, &str)> = roles.iter().map(|r| (*r, *r)).collect();
        self.worker_with(person, &programs);
    }

    /// Kills an actor with SIGKILL.
    pub fn crash(&mut self, principal: &str) {
        let at = self.actors.iter().position(|a| a.name == principal);
        self.actors.remove(at.unwrap()).crash();
    }

    /// Kills the hub with SIGKILL. The others go on.
    pub fn crash_hub(&mut self) {
        self.hub.take().unwrap().crash();
    }

    pub fn stop_actors(&mut self) {
        for actor in self.actors.drain(..) {
            actor.stop();
        }
    }

    pub fn until(&mut self, what: &str, limit: Duration, done: impl Fn(&Group) -> bool) {
        let deadline = Instant::now() + limit;
        while !done(self) {
            let mut ended = Vec::new();
            for actor in &mut self.actors {
                if actor.child.try_wait().unwrap().is_some() {
                    ended.push(actor.name.clone());
                }
            }
            assert!(ended.is_empty(), "{ended:?} ended\n{}", logs(&self.root()));
            assert!(
                Instant::now() < deadline,
                "waiting: {what}\n{}",
                logs(&self.root())
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// No token and no private key was printed or logged.
    pub fn nothing_has_leaked(&self) {
        let mut all = String::from_utf8_lossy(&self.printed.borrow()).into_owned();
        all.push_str(&logs(&self.root()));
        for (name, value) in &self.env {
            assert!(!name.ends_with("_TOKEN") || !all.contains(value), "{name}");
        }
        let mut secrets = 0;
        let mut dirs = vec![self.root()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if path.is_symlink() || name == "src" || name == "git" {
                    continue;
                } else if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let toml = text.parse::<toml::Table>().unwrap_or_default();
                let json = serde_json::from_str::<Value>(&text).unwrap_or_default();
                let token = toml.get("token").and_then(|t| t.as_str());
                let secret = json.get("secret").and_then(|s| s.as_str());
                for secret in token.into_iter().chain(secret) {
                    assert!(secret.len() >= 32, "{}", path.display());
                    assert!(!all.contains(secret), "{}", path.display());
                    secrets += 1;
                }
            }
        }
        assert!(secrets >= 15, "{secrets}");
    }
}

/// Outside of the range from which systems choose by themselves: a hub that is down must find its
/// port free when it comes back.
pub fn free_port() -> u16 {
    loop {
        let mut random = [0; 2];
        getrandom::getrandom(&mut random).unwrap();
        let port = 15_000 + u16::from_le_bytes(random) % 15_000;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

fn write_script(path: &Path, script: &str) {
    std::fs::write(path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    std::fs::set_permissions(path, PermissionsExt::from_mode(0o755)).unwrap();
}

fn logs(dir: &Path) -> String {
    let mut text = String::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "log") {
            let log = std::fs::read_to_string(&path).unwrap_or_default();
            text.push_str(&format!("== {}\n{log}\n", path.display()));
        }
    }
    text
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap();
        if path.is_dir() && name != "__pycache__" {
            copy(&path, &to.join(name));
        } else if path.is_file() {
            std::fs::copy(&path, to.join(name)).unwrap();
        }
    }
}
