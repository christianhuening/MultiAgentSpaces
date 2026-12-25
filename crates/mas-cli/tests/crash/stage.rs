//! The demo world with every participant in a process of its own, and the means to hurt
//! them.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use mas_cli::process::tail;
use mas_cli::world::{Pace, WorldDir, WorldOptions};
use mas_cli::{Participant, Profile, Proposal, Span};
use mas_core::{Event, EventKind, Space, SpaceError, Template};
use mas_demo::{names, repo_fixtures_dir};
use mas_vocab::{Kind, Typed};
use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use tempfile::TempDir;

/// Longest wait for anything. Only reached if something is wrong.
pub const PATIENCE: Duration = Duration::from_secs(180);
/// How long a process may take to end when asked to.
const GRACE: Duration = Duration::from_secs(20);
const LOOK: Duration = Duration::from_millis(20);

pub const HUB: &str = "hub";
pub const REALMS: [&str; 4] = ["a", "b", "c", "d"];

/// Everybody but the hub.
pub fn actors() -> Vec<String> {
    let mut all = vec![names::FLOW.to_owned(), names::RUNNER.to_owned()];
    all.extend(REALMS.map(names::merge_actor));
    all.extend(mas_demo::PERSONS.map(names::agent));
    all
}

/// The name of a second process of the same participant.
pub fn second(name: &str) -> String {
    format!("{name}+2")
}

/// A port outside the range from which systems choose by themselves: a hub that is down
/// must find its port free when it comes back.
fn port() -> SocketAddr {
    static GIVEN: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());
    loop {
        let random = getrandom_u16();
        let at = SocketAddr::from((Ipv4Addr::LOCALHOST, 15_000 + random % 15_000));
        if TcpListener::bind(at).is_ok() && GIVEN.lock().unwrap().insert(at.port()) {
            return at;
        }
    }
}

fn getrandom_u16() -> u16 {
    let mut bytes = [0; 2];
    getrandom::getrandom(&mut bytes).unwrap();
    u16::from_le_bytes(bytes)
}

/// How a world is set up.
#[derive(Clone)]
pub struct Setup {
    /// How long everything stays claimed without renewal.
    pub lease: Duration,
    /// Who works through a [`Gate`]: the workers of these persons, in front of their
    /// agents, and the runner, in front of its Python.
    pub gated: Vec<&'static str>,
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            lease: Duration::from_secs(3),
            gated: Vec::new(),
        }
    }
}

/// Stands in front of a program and tells when it is started for the first time, the
/// second and so on, and can make it wait.
#[derive(Clone)]
pub struct Gate(PathBuf);

impl Gate {
    fn file(&self, what: &str, n: usize) -> PathBuf {
        let name = self.0.file_name().unwrap().to_str().unwrap();
        self.0.with_file_name(format!("{name}.{what}.{n}"))
    }

    /// A program that passes the gate and then becomes `program`. Its wait is limited, so
    /// that a test that fails leaves nothing behind for long.
    fn before(&self, program: &Path, suffix: &str) -> PathBuf {
        let (gate, program) = (self.0.to_str().unwrap(), program.to_str().unwrap());
        let path = PathBuf::from(format!("{gate}-{suffix}"));
        let text = format!(
            "#!/bin/sh\nn=1\nwhile ! mkdir '{gate}.begun.'$n; do n=$((n+1)); done 2>/dev/null\n\
             echo $$ > '{gate}.begun.'$n/pid\ni=0\nwhile [ -e '{gate}.hold.'$n ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); \
             done\nexec '{program}' \"$@\"\n"
        );
        script(&path, &text);
        path
    }

    /// Makes the `n`-th start wait.
    pub fn hold(&self, n: usize) {
        std::fs::write(self.file("hold", n), "").unwrap();
    }

    pub fn let_go(&self, n: usize) {
        std::fs::remove_file(self.file("hold", n)).unwrap();
    }

    /// How often it has been passed or tried so far.
    pub fn count(&self) -> usize {
        (1..)
            .take_while(|n| self.file("begun", *n).exists())
            .count()
    }

    /// Waits for the `n`-th start and returns the process.
    pub async fn begun(&self, n: usize) -> i32 {
        let deadline = Instant::now() + PATIENCE;
        let pid = self.file("begun", n).join("pid");
        loop {
            let text = std::fs::read_to_string(&pid).unwrap_or_default();
            if text.ends_with('\n') {
                return text.trim().parse().unwrap();
            }
            assert!(Instant::now() < deadline, "{:?} was not started", self.0);
            tokio::time::sleep(LOOK).await;
        }
    }
}

