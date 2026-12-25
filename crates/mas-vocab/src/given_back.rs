//! What became of tuples that somebody claimed and did not finish.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use mas_core::{EventKind, Space, Template, Timestamp};
use serde::Serialize;

use crate::{Kind, VocabError};

/// Events read at a time.
const EVENTS: usize = 1_000;

/// How often a tuple was claimed and given back without a result, and why the last time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GivenBack {
    /// How often, lost leases included.
    pub times: u32,
    /// Who did it last.
    pub by: String,
    /// The reason given, or what the space noted.
    pub reason: String,
    /// When it happened first, by the clock of the space.
    pub first: Timestamp,
    /// When it happened last.
    pub last: Timestamp,
}

impl fmt::Display for GivenBack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let times = match self.times {
            1 => "once".to_owned(),
            n => format!("{n} times"),
        };
        let reason = self.reason.trim_end().replace('\n', "; ");
        write!(f, "given back {times}, last by {}: {reason}", self.by)
    }
}

/// Which tuples of one kind and about one contract have been given back, from the history of
/// the space. What has been read once is not read again.
#[derive(Debug, Clone, Default)]
pub struct Returned {
    by_id: BTreeMap<u64, GivenBack>,
    /// Up to which revision the history is known, unless nothing has been read yet.
    until: Option<u64>,
}

impl Returned {
    /// Reads what has happened since the last call to tuples of kind `T`, at first from
    /// revision `from` on: that of the oldest tuple that matters.
    pub async fn read<T: Kind>(
        &mut self,
        space: &(impl Space + ?Sized),
        space_name: &str,
        contract: &str,
        from: u64,
    ) -> Result<(), VocabError> {
        let template = Template::new(space_name, T::KIND).eq("contract", contract);
        let mut since = self.until.unwrap_or(from.saturating_sub(1));
        loop {
            let batch = space
                .events(&template, since, EVENTS, Duration::ZERO)
                .await?;
            since = batch.next_rev.max(since);
            self.until = Some(since);
            if batch.events.is_empty() {
                return Ok(());
            }
            for event in batch.events {
                let reason = match event.kind {
                    EventKind::Released | EventKind::Failed => event.reason.unwrap_or_default(),
                    EventKind::Expired => "the lease ran out".into(),
                    // It will not come back.
                    EventKind::Taken | EventKind::Ttl => {
                        self.by_id.remove(&event.tuple.id());
                        continue;
                    }
                    _ => continue,
                };
                let id = event.tuple.id();
                let before = self.by_id.get(&id);
                let by = event.lease.map(|l| l.holder).or(event.principal);
                let now = GivenBack {
                    times: before.map_or(0, |g| g.times).saturating_add(1),
                    by: by.unwrap_or_default(),
                    reason,
                    first: before.map_or(event.at, |g| g.first),
                    last: event.at,
                };
                self.by_id.insert(id, now);
            }
        }
    }

    /// How often the tuple with this id was given back; `None` if it never was, or is gone.
    pub fn of(&self, id: u64) -> Option<&GivenBack> {
        self.by_id.get(&id)
    }
}
