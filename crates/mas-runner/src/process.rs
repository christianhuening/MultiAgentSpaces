//! Running one child to the end, or killing it with everything it started, even if this
//! process is itself killed.

use std::io;
use std::path::{Path, PathBuf};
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

/// A variable that all processes of a run have, with a value that no other run has. Where a run works
/// would not do for that, as the next one may be there.
const MARK: &str = "MAS_RUN";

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
/// whose value is unique to it. Killed when dropped. A test can start a server with an environment
/// of its own and forget it. That is known by where it works or what it runs, as long as it
/// has no such variable of another run.
struct Group {
    leader: Option<Pid>,
    guard: Guard,
    /// `NAME=value`.
    mark: Vec<u8>,
    /// The directories that nothing but this run uses.
    places: Vec<PathBuf>,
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
            .filter(|pid| self.has(*pid))
            .filter(|pid| kill(Pid::from_raw(*pid), Signal::SIGKILL).is_ok())
            .count()
    }

    fn has(&self, pid: i32) -> bool {
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
            return false;
        };
        let name = [MARK.as_bytes(), b"="].concat();
        match env.split(|b| *b == 0).find(|var| var.starts_with(&name)) {
            Some(mark) => mark == self.mark,
            None => ["cwd", "exe"].iter().any(|link| {
                std::fs::read_link(format!("/proc/{pid}/{link}"))
                    .is_ok_and(|to| self.places.iter().any(|place| to.starts_with(place)))
            }),
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Runs `command` in its own process group, gives it `input` and waits for it to exit, at
/// most for `timeout`. Then, or if the future is dropped, its descendants are killed. `places` are
/// directories that are used for nothing else.
pub(crate) async fn run(
    command: &mut Command,
    places: &[&Path],
    input: &[u8],
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> io::Result<Finished> {
    let mut unique = [0u8; 8];
    getrandom::getrandom(&mut unique).map_err(io::Error::other)?;
    let unique = hex::encode(unique);
    let mark = format!("{MARK}={unique}");
    let places = places.iter().map(std::fs::canonicalize);
    let places = places.collect::<io::Result<Vec<PathBuf>>>()?;
    let guard = Guard::spawn(&mark, &places)?;
    let gone = || io::Error::other("the guard of the process group has ended");
    let leader = guard.group().ok_or_else(gone)?;
    command
        .env(MARK, unique)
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
        mark: mark.into_bytes(),
        places,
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

    /// A run can have the place of one that was killed with its runner a moment ago, whose guard is
    /// still busy.
    #[tokio::test]
    async fn runs_in_the_same_place_leave_each_other_alone() {
        // One of its own, as what works in there without being a run's is ended.
        let own = tempfile::tempdir().unwrap();
        let run = |script: &'static str| {
            let place = own.path().to_owned();
            async move {
                let mut command = tokio::process::Command::new("sh");
                command.args(["-c", script]).current_dir(&place);
                let places = [&*place];
                let done = run(&mut command, &places, b"", Duration::from_secs(60), 99, 99);
                done.await.unwrap().stdout.bytes
            }
        };
        let (long, short) = tokio::join!(run("sleep 1; echo long"), run("echo short"));
        assert_eq!((&long[..], &short[..]), (&b"long\n"[..], &b"short\n"[..]));
    }

    /// A server with an environment of its own that a test has forgotten could write into the
    /// checkout of a later run at the same place, whose tests would take that for theirs.
    #[tokio::test]
    async fn what_a_test_leaves_running_ends_with_the_run() {
        let place = tempfile::tempdir().unwrap();
        let mut command = tokio::process::Command::new("sh");
        let script = "env -i PATH=\"$PATH\" setsid sh -c 'echo $$ > pid; sleep 60' &
                      until [ -s pid ]; do sleep 0.1; done";
        command.args(["-c", script]).current_dir(&place);
        let places = [place.path()];
        let done = run(&mut command, &places, b"", Duration::from_secs(60), 99, 99);
        assert!(done.await.unwrap().status.unwrap().success());
        let pid = std::fs::read_to_string(place.path().join("pid")).unwrap();
        let mut state = Command::new("ps");
        let state = state.args(["-o", "stat=", "-p", pid.trim()]).output();
        let state = String::from_utf8(state.unwrap().stdout).unwrap();
        assert!(state.trim().is_empty() || state.starts_with('Z'), "{state}");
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
        // By another process: what this one has open for writing while another test starts something
        // cannot be executed.
        let mut copy = Command::new("cp");
        let copy = copy.arg(std::env::current_exe().unwrap()).arg(&program);
        assert!(copy.status().unwrap().success());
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