pub struct Stage {
    pub world: WorldDir,
    pub dir: PathBuf,
    /// Takes part as admin, to look only.
    pub observer: Participant,
    pub setup: Setup,
    running: BTreeMap<String, Child>,
    /// Last, so that everything has ended before the files go.
    _temp: TempDir,
}

fn signal(pid: u32, signal: Signal) {
    let pid = i32::try_from(pid).unwrap();
    assert!(pid > 1);
    // It may have ended already.
    let _ = kill(Pid::from_raw(pid), signal);
}

fn signal_group(pid: u32, signal: Signal) {
    let pid = i32::try_from(pid).unwrap();
    assert!(pid > 1);
    let _ = killpg(Pid::from_raw(pid), signal);
}

/// Changes a profile.
fn tune(path: &Path, change: impl FnOnce(&mut Profile)) {
    let mut profile = Profile::load(path).unwrap();
    change(&mut profile);
    std::fs::remove_file(path).unwrap();
    profile.save(path).unwrap();
}

fn find(program: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    let mut found = std::env::split_paths(&path).map(|dir| dir.join(program));
    found.find(|path| path.is_file()).unwrap()
}

fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Stage {
    /// A hub with the starting state of the scenario, and nobody else.
    pub async fn open(setup: Setup) -> Self {
        let temp = tempfile::Builder::new().prefix("crash-").tempdir().unwrap();
        // Paths are compared with what processes report.
        let dir = temp.path().canonicalize().unwrap().join("world");
        let span = |ms| Span(Duration::from_millis(ms));
        let options = WorldOptions {
            language: Default::default(),
            fixtures: repo_fixtures_dir(),
            listen: port(),
            pace: Some(Pace {
                lease: Span(setup.lease),
                stall_after: span(60_000),
                poll: span(500),
                backoff_ms: 100,
            }),
            worker: Default::default(),
        };
        let world = WorldDir::create(&dir, &options).await.unwrap();
        for name in ["logs", "tmp", "pushes", "gates"] {
            std::fs::create_dir(dir.join(name)).unwrap();
        }
        for realm in REALMS {
            tune(&world.profile_path(&names::merge_actor(realm)), |profile| {
                profile.merge.reconcile_every = Some(span(1_000));
            });
        }
        if setup.gated.contains(&names::RUNNER) {
            let gate = Gate(dir.join("gates").join(names::RUNNER));
            let python = gate.before(&find("python3"), "python");
            tune(&world.profile_path(names::RUNNER), |profile| {
                profile.runner.python = Some(python);
            });
        }
        let observer = world.participant(names::ADMIN).unwrap();
        let mut stage = Stage {
            world,
            dir,
            observer,
            setup,
            running: BTreeMap::new(),
            _temp: temp,
        };
        REALMS.iter().for_each(|realm| stage.watch_pushes(realm));
        stage.start(HUB);
        stage.world.seed().await.unwrap();
        stage
    }

    /// The same with everybody at work on the change.
    pub async fn busy(setup: Setup) -> Self {
        let mut stage = Self::open(setup).await;
        actors().iter().for_each(|name| stage.start(name));
        stage.propose().await;
        stage
    }

    pub async fn propose(&self) {
        let alice = self.world.participant(&names::owner("alice")).unwrap();
        let proposal = Proposal::load(&self.world.proposal()).unwrap();
        proposal.submit(alice.space(), "dev").await.unwrap();
    }

    /// The gate in front of the agent of a person or the runner's Python; see
    /// [`Setup::gated`].
    pub fn gate(&self, who: &str) -> Gate {
        Gate(self.dir.join("gates").join(who))
    }

    // --- processes ---

    pub fn log(&self, name: &str) -> PathBuf {
        self.dir.join("logs").join(format!("{name}.log"))
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mas"));
        command
            .env_remove("MAS_PROFILE")
            .env("TMPDIR", self.dir.join("tmp"))
            // So that nobody outlives the test, whatever becomes of it.
            .stdin(Stdio::piped())
            .process_group(0);
        if name == HUB {
            command.args(["serve", "--print-ready", "--until-stdin-closes", "--config"]);
            command.arg(self.world.server_config());
            return command;
        }
        let principal = name.split('+').next().unwrap();
        let profile = self.world.profile_path(principal);
        command.arg("--profile").arg(profile).arg("run");
        let actor = match principal.split('-').next().unwrap() {
            "agent" => "worker",
            other => other,
        };
        command.args([actor, "--until-stdin-closes"]);
        if let Some(person) = principal.strip_prefix("agent-") {
            command.args(["--harness", "command"]);
            let agents = self.world.world.agents();
            for (role, honest) in [
                ("expand", &agents.expand),
                ("adapt", &agents.adapt),
                ("contract", &agents.contract),
            ] {
                command.arg(format!("--{role}"));
                if self.setup.gated.contains(&person) {
                    command.arg(self.gate(person).before(honest, role));
                } else {
                    command.arg(honest);
                }
            }
        }
        command
    }

    /// Starts the process `name`: `hub`, or a principal, perhaps with [`second`].
    pub fn start(&mut self, name: &str) {
        let command = self.command(name);
        self.spawn(name, command);
    }

    /// Starts an actor that ends after one piece of work.
    pub fn start_once(&mut self, name: &str) {
        let mut command = self.command(name);
        command.arg("--once");
        self.spawn(name, command);
    }

    fn spawn(&mut self, name: &str, mut command: Command) {
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.log(name))
            .unwrap();
        command.stderr(log.try_clone().unwrap());
        if name == HUB {
            command.stdout(Stdio::piped());
        } else {
            command.stdout(log);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take();
        let before = self.running.insert(name.into(), child);
        assert!(before.is_none(), "{name} is running already");
        if let Some(stdout) = stdout {
            let mut line = String::new();
            BufReader::new(stdout).read_line(&mut line).unwrap();
            let log = self.log(name);
            assert!(line.starts_with("ready http://"), "{}", tail(&log, 20));
        }
    }

    /// SIGKILL to the process alone, as a crash or the kernel's memory killer would do it.
    /// What it had started has to notice by itself.
    pub fn kill(&mut self, name: &str) {
        let mut running = self.running.remove(name).unwrap();
        running.kill().unwrap();
        running.wait().unwrap();
    }

    pub fn restart(&mut self, name: &str) {
        self.kill(name);
        self.start(name);
    }

    /// Stops a process and its helpers in its group, as when a laptop is closed.
    pub fn freeze(&self, name: &str) {
        signal_group(self.running[name].id(), Signal::SIGSTOP);
    }

    pub fn thaw(&self, name: &str) {
        signal_group(self.running[name].id(), Signal::SIGCONT);
    }

    pub fn names(&self) -> Vec<String> {
        self.running.keys().cloned().collect()
    }

    /// Fails if a process has ended that was not asked to.
    pub fn check_alive(&mut self) {
        for (name, running) in &mut self.running {
            if let Some(status) = running.try_wait().unwrap() {
                panic!("{name} ended with {status}");
            }
        }
    }

    pub fn ask_to_end(&self, name: &str) {
        signal(self.running[name].id(), Signal::SIGTERM);
    }

    /// Asks a process to stop and waits for its end.
    pub fn stop(&mut self, name: &str) -> ExitStatus {
        self.ask_to_end(name);
        self.ended(name)
    }

    /// Waits for the end of a process that has been asked to stop or ends by itself.
    pub fn ended(&mut self, name: &str) -> ExitStatus {
        let deadline = Instant::now() + GRACE;
        let running = self.running.get_mut(name).unwrap();
        loop {
            if let Some(status) = running.try_wait().unwrap() {
                self.running.remove(name);
                return status;
            }
            assert!(Instant::now() < deadline, "{name} does not stop");
            std::thread::sleep(LOOK);
        }
    }

    /// Stops all actors at once and then the hub. None may complain.
    pub fn stop_all(&mut self) {
        let actors: Vec<_> = self.names().into_iter().filter(|n| n != HUB).collect();
        actors.iter().for_each(|name| self.ask_to_end(name));
        for name in actors.iter().map(String::as_str).chain([HUB]) {
            if name == HUB {
                self.ask_to_end(name);
            }
            let status = self.ended(name);
            assert!(status.success(), "{name} ended with {status}");
        }
    }

    /// Waits until a process has written a line with `text` to its log.
    pub async fn logged(&mut self, name: &str, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        let log = self.log(name);
        while !std::fs::read_to_string(&log).unwrap().contains(text) {
            self.check_alive();
            assert!(Instant::now() < deadline, "{name} never says {text:?}");
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Processes that belong to this world, but are none of the running ones and not in
    /// the group of one: process id and command line.
    pub fn strays(&self) -> Vec<(i32, String)> {
        let ours: HashSet<i32> = self
            .running
            .values()
            .map(|r| i32::try_from(r.id()).unwrap())
            .collect();
        let of_world = self.processes();
        let strays = of_world.into_iter().filter(|p| !ours.contains(&p.group));
        strays.map(|p| (p.id, p.args)).collect()
    }

    fn processes(&self) -> Vec<Found> {
        let dir = self.dir.to_str().unwrap();
        let out = Command::new("ps")
            .args(["-axww", "-o", "pid=,pgid=,args="])
            .output();
        let out = String::from_utf8_lossy(&out.unwrap().stdout).into_owned();
        let mut found = Vec::new();
        for line in out.lines() {
            let mut words = line.split_whitespace();
            let id: i32 = words.next().unwrap().parse().unwrap();
            let group: i32 = words.next().unwrap().parse().unwrap();
            // Where there is no /proc, the command line has to do.
            let of_this = |file: &str| {
                let file = std::fs::read(format!("/proc/{id}/{file}"));
                file.is_ok_and(|text| String::from_utf8_lossy(&text).contains(dir))
            };
            let cwd = std::fs::read_link(format!("/proc/{id}/cwd"));
            if line.contains(dir) || of_this("environ") || cwd.is_ok_and(|c| c.starts_with(dir)) {
                let args = words.collect::<Vec<_>>().join(" ");
                found.push(Found { id, group, args });
            }
        }
        found
    }

    /// Waits until everything is gone that killed processes have left behind.
    pub async fn no_strays(&self) {
        let deadline = Instant::now() + GRACE;
        loop {
            let left = self.strays();
            if left.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "left behind: {left:#?}");
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Waits until a process is gone that a killed one had started.
    pub async fn gone(&self, pid: i32) {
        let deadline = Instant::now() + GRACE;
        while self.strays().iter().any(|(stray, _)| *stray == pid) {
            assert!(Instant::now() < deadline, "process {pid} lives on");
            tokio::time::sleep(LOOK).await;
        }
    }

    // --- pushes ---

    /// Has the realm's repository keep a history of its branches, and makes it stop pushes
    /// to main on request. See [`Self::hold`].
    fn watch_pushes(&self, realm: &str) {
        let repo = self.repo(realm);
        let set = Command::new("git")
            .arg("--git-dir")
            .arg(&repo)
            .args(["config", "core.logAllRefUpdates", "true"])
            .status();
        assert!(set.unwrap().success());
        let at = self.dir.join("pushes");
        let at = at.to_str().unwrap();
        // Hooks run on the side of the repository, so the merge actor's git has no say. They
        // write something, as opening a file alone does not change its time.
        let update = format!(
            "#!/bin/sh\n[ \"$1\" = refs/heads/main ] || exit 0\necho >> '{at}/{realm}.before.'\"$3\"\n\
             while [ -e '{at}/{realm}.hold-before' ]; do sleep 0.02; done\n\
             [ ! -e '{at}/{realm}.refuse' ]\n"
        );
        let received = format!(
            "#!/bin/sh\nwhile read -r old new ref; do\n\
             [ \"$ref\" = refs/heads/main ] || continue\necho >> '{at}/{realm}.after.'\"$new\"\n\
             while [ -e '{at}/{realm}.hold-after' ]; do sleep 0.02; done\ndone\n"
        );
        let hooks = repo.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        script(&hooks.join("update"), &update);
        script(&hooks.join("post-receive"), &received);
    }

    pub fn repo(&self, realm: &str) -> PathBuf {
        self.dir.join(format!("repos/{realm}.git"))
    }

    fn push_file(&self, realm: &str, what: &str) -> PathBuf {
        self.dir.join(format!("pushes/{realm}.{what}"))
    }

    /// Makes pushes to main wait: `hold-before` the branch moves, `hold-after` it has
    /// moved, but before the pusher learns of it. `refuse` turns them down.
    pub fn hold(&self, realm: &str, what: &str) {
        std::fs::write(self.push_file(realm, what), "").unwrap();
    }

    pub fn let_go(&self, realm: &str, what: &str) {
        std::fs::remove_file(self.push_file(realm, what)).unwrap();
    }

    /// Commits for which a push to main has got as far as `before` or `after` the move, and
    /// when it did so for the last time.
    pub fn pushes(&self, realm: &str, when: &str) -> BTreeMap<String, std::time::SystemTime> {
        let prefix = format!("{realm}.{when}.");
        let files = std::fs::read_dir(self.dir.join("pushes")).unwrap();
        files
            .filter_map(|file| {
                let file = file.unwrap();
                let name = file.file_name().into_string().unwrap();
                let commit = name.strip_prefix(&prefix)?.to_owned();
                Some((commit, file.metadata().unwrap().modified().unwrap()))
            })
            .collect()
    }

    /// Waits for the `n`-th push to main of a realm.
    pub async fn pushed(&mut self, realm: &str, when: &str, n: usize) {
        let deadline = Instant::now() + PATIENCE;
        while self.pushes(realm, when).len() < n {
            self.check_alive();
            assert!(Instant::now() < deadline, "no push {n} to {realm}");
            tokio::time::sleep(LOOK).await;
        }
    }

    pub fn git(&self, realm: &str, args: &[&str]) -> String {
        let mut git = Command::new("git");
        let output = git.arg("--git-dir").arg(self.repo(realm)).args(args);
        let output = output.output().unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git {args:?}: {error}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub fn head(&self, realm: &str) -> String {
        self.git(realm, &["rev-parse", "refs/heads/main"])
    }

    // --- the space ---

    /// Waits for the first event about tuples of a kind that `is` accepts, whether it is
    /// past or to come. Outages of the hub are waited out.
    pub async fn event<T: Kind>(
        &mut self,
        what: &str,
        mut is: impl FnMut(&Event, &Typed<T>) -> bool,
    ) -> (Event, Typed<T>) {
        let template = Template::new("dev", T::KIND);
        let deadline = Instant::now() + PATIENCE;
        let mut from = 0;
        loop {
            let wait = Duration::from_millis(if from == 0 { 0 } else { 200 });
            match self
                .observer
                .space()
                .events(&template, from, 1_000, wait)
                .await
            {
                Ok(batch) => {
                    for event in batch.events {
                        let item = Typed::<T>::try_from(event.tuple.clone()).unwrap();
                        if is(&event, &item) {
                            return (event, item);
                        }
                    }
                    from = batch.next_rev;
                }
                Err(SpaceError::Unavailable { .. }) => {}
                Err(e) => panic!("{what}: {e}"),
            }
            self.check_alive();
            assert!(Instant::now() < deadline, "waiting: {what}");
        }
    }

    /// Waits until a tuple of a kind is claimed for the first time.
    pub async fn claimed<T: Kind>(&mut self, is: impl Fn(&T) -> bool) -> (Event, Typed<T>) {
        let what = format!("claim of a {}", T::KIND);
        let claimed = |e: &Event, t: &Typed<T>| e.kind == EventKind::Claimed && is(&t.item);
        self.event(&what, claimed).await
    }

    /// All events about tuples of a kind so far.
    pub async fn events<T: Kind>(&self) -> Vec<(Event, Typed<T>)> {
        let template = Template::new("dev", T::KIND);
        let space = self.observer.space();
        let mut from = 0;
        let mut all = Vec::new();
        loop {
            let batch = space.events(&template, from, 1_000, Duration::ZERO).await;
            let batch = batch.unwrap();
            if batch.next_rev == from {
                return all;
            }
            from = batch.next_rev;
            all.extend(batch.events.into_iter().map(|event| {
                let item = Typed::<T>::try_from(event.tuple.clone()).unwrap();
                (event, item)
            }));
        }
    }
}

struct Found {
    id: i32,
    group: i32,
    args: String,
}

impl Drop for Stage {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for entry in std::fs::read_dir(self.dir.join("logs"))
                .into_iter()
                .flatten()
            {
                let path = entry.unwrap().path();
                eprintln!("--- {}\n{}", path.display(), tail(&path, 25));
            }
            if std::env::var_os("MAS_CRASH_KEEP").is_some() {
                let kept = std::env::temp_dir().join(format!("kept-{}", getrandom_u16()));
                let copied = Command::new("cp")
                    .arg("-R")
                    .arg(&self.dir)
                    .arg(&kept)
                    .status();
                eprintln!("world kept as {} ({copied:?})", kept.display());
            }
        }
        for running in self.running.values_mut() {
            signal_group(running.id(), Signal::SIGKILL);
            let _ = running.wait();
        }
    }
}
