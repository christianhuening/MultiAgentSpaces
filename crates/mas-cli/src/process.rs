//! Programs run under supervision: each in a process group of its own, with its output in a
//! file, and gone when its supervisor is.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};

use crate::text::block;
use crate::{Error, Result};

/// Variables that would make a child act for somebody else.
const PRIVATE: [&str; 1] = ["MAS_PROFILE"];

/// Sends a signal to a process group. A group that is gone is fine.
pub fn signal_group(leader: u32, signal: Signal) {
    if let Ok(pid) = i32::try_from(leader) {
        // 0 and 1 would mean the own group and everybody.
        if pid > 1 {
            let _ = killpg(Pid::from_raw(pid), signal);
        }
    }
}

/// A command for the functions of this module, to which more can be added, for example
/// variables. Without the variables that would make it act for somebody else.
pub fn command(program: &Path, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Command {
    let mut command = Command::new(program);
    // Its own group, so that Ctrl-C reaches only the supervisor, who stops children in
    // order.
    command.args(args).process_group(0).kill_on_drop(true);
    for name in PRIVATE {
        command.env_remove(name);
    }
    command
}

/// A running program. Dropping this kills its process group.
#[derive(Debug)]
pub struct Process {
    name: String,
    log: PathBuf,
    child: Child,
    leader: Option<u32>,
    /// Whether it was sent SIGTERM.
    asked: bool,
    /// Never written to. Its end tells the child that the supervisor is gone, however that
    /// came about.
    _stdin: Option<ChildStdin>,
}

impl Process {
    /// Starts a program. Its output is appended to the file `log`, which only the owner can
    /// read. Standard input stays open until this is dropped or stopped.
    pub fn start(name: &str, mut command: Command, log: &Path) -> Result<Self> {
        let (stdout, stderr) = Self::log_file(log)?;
        Self::spawn(name, command.stdout(stdout).stderr(stderr), log)
    }

    /// Like [`Self::start`], and waits for a first line on standard output, which is
    /// returned. Later output is lost.
    pub async fn start_and_read_line(
        name: &str,
        mut command: Command,
        log: &Path,
        limit: Duration,
    ) -> Result<(Self, String)> {
        let (_, stderr) = Self::log_file(log)?;
        let mut process = Self::spawn(name, command.stdout(Stdio::piped()).stderr(stderr), log)?;
        let mut line = String::new();
        if let Some(stdout) = process.child.stdout.take() {
            let mut reader = BufReader::new(stdout.take(4_096));
            let read = tokio::time::timeout(limit, reader.read_line(&mut line)).await;
            if !matches!(read, Ok(Ok(n)) if n > 0) {
                line.clear();
            }
        }
        if line.is_empty() {
            return Err(Error::new(format!(
                "{name} did not get ready; its log ends with:\n{}",
                tail(log, 20)
            )));
        }
        Ok((process, line.trim_end().to_owned()))
    }

    fn log_file(log: &Path) -> Result<(File, File)> {
        let open = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(log);
        let file = open.map_err(Error::io(log))?;
        let other = file.try_clone().map_err(Error::io(log))?;
        Ok((file, other))
    }

    fn spawn(name: &str, command: &mut Command, log: &Path) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| Error::new(format!("cannot start {name}: {e}")))?;
        Ok(Process {
            name: name.into(),
            log: log.into(),
            leader: child.id(),
            asked: false,
            _stdin: child.stdin.take(),
            child,
        })
    }

    /// The name given at the start.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Process id, also after its end.
    pub fn pid(&self) -> Option<u32> {
        self.leader
    }

    /// The file with its output.
    pub fn log(&self) -> &Path {
        &self.log
    }

    /// Whether it has ended, and how.
    pub fn ended(&mut self) -> Result<Option<ExitStatus>> {
        let failed = |e| Error::new(format!("{}: {e}", self.name));
        self.child.try_wait().map_err(failed)
    }

    /// Waits for its end, at most `limit`.
    pub async fn wait(&mut self, limit: Duration) -> Result<Option<ExitStatus>> {
        match tokio::time::timeout(limit, self.child.wait()).await {
            Ok(ended) => Ok(Some(
                ended.map_err(|e| Error::new(format!("{}: {e}", self.name)))?,
            )),
            Err(_) => Ok(None),
        }
    }

    /// Kills it with SIGKILL, as a crash would, and collects it. Only the process itself:
    /// what it had started lives on.
    pub async fn crash(mut self) -> Result<()> {
        let killed = self.child.kill().await;
        killed.map_err(|e| Error::new(format!("{}: {e}", self.name)))?;
        self.leader = None;
        Ok(())
    }

    /// Sends SIGTERM, once: the actors take a second one as an order to drop everything.
    pub fn terminate(&mut self) {
        let asked = std::mem::replace(&mut self.asked, true);
        if let Some(leader) = self.leader.filter(|_| !asked) {
            signal_group(leader, Signal::SIGTERM);
        }
    }

    /// Asks it to stop and waits; kills it if it takes longer than `limit`. Returns how it
    /// ended if it did so by itself.
    pub async fn stop(mut self, limit: Duration) -> Result<Option<ExitStatus>> {
        self.terminate();
        self.wait(limit).await
        // If it is still there, dropping `self` kills it.
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Once the leader is collected, its id may belong to somebody else.
        if let (Some(leader), Some(_)) = (self.leader, self.child.id()) {
            signal_group(leader, Signal::SIGKILL);
        }
    }
}

/// What a program that has ended left behind.
#[derive(Debug, Clone)]
pub struct Finished {
    /// How it ended.
    pub status: ExitStatus,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
}

/// Runs a program to its end and collects its output. Kills it after `limit`.
pub async fn run(name: &str, mut command: Command, limit: Duration) -> Result<Finished> {
    command.stdin(Stdio::null());
    match tokio::time::timeout(limit, command.output()).await {
        Ok(Ok(output)) => Ok(Finished {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
        Ok(Err(e)) => Err(Error::new(format!("cannot run {name}: {e}"))),
        Err(_) => Err(Error::new(format!(
            "{name} did not finish within {} s",
            limit.as_secs()
        ))),
    }
}

/// Whether a process still does something: one that has ended but that nobody has asked about
/// yet does not count.
pub async fn is_running(pid: u32) -> bool {
    let exists = i32::try_from(pid).is_ok_and(|pid| kill(Pid::from_raw(pid), None).is_ok());
    if !exists {
        return false;
    }
    let ps = command(Path::new("ps"), ["-o", "stat=", "-p", &pid.to_string()]);
    match run("ps", ps, Duration::from_secs(10)).await {
        Ok(done) => {
            let state = done.stdout.trim();
            !state.is_empty() && !state.starts_with('Z')
        }
        Err(_) => true,
    }
}

/// The last lines of a log file, safe to print.
pub fn tail(path: &Path, lines: usize) -> String {
    const MOST: u64 = 64 * 1024;
    let read = || -> std::io::Result<String> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(MOST)))?;
        let mut bytes = Vec::new();
        file.take(MOST).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    match read() {
        Ok(text) => {
            let all: Vec<_> = text.lines().collect();
            block(&all[all.len().saturating_sub(lines)..].join("\n"))
        }
        Err(e) => format!("({}: {e})", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn what_has_ended_is_not_running() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(is_running(pid).await);
        child.kill().unwrap();
        // Before anybody has asked about it. The signal may take a moment.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while is_running(pid).await {
            assert!(std::time::Instant::now() < deadline);
        }
        child.wait().unwrap();
        assert!(!is_running(pid).await);
    }
}
