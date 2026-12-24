//! Finding the processes of a run that left its process group.
//!
//! Every child gets an environment variable whose name is unique to the run. Descendants
//! inherit it, also across `setsid`, `nohup` and daemonising, so on Linux they can be
//! found through `/proc`. A process that clears its environment or changes its user
//! escapes; confining those takes a container.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::process::Command;
use tokio::time::Instant;

/// Beginning of the variable name. The name rather than the value differs between runs,
/// so that a run nested in another one carries both marks.
pub(crate) const PREFIX: &str = "MAS_HARNESS_RUN_";

/// SIGKILL takes effect at once, unless a process hangs in the kernel.
const GIVE_UP: Duration = Duration::from_secs(5);
const PAUSE: Duration = Duration::from_millis(5);

#[derive(Debug, Clone)]
pub(crate) struct RunMark {
    name: String,
}

impl RunMark {
    pub(crate) fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            name: format!(
                "{PREFIX}{}_{time:x}_{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ),
        }
    }

    /// Name of the variable, which nothing else contains.
    #[cfg(unix)]
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn apply(&self, command: &mut Command) {
        command.env(&self.name, "1");
    }

    /// Kills all marked processes and waits until they are gone.
    pub(crate) async fn kill_all(&self) {
        let give_up = Instant::now() + GIVE_UP;
        let mut clean = 0;
        // A single scan can miss a process that is just being forked or executed.
        while clean < 2 && Instant::now() < give_up {
            let mark = self.clone();
            let found = tokio::task::spawn_blocking(move || mark.kill_once()).await;
            if found.unwrap_or(0) == 0 {
                clean += 1;
            } else {
                clean = 0;
            }
            if clean < 2 {
                tokio::time::sleep(PAUSE).await;
            }
        }
    }

    /// For destructors: like [`Self::kill_all`], but does not wait.
    pub(crate) fn kill_now(&self) {
        for _ in 0..3 {
            if self.kill_once() == 0 {
                break;
            }
        }
    }

    /// Kills the marked processes of one scan and returns how many there were. Zombies
    /// have no environment any more and do not count.
    #[cfg(target_os = "linux")]
    fn kill_once(&self) -> usize {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;

        let Ok(processes) = std::fs::read_dir("/proc") else {
            return 0;
        };
        let own = std::process::id();
        let mark = format!("{}=", self.name).into_bytes();
        processes
            .flatten()
            .filter_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                // Unreadable: gone, or of another user, which we could not kill either.
                let environ = std::fs::read(entry.path().join("environ")).ok()?;
                let marked = environ
                    .split(|byte| *byte == 0)
                    .any(|variable| variable.starts_with(&mark));
                (marked && pid != own).then_some(i32::try_from(pid).ok()?)
            })
            .filter(|pid| kill(Pid::from_raw(*pid), Signal::SIGKILL).is_ok())
            .count()
    }

    #[cfg(not(target_os = "linux"))]
    fn kill_once(&self) -> usize {
        0
    }
}

/// Keeps other processes of the same user, such as an agent's commands, from reading this
/// process's memory and initial environment through `/proc`. It does not stop root.
/// Children are not affected: executing a program resets the attribute.
pub(crate) fn hide_own_process() {
    #[cfg(target_os = "linux")]
    {
        // Fails only for an invalid argument.
        let _ = nix::sys::prctl::set_dumpable(false);
    }
}
