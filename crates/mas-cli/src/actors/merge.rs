use std::time::Duration;

use futures_util::future::try_join_all;
use mas_merge::{MergeActor, MergeConfig};
use tokio_util::sync::CancellationToken;

use super::{join, longest, pause, set, Ended, Extent};
use crate::participant::Participant;
use crate::{Error, Result};

/// Decides on patches for the realms of the profile, and merges those that are proven.
pub async fn merge(p: &Participant, extent: Extent, cancel: &CancellationToken) -> Result<Ended> {
    let deadline = extent.deadline();
    let key = p.key()?;
    if p.profile.realms.is_empty() {
        return Err(Error::new(format!(
            "the profile of {} names no realm to merge for",
            p.profile.principal
        )));
    }
    let actors: Vec<_> = p
        .profile
        .realms
        .iter()
        .map(|realm| {
            let mut config = MergeConfig {
                space: p.profile.space.clone(),
                ..MergeConfig::new(realm, &p.profile.space_id)
            };
            let tuning = &p.profile.merge;
            set(&mut config.lease, tuning.lease);
            set(&mut config.poll, tuning.poll);
            set(&mut config.evidence_timeout, tuning.evidence_timeout);
            set(&mut config.retry_after, tuning.retry_after);
            set(&mut config.reconcile_every, tuning.reconcile_every);
            set(&mut config.max_rounds, tuning.max_rounds);
            set(&mut config.stuck_after, tuning.stuck_after);
            set(&mut config.stuck_tries, tuning.stuck_tries);
            let (space, root) = (p.space().clone(), p.profile.root.clone());
            MergeActor::new(space, p.blobs(), key.clone(), root, config)
        })
        .collect();

    let what = format!("merge actor for {}", p.profile.realms.join(", "));
    // The actor finds the trust policy by itself, but complains until there is one.
    if let Err(ended) = join(p, &what, deadline, cancel).await? {
        return Ok(ended);
    }
    if extent == Extent::Forever {
        try_join_all(actors.iter().map(|a| a.run(cancel))).await?;
        return Ok(Ended::Stopped);
    }

    let look = longest(p.profile.merge.poll, Duration::from_secs(1));
    loop {
        for actor in &actors {
            let mut reports = Vec::new();
            match actor.reconcile(cancel).await {
                Ok(repaired) => reports.extend(repaired),
                Err(e) if e.is_refused() => return Err(e.into()),
                Err(e) => tracing::warn!("trying again: {e}"),
            }
            match actor.process_one(deadline.left(look), cancel).await {
                Ok(done) => reports.extend(done),
                Err(e) if e.is_refused() => return Err(e.into()),
                Err(e) => {
                    tracing::warn!("trying again: {e}");
                    pause(cancel).await;
                }
            }
            for r in &reports {
                tracing::info!("patch #{} {}", r.patch, r.outcome);
            }
            if !reports.is_empty() {
                return Ok(Ended::Worked);
            }
        }
        if cancel.is_cancelled() {
            return Ok(Ended::Stopped);
        }
        if deadline.is_over() {
            tracing::info!("no patch to decide on");
            return Ok(Ended::Idle);
        }
    }
}
