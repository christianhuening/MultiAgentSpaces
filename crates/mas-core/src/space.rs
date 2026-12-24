use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    Bindings, EventBatch, Guard, Lease, OutOpts, Result, Step, Stored, Template, Timestamp, Tuple,
};

/// Result of one `out`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutResult {
    /// `false` if a living tuple already had the dedup key.
    pub created: bool,
    /// The new tuple, or the existing one. If the caller neither wrote the existing one
    /// nor may read it, only its id, revision, space, kind and dedup key are filled in.
    pub tuple: Stored,
}

/// Result of a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Commit {
    /// Revision of the commit. A step that changed nothing has the revision at which
    /// its guards held.
    pub rev: u64,
    pub at: Timestamp,
    /// Tuples consumed by `take` and `consume` guards, in guard order.
    #[serde(default)]
    pub taken: Vec<Stored>,
    /// Tuples selected by `read` and `holds` guards, in guard order.
    #[serde(default)]
    pub read: Vec<Stored>,
    /// One result per `out`, in op order.
    #[serde(default)]
    pub outs: Vec<OutResult>,
    #[serde(default)]
    pub bindings: Bindings,
}

/// A consistent view of all matches.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The revision the snapshot was taken at; continue with `events` from here.
    pub rev: u64,
    /// In order of creation.
    pub tuples: Vec<Stored>,
    /// Whether the limit cut the result short.
    #[serde(default)]
    pub truncated: bool,
}

/// A tuple the caller now holds a lease on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claimed {
    /// Fencing token to present with every operation under the lease.
    pub fence: u64,
    pub tuple: Stored,
}

impl Claimed {
    /// The tuple's id.
    pub fn id(&self) -> u64 {
        self.tuple.id()
    }

    /// Guard consuming the claimed tuple.
    pub fn consume(&self) -> Guard {
        Guard::Consume {
            id: self.id(),
            fence: self.fence,
        }
    }

    /// Guard requiring that the lease is still held.
    pub fn holds(&self) -> Guard {
        Guard::Holds {
            id: self.id(),
            fence: self.fence,
        }
    }
}

/// The tuple space as seen by one authenticated principal.
///
/// Blocking operations take a timeout and return `None` when it passes; a zero timeout
/// polls once. A timeout says nothing about absence: only an `absent` guard inside a
/// [`Step`] does.
#[async_trait]
pub trait Space: Send + Sync {
    /// Inserts a tuple. Never blocks; may be refused.
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult>;

    /// Reads one match without consuming it, waiting for one to appear. Sees leased
    /// tuples; sees dead ones only if the template constrains `meta.dead`.
    async fn rd(&self, template: &Template, timeout: Duration) -> Result<Option<Stored>>;

    /// All matches at one revision, with the visibility of [`Space::rd`].
    async fn scan(&self, template: &Template, limit: usize) -> Result<Snapshot>;

    /// Events after `from_rev` whose tuple matches, waiting for the first. Returns
    /// about `max` events: a revision is never split, so there may be a few more. The
    /// batch is empty only on timeout.
    async fn events(
        &self,
        template: &Template,
        from_rev: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch>;

    /// Leases one available match for `ttl`, waiting for one. Waiters are served in
    /// order of arrival. A zero `ttl` asks for the kernel's default lease time; the
    /// kernel may cap long ones.
    async fn claim(
        &self,
        template: &Template,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<Option<Claimed>>;

    /// Extends a held lease to `ttl` from now and returns it.
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease>;

    /// Gives a held lease back without counting an attempt.
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()>;

    /// Gives a held lease back and counts the attempt: the tuple changes as if the lease
    /// had run out, so it backs off, or is dead-lettered if that was the last attempt.
    /// For work that was done and came to nothing.
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()>;

    /// Waits until all guards hold at one instant, then applies all ops atomically.
    /// Fails at once, rather than waiting, when a `consume` or `holds` guard names a
    /// lease that is not held.
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>>;
}

macro_rules! forward {
    ($ty:ty) => {
        #[async_trait]
        impl<S: Space + ?Sized> Space for $ty {
            async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
                (**self).out(tuple, opts).await
            }
            async fn rd(&self, template: &Template, timeout: Duration) -> Result<Option<Stored>> {
                (**self).rd(template, timeout).await
            }
            async fn scan(&self, template: &Template, limit: usize) -> Result<Snapshot> {
                (**self).scan(template, limit).await
            }
            async fn events(
                &self,
                template: &Template,
                from_rev: u64,
                max: usize,
                timeout: Duration,
            ) -> Result<EventBatch> {
                (**self).events(template, from_rev, max, timeout).await
            }
            async fn claim(
                &self,
                template: &Template,
                ttl: Duration,
                timeout: Duration,
            ) -> Result<Option<Claimed>> {
                (**self).claim(template, ttl, timeout).await
            }
            async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
                (**self).renew(id, fence, ttl).await
            }
            async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
                (**self).release(id, fence, reason).await
            }
            async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
                (**self).fail(id, fence, reason).await
            }
            async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
                (**self).step(step, timeout).await
            }
        }
    };
}

forward!(Arc<S>);
forward!(Box<S>);
forward!(&S);
