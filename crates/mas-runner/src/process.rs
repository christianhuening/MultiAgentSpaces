//! Running one child to the end, or killing it with everything it started, even if this
//! process is itself killed.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::guard::Guard;

/// How long to read on after the process group is dead. Only matters if a process that
/// could not be found still holds a pipe.
const DRAIN: Duration = Duration::from_secs(1);

/// What became of a child.
#[derive(Debug)]
pub(crate) struct Finished {
    /// `None` if it was killed at the timeout.
    pub(crate) status: Option<ExitStatus>,
    pub(crate) stdout: Captured,
    pub(crate) stderr: Captured,
}

/// The beginning of a stream.
#[derive(Debug, Default)]
pub(crate) struct Captured {
    pub(crate) bytes: Vec<u8>,
    /// There was more than the limit.
    pub(crate) truncated: bool,
}

impl Captured {
    /// Keeps up to `limit` bytes but reads everything, so that the writer never blocks.
    async fn fill(&mut self, pipe: Option<impl AsyncRead + Unpin>, limit: usize) {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = vec![0; 16 * 1024];
        while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
            let keep = n.min(limit - self.bytes.len());
            self.bytes.extend_from_slice(&chunk[..keep]);
            self.truncated |= keep < n;
        }
    }
}

/// A process group, and the processes that left it but still carry an environment variable
/// whose value is unique to it. Killed when dropped.
struct Group {
    leader: Option<Pid>,
    guard: Guard,
    /// `NAME=value`.
    mark: Vec<u8>,
}

impl Group {
    fn kill(&mut self) {
        // Taken, so that an id in use by somebody else later is never signalled.
        let Some(leader) = self.leader.take() else {
            return;
        };
        // ESRCH: everybody is gone already.
        let _ = killpg(leader, Signal::SIGKILL);
        // A scan can miss a process that is just being forked.
        for _ in 0..5 {
            if self.kill_strays() == 0 {
                break;
            }
        }
    }

    /// Kills the marked processes of one look at `/proc`. Where there is none, nobody is
    /// found. Zombies have no environment and do not count.
    fn kill_strays(&self) -> usize {
        let Ok(processes) = std::fs::read_dir("/proc") else {
            return 0;
        };
        processes
            .flatten()
            .filter_map(|p| p.file_name().to_str()?.parse::<i32>().ok())
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/environ"))
                    .is_ok_and(|env| env.split(|b| *b == 0).any(|var| var == self.mark))
            })
            .filter(|pid| kill(Pid::from_raw(*pid), Signal::SIGKILL).is_ok())
            .count()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Runs `command` in its own process group, gives it `input` and waits for it to exit, at
/// most for `timeout`. Then, or if the future is dropped, its descendants are killed.
/// `mark` must be in the command's environment with a value no other process has.
pub(crate) async fn run(
    command: &mut Command,
    mark: (&str, OsString),
    input: &[u8],
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> io::Result<Finished> {
    let mut variable = format!("{}=", mark.0).into_bytes();
    variable.extend_from_slice(mark.1.as_bytes());
    let guard = Guard::spawn(OsStr::from_bytes(&variable))?;
    let gone = || io::Error::other("the guard of the process group has ended");
    let leader = guard.group().ok_or_else(gone)?;
    command
        .env(mark.0, &mark.1)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(leader.as_raw())
        .kill_on_drop(true);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut child = command.spawn()?;
    let mut group = Group {
        leader: Some(leader),
        guard,
        mark: variable,
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Fits into the pipe. If the child is gone, its status says so.
        let _ = stdin.write_all(input).await;
    }
    let (mut stdout, mut stderr) = (Captured::default(), Captured::default());
    let status = {
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let read = async {
            tokio::join!(
                stdout.fill(out, stdout_limit),
                stderr.fill(err, stderr_limit)
            );
        };
        tokio::pin!(read);
        let mut reading = true;
        let status = loop {
            tokio::select! {
                status = child.wait() => break Some(status?),
                () = &mut read, if reading => reading = false,
                () = tokio::time::sleep_until(deadline) => break None,
            }
        };
        group.kill();
        // Not covered by the above if it has left the group and its environment.
        let _ = child.start_kill();
        child.wait().await?;
        group.guard.reap().await;
        if reading {
            let _ = tokio::time::timeout(DRAIN, read).await;
        }
        status
    };
    Ok(Finished {
        status,
        stdout,
        stderr,
    })
}

/// Keeps other processes of the same user, such as a test, from reading this process's
/// memory, and with it the signing key, through `/proc` or as a debugger. It does not stop
/// root.
pub(crate) fn hide_own_memory() {
    #[cfg(target_os = "linux")]
    {
        // Fails only for an invalid argument.
        let _ = nix::sys::prctl::set_dumpable(false);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    const PROBE: &str = "MAS_RUNNER_TEST_PROBE";

    /// Whether another process of this user can read this one's environment.
    fn is_readable() -> bool {
        let environ = format!("/proc/{}/environ", std::process::id());
        let output = Command::new("cat").arg(environ).output().unwrap();
        output.status.success()
    }

    /// Runs itself again as another user, since nothing is hidden from root.
    #[test]
    fn an_unprivileged_process_can_hide_its_memory() {
        if std::env::var_os(PROBE).is_some() {
            assert!(is_readable());
            hide_own_memory();
            assert!(!is_readable());
            return;
        }
        // The build directory need not be accessible to that user.
        let dir = tempfile::tempdir().unwrap();
        let open = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dir.path(), open).unwrap();
        let program = dir.path().join("probe");
        std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
        let mut command = Command::new(program);
        command
            .args([
                "--exact",
                "process::tests::an_unprivileged_process_can_hide_its_memory",
            ])
            .env(PROBE, "1")
            .current_dir("/");
        if nix::unistd::geteuid().is_root() {
            command.uid(65534).gid(65534);
        }
        let output = command.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
    }
}
