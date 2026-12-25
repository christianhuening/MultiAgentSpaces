use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mas_core::SpaceError;
use mas_runner::{Runner, RunnerConfig};
use tokio_util::sync::CancellationToken;

use super::{join, longest, pause, set, Ended, Extent};
use crate::participant::Participant;
use crate::Result;

/// Executes test requests and signs what it saw. Does all of it in `work_dir`, whose path should
/// be short, see [`RunnerConfig::work_dir`].
pub async fn runner(
    p: &Participant,
    work_dir: &Path,
    extent: Extent,
    cancel: &CancellationToken,
) -> Result<Ended> {
    let key = p.key()?;
    let tuning = &p.profile.runner;
    let mut config = RunnerConfig {
        space: p.profile.space.clone(),
        work_dir: work_dir.to_owned(),
        ..RunnerConfig::new(&p.profile.space_id)
    };
    set(&mut config.lease, tuning.lease);
    set(&mut config.claim_wait, tuning.poll);
    set(&mut config.run_timeout, tuning.run_timeout);
    set(&mut config.prepare_timeout, tuning.prepare_timeout);
    set(&mut config.version_patience, tuning.version_patience);
    set(&mut config.python, tuning.python.clone());
    set(&mut config.go, tuning.go.clone());
    set(&mut config.go_env, tuning.go_env.clone());
    set(&mut config.test_env, tuning.test_env.clone());
    set(&mut config.test_path, tuning.test_path.clone());

    let deadline = extent.deadline();
    if let Extent::Once { .. } = extent {
        // The library waits this long for a request in one go.
        config.claim_wait = deadline
            .left(longest(tuning.poll, Duration::from_secs(5)))
            .max(Duration::from_millis(1));
    }

    let verifier = match join(p, "runner", deadline, cancel).await? {
        Ok(verifier) => verifier,
        Err(ended) => return Ok(ended),
    };
    let space = Arc::new(p.space().clone());
    let runner = Runner::new(space, Arc::new(p.blobs()), key, verifier, config)?;
    if extent == Extent::Forever {
        runner.run(cancel).await?;
        return Ok(Ended::Stopped);
    }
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
