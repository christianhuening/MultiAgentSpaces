//! The processes of the demo and what they need.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mas_demo::names;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::history::{History, Seen, Stop, Told};
use crate::process::{self, Finished, Process};
use crate::world::WorldDir;
use crate::{Error, Participant, Result};

/// How long a process may take to end when asked to.
const GRACE: Duration = Duration::from_secs(10);
/// How long a single command may take.
const COMMAND: Duration = Duration::from_secs(60);
const HUB_START: Duration = Duration::from_secs(30);
/// Lines of each log shown when the demo fails.
const TAIL: usize = 15;

pub(super) const HUB: &str = "hub";

struct Running {
    process: Process,
    /// Whether it is supposed to end by itself.
    may_end: bool,
}

pub(super) struct Stage {
    pub(super) world: WorldDir,
    /// Takes part as admin, to look only: every move is made by a process of whoever makes
    /// it.
    pub(super) observer: Participant,
    pub(super) history: History,
    pub(super) cancel: CancellationToken,
    program: PathBuf,
    dir: PathBuf,
    /// Longest time one step may take.
    pub(super) patience: Duration,
    running: BTreeMap<String, Running>,
    /// All log files, by the process's name.
    logs: BTreeMap<String, PathBuf>,
}

fn args<const N: usize>(list: [&str; N]) -> Vec<OsString> {
    list.map(OsString::from).to_vec()
}

impl Stage {
    /// Starts the hub, puts the starting state into the space and begins to watch.
    pub(super) async fn open(
        world: WorldDir,
        patience: Duration,
        verbose: bool,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let program = std::env::current_exe()
            .map_err(|e| Error::new(format!("cannot find this program: {e}")))?;
        let dir = world.world.work_dir().to_owned();
        for name in ["logs", "tmp"] {
            crate::files::create_private_dir(&dir.join(name))?;
        }
        let observer = world.participant(names::ADMIN)?;
        let mut stage = Stage {
            world,
            observer,
            history: History::default(),
            cancel,
            program,
            dir,
            patience,
            running: BTreeMap::new(),
            logs: BTreeMap::new(),
        };
        stage.start_hub().await?;
        let mut seed = args(["world", "seed"]);
        seed.push(stage.dir.clone().into());
        stage.command(None, seed).await?;
        stage.observer.confirm().await?;
        let cancel = stage.cancel.child_token();
        stage.history = History::follow(&stage.observer, verbose, cancel);
        Ok(stage)
    }

    fn log(&mut self, name: &str) -> PathBuf {
        let path = self.dir.join("logs").join(format!("{name}.log"));
        self.logs.insert(name.into(), path.clone());
        path
    }

    /// For what must not be left behind elsewhere by processes that are killed.
    pub(super) fn scratch(&self) -> PathBuf {
        self.dir.join("tmp")
    }

    /// This program with other arguments.
    fn mas(&self, args: Vec<OsString>) -> Command {
        let mut command = process::command(&self.program, args);
        command.env("TMPDIR", self.scratch());
        // For Go. The services need nothing from elsewhere, and what go.mod names cannot be
        // had there.
        command.env("GOPROXY", "off");
        command
    }

    /// Starts the hub, for the first time or again, and waits until it answers.
    pub(super) async fn start_hub(&mut self) -> Result<()> {
        let mut args = args(["serve", "--print-ready", "--until-stdin-closes", "--config"]);
        args.push(self.world.server_config().into());
        let log = self.log(HUB);
        let start = Process::start_and_read_line(HUB, self.mas(args), &log, HUB_START);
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
        all.push(self.world.profile_path(principal).into());
        all.push("run".into());
        all.extend(run);
        let log = self.log(name);
        let process = Process::start(name, self.mas(all), &log)?;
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
        let done = self.try_command(principal, args.clone()).await?;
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

    async fn try_command(&self, principal: Option<&str>, args: Vec<OsString>) -> Result<Finished> {
        let mut all = Vec::<OsString>::new();
        if let Some(principal) = principal {
            all.push("--profile".into());
            all.push(self.world.profile_path(principal).into());
        }
        all.extend(args);
        process::run("mas", self.mas(all), COMMAND).await
    }

    /// Waits until `look` finds what it looks for in the events so far. `on` names the
    /// processes that have to bring it about.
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
                    self.dir.join("logs").display()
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

    async fn git<const N: usize>(&self, realm: &str, command: [&str; N]) -> Result<String> {
        let repository = self.dir.join("repos").join(format!("{realm}.git"));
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
