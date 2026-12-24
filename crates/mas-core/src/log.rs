use serde::{Deserialize, Serialize};

use crate::{Commit, Lease, Stored, Timestamp};

/// One state change inside a commit. Together the changes of all records reproduce the
/// state of the space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// The tuple was created.
    Out { tuple: Stored },
    /// The tuple was consumed; `tuple` is its last state.
    Taken { tuple: Stored },
    /// The tuple was leased; the lease is in its envelope.
    Claimed { tuple: Stored },
    /// The lease was given back. `tuple` is the state afterwards, `lease` the one ended.
    Released {
        tuple: Stored,
        lease: Lease,
        reason: String,
    },
    /// The holder gave the lease back and the attempt counts. `tuple` is the state
    /// afterwards, `lease` the one ended.
    Failed {
        tuple: Stored,
        lease: Lease,
        reason: String,
    },
    /// The lease ran out. `tuple` is the state afterwards, `lease` the one ended.
    Expired { tuple: Stored, lease: Lease },
    /// The tuple was dead-lettered.
    Dead { tuple: Stored },
    /// The tuple reached its time to live and was removed; `tuple` is its last state.
    Ttl { tuple: Stored },
    /// The lease was extended. Logged, but not an event.
    Renewed { id: u64, lease: Lease },
    /// Every lease, backoff and time to live moved by the time the kernel was down.
    /// Logged, but not an event.
    Shifted { by_ms: i64 },
}

/// One commit in the log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogRecord {
    /// Consecutive, starting at 1.
    pub rev: u64,
    pub at: Timestamp,
    /// `out`, `claim`, `renew`, `release`, `fail`, `step`, or `expire` and `restart` for
    /// the kernel's own commits.
    pub op: String,
    /// Who caused the commit; `None` for the kernel itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idem: Option<String>,
    /// Highest tuple id handed out so far.
    pub last_id: u64,
    pub changes: Vec<Change>,
    /// What the caller was told; kept only when there is an idempotency key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Commit>,
}

impl LogRecord {
    /// The events of this commit, in order.
    pub fn events(&self) -> impl Iterator<Item = Event> + '_ {
        self.changes.iter().filter_map(|c| {
            let (kind, tuple, lease, reason) = match c {
                Change::Out { tuple } => (EventKind::Out, tuple, None, None),
                Change::Taken { tuple } => (EventKind::Taken, tuple, None, None),
                Change::Claimed { tuple } => (
                    EventKind::Claimed,
                    tuple,
                    tuple.envelope.lease.as_ref(),
                    None,
                ),
                Change::Released {
                    tuple,
                    lease,
                    reason,
                } => (EventKind::Released, tuple, Some(lease), Some(reason)),
                Change::Failed {
                    tuple,
                    lease,
                    reason,
                } => (EventKind::Failed, tuple, Some(lease), Some(reason)),
                Change::Expired { tuple, lease } => (EventKind::Expired, tuple, Some(lease), None),
                Change::Dead { tuple } => (EventKind::Dead, tuple, None, None),
                Change::Ttl { tuple } => (EventKind::Ttl, tuple, None, None),
                Change::Renewed { .. } | Change::Shifted { .. } => return None,
            };
            Some(Event {
                rev: self.rev,
                at: self.at,
                kind,
                principal: self.principal.clone(),
                lease: lease.cloned(),
                reason: reason.cloned(),
                tuple: tuple.clone(),
            })
        })
    }
}

/// What happened to a tuple.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    Out,
    /// Consumed, by a `take` or a `consume` guard.
    Taken,
    Claimed,
    Released,
    /// Given back by the holder with the attempt counted; followed by `Dead` in the same
    /// revision if it was the last.
    Failed,
    /// The lease ran out; followed by `Dead` in the same revision if it was the last.
    Expired,
    Dead,
    Ttl,
}

/// One observable happening in the space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub rev: u64,
    pub at: Timestamp,
    pub kind: EventKind,
    /// Who caused it; `None` for the kernel's own timers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The lease that began (`Claimed`) or ended (`Released`, `Failed`, `Expired`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    /// Reason given on release or failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// State after the event; for `Taken` and `Ttl` the last state before removal.
    pub tuple: Stored,
}

/// Result of a watch.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EventBatch {
    /// Ordered by revision. Revisions are never split across batches.
    pub events: Vec<Event>,
    /// Pass this as `from_rev` to continue, whether or not there were events.
    pub next_rev: u64,
}
