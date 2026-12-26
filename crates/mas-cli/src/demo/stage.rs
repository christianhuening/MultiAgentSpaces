//! The processes of the demo and what they need.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mas_demo::names;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::history::{ensure, History, Seen, Stop, Told};
use crate::files::create_private_dir;
use crate::process::{self, is_running, Finished, Process};
use crate::profile::TOKEN_ENV;
use crate::{Error, Participant, Result};

/// How long a process may take to end when asked to.
const GRACE: Duration = Duration::from_secs(10);
/// How long a single command may take.
const COMMAND: Duration = Duration::from_secs(60);
/// How long an agent may live on after its worker was killed.
const GONE: Duration = Duration::from_secs(10);
const HUB_START: Duration = Duration::from_secs(30);
/// Lines of each log shown when the demo fails.
const TAIL: usize = 15;

pub(super) const HUB: &str = "hub";

struct Running {
    process: Process,
    /// Whether it is supposed to end by itself.
    may_end: bool,
}

/// This program, to be started with other arguments.
pub(super) struct Mas {
    program: PathBuf,
    /// For what must not be left behind elsewhere by processes that are killed.
    scratch: PathBuf,
}

impl Mas {
    /// `scratch` is a directory for temporary files.
    pub(super) fn new(scratch: PathBuf) -> Result<Self> {
        let program = std::env::current_exe()
            .map_err(|e| Error::new(format!("cannot find this program: {e}")))?;
        create_private_dir(&scratch)?;
        Ok(Mas { program, scratch })
    }

    fn command(&self, args: Vec<OsString>) -> Command {
        let mut command = process::command(&self.program, args);
        command.env("TMPDIR", &self.scratch);
        // For Go. The services need nothing from elsewhere, and what go.mod names cannot be
        // had there.
        command.env("GOPROXY", "off");
        // Whoever plays with this may have a real one.
        command.env_remove(TOKEN_ENV);
        command
    }

    /// Runs one command to its end and returns its standard output. Fails if the command does.
    pub(super) async fn run(&self, args: Vec<OsString>) -> Result<String> {
        let done = self.try_run(args.clone()).await?;
        if done.status.success() {
            return Ok(done.stdout);
        }
        let args: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
        Err(Error::new(format!(
            "mas {} ended with {}: {}",
            args.join(" "),
            done.status,
            done.stderr.trim()
        )))
    }

    async fn try_run(&self, args: Vec<OsString>) -> Result<Finished> {
        process::run("mas", self.command(args), COMMAND).await
    }
}

/// Where a story has its files.
pub(super) struct Files {
    /// Everything is in here, and the logs will be.
    pub(super) dir: PathBuf,
    /// For `mas serve`.
    pub(super) server_config: PathBuf,
    /// The hub's database.
    pub(super) database: PathBuf,
    /// The bare repositories, by the names of the realms, are in here.
    pub(super) repositories: PathBuf,
    /// The root public key.
    pub(super) root_key: PathBuf,
    /// By principal.
    pub(super) profiles: BTreeMap<String, PathBuf>,
}

impl Files {
    fn profile(&self, principal: &str) -> Result<&PathBuf> {
        let profile = self.profiles.get(principal);
        profile.ok_or_else(|| Error::new(format!("there is no profile of {principal}")))
    }
}

pub(super) struct Stage {
    pub(super) files: Files,
    /// Takes part as admin, to look only: every move is made by a process of whoever makes
    /// it.
    pub(super) observer: Participant,
    pub(super) history: History,
    pub(super) cancel: CancellationToken,
    mas: Mas,
    /// Longest time one step may take.
    pub(super) patience: Duration,
    running: BTreeMap<String, Running>,
    /// All log files, by the process's name.
    logs: BTreeMap<String, PathBuf>,
    /// What the processes of a principal have in their environment, and no others.
    variables: BTreeMap<String, (String, String)>,
}

pub(super) fn args<const N: usize>(list: [&str; N]) -> Vec<OsString> {
    list.map(OsString::from).to_vec()
}

impl Stage {
    /// Nothing runs yet.
    pub(super) fn new(
        files: Files,
        mas: Mas,
        patience: Duration,
        cancel: CancellationToken,
    ) -> Result<Self> {
        create_private_dir(&files.dir.join("logs"))?;
        Ok(Stage {
            observer: Participant::load(files.profile(names::ADMIN)?)?,
            files,
            history: History::default(),
            cancel,
            mas,
            patience,
            running: BTreeMap::new(),
            logs: BTreeMap::new(),
            variables: BTreeMap::new(),
        })
    }

    /// Begins to watch the space. The hub has to be running.
    pub(super) async fn follow(&mut self, verbose: bool) -> Result<()> {
        self.observer.confirm().await?;
        let cancel = self.cancel.child_token();
        self.history = History::follow(&self.observer, verbose, cancel);
        Ok(())
    }

