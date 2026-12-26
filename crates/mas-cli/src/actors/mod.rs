//! The actors as long-running processes: each needs a [`Participant`] and nothing else.
//!
//! All of them wait for a hub that is not there yet or goes away, and for a trust policy
//! signed by the pinned root key. They end when the token is cancelled, or if the hub refuses
//! them; with [`Extent::Once`] also when its time is up, unless they have claimed something.

mod bridge;
mod flow;
mod harness;
mod merge;
mod runner;
mod work_dir;
mod worker;

use std::time::Duration;

use mas_trust::Verifier;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub use bridge::bridge;
pub(crate) use bridge::settings as bridge_settings;
pub use flow::flow;
pub(crate) use harness::API_BUDGET;
pub use harness::{AgentCommand, HarnessSpec, DEFAULT_API_URL, DEFAULT_CLAUDE_ARGS};
pub use merge::merge;
pub use runner::runner;
pub use work_dir::WorkDir;
pub use worker::worker;

use crate::participant::Participant;
use crate::span::Span;
use crate::Result;

/// Pause before an operation is tried again because the hub could not be reached.
const PAUSE: Duration = Duration::from_secs(1);

/// How long an actor runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extent {
    /// Until it is cancelled.
    Forever,
    /// Until it has done one piece of work.
    Once {
        /// Longest wait for that work to turn up, and for the hub before that. `None` means
        /// as long as it takes.
        wait: Option<Duration>,
    },
}

impl Extent {
    /// Counted from now.
    fn deadline(self) -> Deadline {
        Deadline(match self {
            Extent::Forever => None,
            Extent::Once { wait } => wait.map(|wait| Instant::now() + wait),
        })
    }
}

/// Why an actor ended, apart from errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// It was cancelled.
    Stopped,
    /// It has done its one piece of work. The outcome is in the log; it need not be a
    /// success.
    Worked,
    /// Nothing turned up in time.
    Idle,
}

/// The time by which one piece of work must have turned up.
#[derive(Clone, Copy)]
struct Deadline(Option<Instant>);

impl Deadline {
    /// What is left, at most `most`.
    fn left(self, most: Duration) -> Duration {
        self.0.map_or(most, |at| {
            at.saturating_duration_since(Instant::now()).min(most)
        })
    }

    fn is_over(self) -> bool {
        self.0.is_some_and(|at| Instant::now() >= at)
    }

    /// Returns once it is over.
    async fn over(self) {
        match self.0 {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    }
}

/// Puts a setting from the profile in place of the default.
fn set<T>(target: &mut T, setting: Option<impl Into<T>>) {
    if let Some(value) = setting {
        *target = value.into();
    }
}

/// Waits for the hub, says who joined, and waits for a trust policy. `Err` says why that came
/// to nothing.
async fn join(
    participant: &Participant,
    what: &str,
    deadline: Deadline,
    cancel: &CancellationToken,
) -> Result<std::result::Result<Verifier, Ended>> {
    // Nothing is claimed yet, so this can be dropped anywhere.
    let joined = async {
        let Some(info) = participant.wait_for_hub(cancel).await? else {
            return Ok(None);
        };
        tracing::info!(
            "{what} running as {} in space {} at {}, revision {}",
            info.principal.name,
            info.space_id,
            participant.profile.url,
            info.rev
        );
        participant.wait_for_verifier(cancel).await
    };
    tokio::select! {
        biased;
        joined = joined => Ok(joined?.ok_or(Ended::Stopped)),
        () = deadline.over() => {
            tracing::warn!("not waiting for the hub at {} any longer", participant.profile.url);
            Ok(Err(Ended::Idle))
        }
    }
}

async fn pause(cancel: &CancellationToken) {
    let _ = cancel.run_until_cancelled(tokio::time::sleep(PAUSE)).await;
}

fn longest(setting: Option<Span>, default: Duration) -> Duration {
    setting.map_or(default, Duration::from)
}
