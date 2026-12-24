use mas_flow::{FlowConfig, Rules};
use tokio_util::sync::CancellationToken;

use super::{join, set, Ended, Extent};
use crate::participant::Participant;
use crate::Result;

/// Applies the flow rules. With [`Extent::Once`] that is one pass, without waiting for more
/// than the hub.
pub async fn flow(p: &Participant, extent: Extent, cancel: &CancellationToken) -> Result<Ended> {
    let deadline = extent.deadline();
    let mut config = FlowConfig {
        space: p.profile.space.clone(),
        ..FlowConfig::default()
    };
    let tuning = &p.profile.flow;
    set(&mut config.stall_after, tuning.stall_after);
    set(&mut config.resync, tuning.resync);
    set(&mut config.retry_pause, tuning.retry_pause);

    let verifier = match join(p, "flow", deadline, cancel).await? {
        Ok(verifier) => verifier,
        Err(ended) => return Ok(ended),
    };
    for warning in p.check_policies(&verifier).await? {
        tracing::warn!("{warning}");
    }
    let rules = Rules::new(p.space().clone(), verifier, config);
    match extent {
        Extent::Forever => {
            rules.run(cancel.clone()).await?;
            Ok(Ended::Stopped)
        }
        Extent::Once { .. } => {
            let tick = rules.tick().await?;
            tracing::info!("{tick}");
            Ok(if tick.is_idle() {
                Ended::Idle
            } else {
                Ended::Worked
            })
        }
    }
}