    /// Lets the processes of a principal have a variable, those that are started from now on.
    pub(super) fn give(&mut self, principal: &str, name: &str, value: &str) {
        let variable = (name.to_owned(), value.to_owned());
        self.variables.insert(principal.to_owned(), variable);
    }

    fn log(&mut self, name: &str) -> PathBuf {
        let path = self.files.dir.join("logs").join(format!("{name}.log"));
        self.logs.insert(name.into(), path.clone());
        path
    }

    /// For what must not be left behind elsewhere by processes that are killed.
    pub(super) fn scratch(&self) -> PathBuf {
        self.mas.scratch.clone()
    }

    /// Starts the hub, for the first time or again, and waits until it answers.
    pub(super) async fn start_hub(&mut self) -> Result<()> {
        let mut args = args(["serve", "--print-ready", "--until-stdin-closes", "--config"]);
        args.push(self.files.server_config.clone().into());
        let log = self.log(HUB);
        let start = Process::start_and_read_line(HUB, self.mas.command(args), &log, HUB_START);
        let (process, _) = start.await?;
        let may_end = false;
        let running = Running { process, may_end };
        self.running.insert(HUB.into(), running);
        Ok(())
    }

    /// Starts `mas --profile … run …` as `principal`.
    pub(super) fn start_actor(
        &mut self,
        name: &str,
        principal: &str,
        run: Vec<OsString>,
        may_end: bool,
    ) -> Result<()> {
        let mut all = args(["--profile"]);
        all.push(self.files.profile(principal)?.into());
        all.push("run".into());
        all.extend(run);
        let log = self.log(name);
        let mut command = self.mas.command(all);
        if let Some((name, value)) = self.variables.get(principal) {
            command.env(name, value);
        }
        let process = Process::start(name, command, &log)?;
        let running = Running { process, may_end };
        self.running.insert(name.into(), running);
        Ok(())
    }

    pub(super) fn pid(&self, name: &str) -> Option<u32> {
        self.running.get(name)?.process.pid()
    }

    /// Process ids of all actors, by name, without the hub.
    pub(super) fn actors(&self) -> Vec<(String, Option<u32>)> {
        let actors = self.running.iter().filter(|(name, _)| *name != HUB);
        actors
            .map(|(name, r)| (name.clone(), r.process.pid()))
            .collect()
    }

    /// Kills a process with SIGKILL.
    pub(super) async fn crash(&mut self, name: &str) -> Result<()> {
        match self.running.remove(name) {
            Some(running) => running.process.crash().await,
            None => Err(Error::new(format!("{name} is not running"))),
        }
    }

