//! What ends a run if this process is killed and can no longer do it.

use std::ffi::OsStr;
use std::io;
use std::process::Stdio;

use nix::unistd::Pid;
use tokio::process::{Child, ChildStdin, Command};

/// Waits for the end of its input, which comes when this process ends, however it does.
/// `$1` is the run's mark. Processes that left the group are found only where there is
/// `/proc`; one look can miss a process that is just being forked.
const SCRIPT: &str = "\
trap '' HUP INT TERM
read -r nothing
for i in 1 2 3; do
    for p in $(grep -Fls -- \"$1\" /proc/[0-9]*/environ 2>/dev/null); do
        p=${p#/proc/}
        kill -s KILL \"${p%/environ}\" 2>/dev/null
    done
done
kill -s KILL 0
";

/// A shell that leads the process group of a run and kills it when this process is gone.
/// It has to be there before the run's first process, so that there is no moment without
/// it.
pub(crate) struct Guard {
    child: Child,
    /// Never written to.
    _stdin: Option<ChildStdin>,
}

impl Guard {
    /// Starts a new process group with nothing but the guard in it.
    pub(crate) fn spawn(mark: impl AsRef<OsStr>) -> io::Result<Self> {
        let mut child = Command::new("/bin/sh")
            .args(["-c", SCRIPT, "mas-guard"])
            .arg(mark)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        Ok(Self {
            _stdin: child.stdin.take(),
            child,
        })
    }

    /// The group.
    pub(crate) fn group(&self) -> Option<Pid> {
        let id = self.child.id().and_then(|id| i32::try_from(id).ok());
        id.map(Pid::from_raw)
    }

    /// Collects the guard, which must have been killed with its group.
    pub(crate) async fn reap(&mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}
