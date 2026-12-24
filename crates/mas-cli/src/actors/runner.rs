use std::sync::Arc;
use std::time::Duration;

use mas_core::SpaceError;
use mas_runner::{Runner, RunnerConfig};
use tokio_util::sync::CancellationToken;

use super::{join, longest, pause, set, Deadline, Ended, Extent, WorkDir};
use crate::participant::Participant;
use crate::Result;

/// Executes test requests and signs what it saw.
pub async fn runner(p: &Participant, extent: Extent, cancel: &CancellationToken) -> Result<Ended> {
    let key = p.key()?;
    let tuning = &p.profile.runner;
    let work_dir = WorkDir::open(tuning.work_dir.as_deref(), "runner")?;
    let mut config = RunnerConfig {
        space: p.profile.space.clone(),
        work_dir: work_dir.path().to_owned(),
        ..RunnerConfig::new(&p.profile.space_id)
    };
    set(&mut config.lease, tuning.lease);
    set(&mut config.claim_wait, tuning.poll);
    set(&mut config.run_timeout, tuning.run_timeout);
    set(&mut config.prepare_timeout, tuning.prepare_timeout);
    set(&mut config.python, tuning.python.clone());
    set(&mut config.test_path, tuning.test_path.clone());

    let deadline = match extent {
        Extent::Forever => None,
        Extent::Once { wait } => Some(Deadline::after(wait)),
    };
    if let Some(deadline) = deadline {
        // The library waits this long for a request in one go.
        config.claim_wait = deadline
            .left(longest(tuning.poll, Duration::from_secs(5)))
            .max(Duration::from_millis(1));
    }

    let Some(()) = join(p, "runner", cancel).await? else {
        return Ok(Ended::Stopped);
    };
    let Some(verifier) = p.wait_for_verifier(cancel).await? else {
        return Ok(Ended::Stopped);
    };
    let space = Arc::new(p.space().clone());
    let runner = Runner::new(space, Arc::new(p.blobs()), key, verifier, config)?;
    let Some(deadline) = deadline else {
        runner.run(cancel).await?;
        return Ok(Ended::Stopped);
    };
    loop {
        match runner.run_once(cancel).await {
            Ok(Some(done)) => {
                tracing::info!("request #{}: {}", done.request, done.outcome);
                return Ok(Ended::Worked);
            }
            Ok(None) => {}
            Err(e @ SpaceError::Unavailable { .. }) => {
                tracing::warn!("trying again: {e}");
                pause(cancel).await;
            }
            Err(e) => return Err(e.into()),
        }
        if cancel.is_cancelled() {
            return Ok(Ended::Stopped);
        }
        if deadline.is_over() {
            tracing::info!("no request to work on");
            return Ok(Ended::Idle);
        }
    }
}
