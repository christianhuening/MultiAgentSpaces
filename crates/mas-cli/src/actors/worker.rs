use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mas_worker::{Outcome, Worker, WorkerConfig};
use tokio_util::sync::CancellationToken;

use super::{join, pause, set, Deadline, Ended, Extent, HarnessSpec};
use crate::doctor::nothing_to_do;
use crate::participant::Participant;
use crate::Result;

/// Works on tasks with the agent that `harness` describes, on the account of the profile's
/// person. The checkouts are made in `work_dir`, whose path should be short, see
/// [`WorkerConfig::workspace_root`].
pub async fn worker(
    p: &Participant,
    work_dir: &Path,
    harness: &HarnessSpec,
    extent: Extent,
    cancel: &CancellationToken,
) -> Result<Ended> {
    let deadline = extent.deadline();
    let person = p.person()?;
    let tuning = &p.profile.worker;
    let mut secrets = harness.secrets();
    secrets.push(p.profile.token.reveal().to_owned());
    harness.check_budget(tuning.max_budget_usd)?;
    let harness = harness.build()?;
    let mut config = WorkerConfig {
        space: p.profile.space.clone(),
        harness_by_role: harness.by_role,
        secrets,
        max_turns: tuning.max_turns,
        max_budget_usd: tuning.max_budget_usd,
        ..WorkerConfig::new(
            person,
            &p.profile.principal,
            p.key()?,
            &p.profile.realms,
            work_dir,
            harness.default,
        )
    };
    set(&mut config.lease_ttl, tuning.lease);
    if tuning.lease.is_some() {
        config.renew_interval = config.lease_ttl / 3;
    }
    set(&mut config.renew_interval, tuning.renew_every);
    set(&mut config.poll_interval, tuning.poll);
    set(&mut config.max_wall_clock, tuning.max_wall_clock);
    set(&mut config.run_timeout, tuning.run_timeout);
    set(&mut config.finish_timeout, tuning.finish_timeout);
    set(&mut config.limit_default, tuning.limit_pause);
    set(&mut config.go, tuning.go.clone());
    set(&mut config.test_env, tuning.test_env.clone());

    let what = format!("worker of {person} ({})", harness.name);
    let verifier = match join(p, &what, deadline, cancel).await? {
        Ok(verifier) => verifier,
        Err(ended) => return Ok(ended),
    };
    // It may still come, as a delegation.
    match nothing_to_do(p, &verifier).await {
        Ok(Some(why)) => tracing::warn!("{why}"),
        Ok(None) => {}
        Err(e) => tracing::warn!("cannot tell whether there will be anything to do: {e}"),
    }
    config.verifier = Some(verifier);
    let space = Arc::new(p.space().clone());
    let worker = Worker::new(config, space, Arc::new(p.blobs()))?;

    match extent {
        Extent::Forever => {
            worker.run(cancel.clone()).await?;
            Ok(Ended::Stopped)
        }
        Extent::Once { .. } => once(&worker, deadline, cancel).await,
    }
}

async fn once(worker: &Worker, deadline: Deadline, cancel: &CancellationToken) -> Result<Ended> {
    loop {
        let look = deadline.left(Duration::from_secs(60));
        match worker.work_one(look, cancel).await {
            Ok(Outcome::Idle | Outcome::Limited { .. } | Outcome::Cancelled { task: None }) => {}
            Ok(outcome) => {
                tracing::info!("{outcome}");
                return Ok(Ended::Worked);
            }
            Err(e) if e.is_permanent() => return Err(e.into()),
            Err(e) => {
                tracing::warn!("trying again: {e}");
                pause(cancel).await;
            }
        }
        if cancel.is_cancelled() {
            return Ok(Ended::Stopped);
        }
        if deadline.is_over() {
            tracing::info!("no task to work on");
            return Ok(Ended::Idle);
        }
    }
}
