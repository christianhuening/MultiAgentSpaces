//! Event channel and the conditions that end a run from outside.

use std::path::Path;
use std::time::Duration;

use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::redact::Secrets;
use crate::{HarnessError, HarnessEvent};

/// Sending half of a run's event stream.
pub(crate) struct Emitter {
    tx: mpsc::Sender<HarnessEvent>,
    cancel: CancellationToken,
    deadline: Option<Instant>,
    limit: Option<Duration>,
    secrets: Secrets,
}

/// Why a run was ended from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Cancelled,
    TimedOut(Duration),
    /// Nobody holds the stream any more.
    Dropped,
}

impl Stop {
    pub(crate) fn event(self) -> HarnessEvent {
        match self {
            Self::Cancelled | Self::Dropped => HarnessEvent::failed("cancelled"),
            Self::TimedOut(limit) => {
                HarnessEvent::failed(format!("wall-clock limit of {limit:?} reached"))
            }
        }
    }
}

pub(crate) fn channel(
    cancel: CancellationToken,
    max_wall_clock: Option<Duration>,
    secrets: Secrets,
) -> (Emitter, BoxStream<'static, HarnessEvent>) {
    let (tx, rx) = mpsc::channel(64);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|event| (event, rx))
    });
    let emitter = Emitter {
        tx,
        cancel,
        // A limit too large to represent is no limit.
        deadline: max_wall_clock.and_then(|limit| Instant::now().checked_add(limit)),
        limit: max_wall_clock,
        secrets,
    };
    (emitter, stream.boxed())
}

impl Emitter {
    /// Sends an event, waiting for a slow consumer. Race this against [`Self::stopped`].
    ///
    /// Every event passes here, so this is where credentials are masked.
    pub(crate) async fn emit(&self, event: HarnessEvent) {
        // A closed channel is noticed through `stopped`.
        let _ = self.tx.send(self.secrets.scrub_event(event)).await;
    }

    /// Resolves once the run has to end.
    pub(crate) async fn stopped(&self) -> Stop {
        let deadline = async {
            match self.deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Stop::Cancelled,
            () = self.tx.closed() => Stop::Dropped,
            () = deadline => Stop::TimedOut(self.limit.unwrap_or_default()),
        }
    }
}

/// Fails unless `workspace` is an existing directory.
pub(crate) fn check_workspace(workspace: &Path) -> Result<(), HarnessError> {
    let error = |source| HarnessError::Workspace {
        path: workspace.to_owned(),
        source,
    };
    if std::fs::metadata(workspace).map_err(error)?.is_dir() {
        Ok(())
    } else {
        Err(error(std::io::Error::other("not a directory")))
    }
}
