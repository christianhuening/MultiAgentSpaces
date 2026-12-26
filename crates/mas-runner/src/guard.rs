//! What ends a run of tests if this process is killed and can no longer do it.

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use nix::unistd::Pid;
use tokio::process::{Child, ChildStdin, Command};

/// Waits for the end of its input, which comes when this process ends, however it does.
/// `$1` is the run's mark, `NAME=value`, and what follows are the directories that only the run uses.
/// Processes that left the group are found only where there is `/proc`; one look can miss a process
/// that is just being forked.
const SCRIPT: &str = "\
trap '' HUP INT TERM
read -r nothing
mark=$1
shift
for i in 1 2 3; do
    for p in $(grep -Fls -- \"$mark\" /proc/[0-9]*/environ 2>/dev/null); do
        # Its id may be that of another process by now.
        grep -Fqs -- \"$mark\" \"$p\" || continue
        p=${p#/proc/}
        kill -s KILL \"${p%/environ}\" 2>/dev/null
    done
    # Those with an environment of their own.
    for p in /proc/[0-9]*; do
        for link in cwd exe; do
            to=$(readlink \"$p/$link\" 2>/dev/null) || continue
            for place; do
                case $to in
                \"$place\"|\"$place\"/*)
                    grep -Fqs -- \"${mark%%=*}=\" \"$p/environ\" ||
                        kill -s KILL \"${p#/proc/}\" 2>/dev/null ;;
                esac
            done
        done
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
    pub(crate) fn spawn(mark: impl AsRef<OsStr>, places: &[PathBuf]) -> io::Result<Self> {
        let mut child = Command::new("/bin/sh")
            .args(["-c", SCRIPT, "mas-guard"])
            .arg(mark)
            .args(places)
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

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// Tells this program to be the one that is killed, and where its tests work.
    const VICTIM: &str = "MAS_RUNNER_TEST_VICTIM";

    /// Tests that hang, with a helper; where they can be found, also with one in a session of
    /// its own, and with one that has an environment of its own, too.
    const TESTS: &str = "\
echo $$ > leader
sh -c 'echo $$ > helper; sleep 60' &
if [ -d /proc/self ]; then
    setsid sh -c 'echo $$ > detached; sleep 60' &
    env -i PATH=\"$PATH\" setsid sh -c 'echo $$ > forgotten; sleep 60' &
else
    cp leader detached
    cp leader forgotten
fi
sleep 60; sleep 60";

    /// Whether a process exists and is not merely a zombie waiting for its new parent.
    fn is_alive(pid: &str) -> bool {
        let ps = Command::new("ps").args(["-o", "stat=", "-p", pid]).output();
        let state = String::from_utf8_lossy(&ps.unwrap().stdout).into_owned();
        !state.trim().is_empty() && !state.starts_with('Z')
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[tokio::test]
    async fn tests_do_not_outlive_a_runner_that_is_killed() {
        if let Some(dir) = std::env::var_os(VICTIM) {
            let mut tests = tokio::process::Command::new("sh");
            tests.args(["-c", TESTS]).current_dir(&dir);
            let hour = Duration::from_secs(3_600);
            let places = [Path::new(&dir)];
            let run = crate::process::run(&mut tests, &places, b"", hour, 0, 0);
            run.await.unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut victim = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "guard::tests::tests_do_not_outlive_a_runner_that_is_killed",
            ])
            .env(VICTIM, dir.path())
            .spawn()
            .unwrap();
        let read = |file: &Path| std::fs::read_to_string(file).unwrap_or_default();
        let pids = ["leader", "helper", "detached", "forgotten"].map(|name| {
            let file = dir.path().join(name);
            until(name, || read(&file).ends_with('\n'));
            read(&file).trim().to_owned()
        });
        assert!(pids.iter().all(|pid| is_alive(pid)));
        // The process alone, not its group.
        victim.kill().unwrap();
        victim.wait().unwrap();
        for pid in &pids {
            until(&format!("{pid} is still alive"), || !is_alive(pid));
        }
    }
}
