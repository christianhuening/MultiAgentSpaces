//! A live stream of what happens in the space.

use std::time::Duration;

use mas_core::{Event, Space, SpaceError, Template};
use mas_vocab::{kinds, Kind};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{Error, Result};

/// Longest wait of one request.
const WAIT: Duration = Duration::from_secs(30);
const PAUSE: Duration = Duration::from_secs(1);
/// Events fetched at once.
const BATCH: usize = 500;

/// The kinds worth watching: all but `capacity`, which workers refresh all the time.
pub fn interesting_kinds() -> Vec<String> {
    let kinds = kinds::ALL.iter();
    let kinds = kinds.filter(|k| **k != kinds::Capacity::KIND);
    kinds.map(|k| k.to_string()).collect()
}

/// Passes on every event about tuples that match one of `templates` after revision `from`,
/// or from now on. A template has one kind, so there is one request per template; what is
/// there at the beginning is passed on in the order it happened, later events in the order
/// they arrive. Outages of the hub are waited out. Ends when cancelled or when `each` says
/// `false`.
pub async fn watch(
    space: &(impl Space + Clone + 'static),
    templates: Vec<Template>,
    from: Option<u64>,
    cancel: &CancellationToken,
    mut each: impl FnMut(&Event) -> bool,
) -> Result<()> {
    let Some(first) = templates.first() else {
        return Err(Error::new("nothing to watch"));
    };
    let now = space.scan(first, 0).await?.rev;
    let mut past = Vec::new();
    let mut positions = Vec::new();
    for template in &templates {
        let mut at = from.unwrap_or(now);
        while at < now {
            let batch = space.events(template, at, BATCH, Duration::ZERO).await?;
            at = batch.next_rev;
            past.extend(batch.events);
        }
        positions.push(at);
    }
    // Stable, so events of one kind and revision keep their order.
    past.sort_by_key(|e| e.rev);
    if !past.iter().all(&mut each) {
        return Ok(());
    }

    let (tx, mut rx) = mpsc::channel::<Result<Vec<Event>, SpaceError>>(templates.len());
    let mut tasks = tokio::task::JoinSet::new();
    for (template, mut at) in templates.into_iter().zip(positions) {
        let (space, tx) = (space.clone(), tx.clone());
        tasks.spawn(async move {
            loop {
                let batch = match space.events(&template, at, BATCH, WAIT).await {
                    Ok(batch) => {
                        at = batch.next_rev;
                        Ok(batch.events)
                    }
                    Err(SpaceError::Unavailable { .. }) => {
                        tokio::time::sleep(PAUSE).await;
                        continue;
                    }
                    Err(e) => Err(e),
                };
                let failed = batch.is_err();
                if tx.send(batch).await.is_err() || failed {
                    return;
                }
            }
        });
    }
    drop(tx);
    while let Some(Some(batch)) = cancel.run_until_cancelled(rx.recv()).await {
        if !batch?.iter().all(&mut each) {
            break;
        }
    }
    Ok(())
}