    /// Kills a worker as a crash would, and waits until its agent is gone, too. Returns the moment
    /// in milliseconds, by the clock that events have as well.
    pub(super) async fn crash_worker(&mut self, name: &str, agent: u32) -> Told<i64> {
        let claim = format!("the agent of {name}, process {agent}, is running");
        ensure(is_running(agent).await, &claim)?;
        self.crash(name).await?;
        let killed = chrono::Utc::now().timestamp_millis();
        let deadline = Instant::now() + GONE;
        while is_running(agent).await {
            let claim = format!("the agent of {name}, process {agent}, ends with its worker");
            ensure(Instant::now() < deadline, &claim)?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(killed)
    }

    /// Stops a process in an orderly way. Fails if it reports an error or takes too long.
    pub(super) async fn stop(&mut self, name: &str) -> Result<()> {
        let Some(running) = self.running.remove(name) else {
            return Ok(());
        };
        match running.process.stop(GRACE).await? {
            Some(status) if status.success() => Ok(()),
            Some(status) => Err(Error::new(format!("{name} ended with {status}"))),
            None => Err(Error::new(format!("{name} did not stop when asked to"))),
        }
    }

    /// Stops everything that still runs, the hub last. Returns what went wrong.
    pub(super) async fn stop_all(&mut self) -> Vec<Error> {
        let hub = self.running.remove(HUB);
        for running in self.running.values_mut() {
            running.process.terminate();
        }
        let mut names: Vec<_> = self.running.keys().cloned().collect();
        self.running.extend(hub.map(|hub| (HUB.to_owned(), hub)));
        names.push(HUB.into());
        let mut errors = Vec::new();
        for name in names {
            errors.extend(self.stop(&name).await.err());
        }
        errors
    }

    /// Fails if a process has ended that should not have.
    fn check(&mut self) -> Told {
        let mut ended = Vec::new();
        for (name, running) in &mut self.running {
            if let Some(status) = running.process.ended()? {
                if !(running.may_end && status.success()) {
                    return Err(Stop::Ended {
                        name: name.clone(),
                        how: status,
                    });
                }
                ended.push(name.clone());
            }
        }
        for name in ended {
            self.running.remove(&name);
        }
        Ok(())
    }

    /// Runs one command of this program to its end and returns its standard output. Fails
    /// if the command does.
    pub(super) async fn command(
        &self,
        principal: Option<&str>,
        args: Vec<OsString>,
    ) -> Result<String> {
        let mut all = Vec::<OsString>::new();
        if let Some(principal) = principal {
            all.push("--profile".into());
            all.push(self.files.profile(principal)?.into());
        }
        all.extend(args);
        self.mas.run(all).await
    }

    /// Exports the evidence for a contract or ticket to a file, as `mas evidence export` does, and
    /// has another process check it that has nothing but the root public key. Returns the file and
    /// what that process has said, as JSON.
    pub(super) async fn prove(&self, name: &str) -> Result<(PathBuf, serde_json::Value)> {
        let bundle = self.files.dir.join("evidence.json");
        let mut export = args(["evidence", "export", name, "-o"]);
        export.push(bundle.clone().into());
        self.command(Some(names::ADMIN), export).await?;
        let mut verify = args(["evidence", "verify", "--json"]);
        verify.push(bundle.clone().into());
        verify.push("--root".into());
        verify.push(self.files.root_key.clone().into());
        let report = self.command(None, verify).await?;
        let report = serde_json::from_str(&report);
        let report = report.map_err(|e| Error::new(format!("mas evidence verify: {e}")))?;
        Ok((bundle, report))
    }

    /// Stops everything and checks the log of the hub. Returns what `mas replay` says.
    pub(super) async fn close(&mut self) -> Result<String> {
        let errors = self.stop_all().await;
        if let Some(error) = errors.into_iter().next() {
            return Err(error);
        }
        let mut replay = args(["replay", "--database"]);
        replay.push(self.files.database.clone().into());
        let replay = self.command(None, replay).await?;
        Ok(replay.trim().to_owned())
    }

    /// Waits until `look` finds what it looks for in the events so far. `on` names the
    /// processes that have to bring it about.
    ///
    /// What was one step in the space arrives here one event after the other, and those about
    /// different kinds of tuples in any order. So `look` has to name everything that is told of it.
    pub(super) async fn until<T>(
        &mut self,
        what: &str,
        on: &[&str],
        look: impl Fn(&Seen) -> Option<T>,
    ) -> Told<T> {
        let begun = Instant::now();
        let deadline = begun + self.patience;
        let mut minutes = 0;
        let history = self.history.clone();
        loop {
            let news = history.news();
            let seen = history.so_far();
            if let Some(found) = look(&seen) {
                return Ok(found);
            }
            self.check()?;
            if let Some((who, why)) = seen.cannot_work() {
                return Err(Error::new(format!(
                    "the agent of {who} cannot work, and waiting does not help: {why}. If it is \
                     the login, start the CLI once by hand and log in"
                ))
                .into());
            }
            if begun.elapsed().as_secs() / 60 > minutes {
                minutes += 1;
                tracing::info!(
                    "after {minutes} min still waiting for {what}. The logs are in {}",
                    self.files.dir.join("logs").display()
                );
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Stop::Waited {
                    what: what.into(),
                    on: on.iter().map(|s| s.to_string()).collect(),
                });
            }
            // Wakes up now and then to look after the processes.
            let wait = left.min(Duration::from_millis(500));
            tokio::select! {
                () = self.cancel.cancelled() => return Err(Stop::Interrupted),
                _ = tokio::time::timeout(wait, news) => {}
            }
        }
    }

    /// The end of the logs of some processes, or of all.
    pub(super) fn tails(&self, names: &[String]) -> String {
        let mut out = String::new();
        for (name, path) in &self.logs {
            if names.is_empty() || names.contains(name) {
                let tail = process::tail(path, TAIL);
                out.push_str(&format!("--- {} ---\n{tail}\n", path.display()));
            }
        }
        out
    }

    /// Reads a file on a service's main branch, straight from its repository.
    pub(super) async fn on_main(&self, realm: &str, file: &str) -> Result<String> {
        self.git(realm, ["show", &format!("main:{file}")]).await
    }

    /// The commit a service's main branch is at.
    pub(super) async fn main_head(&self, realm: &str) -> Result<String> {
        let head = self.git(realm, ["rev-parse", "main"]).await?;
        Ok(head.trim().to_owned())
    }

    /// What git says about a service's repository.
    pub(super) async fn git<const N: usize>(
        &self,
        realm: &str,
        command: [&str; N],
    ) -> Result<String> {
        let repository = self.files.repositories.join(format!("{realm}.git"));
        let mut all = args(["--git-dir"]);
        all.push(repository.into());
        all.extend(command.map(OsString::from));
        let done = process::run("git", process::command(Path::new("git"), all), COMMAND).await?;
        if !done.status.success() {
            let why = done.stderr.trim().to_owned();
            return Err(Error::new(format!("repository of {realm}: {why}")));
        }
        Ok(done.stdout)
    }
}
