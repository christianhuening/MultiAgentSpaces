use mas_flow::{FlowConfig, Rules};
use tokio_util::sync::CancellationToken;

use super::{join, set, Ended, Extent};
use crate::participant::Participant;
use crate::Result;

/// Applies the flow rules. With [`Extent::Once`] that is one pass, without waiting.
pub async fn flow(p: &Participant, extent: Extent, cancel: &CancellationToken) -> Result<Ended> {
    let mut config = FlowConfig {
        space: p.profile.space.clone(),
        ..FlowConfig::default()
    };
    let tuning = &p.profile.flow;
    set(&mut config.stall_after, tuning.stall_after);
    set(&mut config.resync, tuning.resync);
    set(&mut config.retry_pause, tuning.retry_pause);

    let Some(()) = join(p, "flow", cancel).await? else {
        return Ok(Ended::Stopped);
    };
    let Some(verifier) = p.wait_for_verifier(cancel).await? else {
        return Ok(Ended::Stopped);
    };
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
