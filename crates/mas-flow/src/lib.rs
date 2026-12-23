//! The flow rules of `docs/ARCHITECTURE.md` section 6: they decide what work exists. No
//! model takes part and nothing is signed.
//!
//! [`Rules`] applies them to a space:
//!
//! 1. **Fan-out.** Once the provider's expand patch has merged, every dependency on the
//!    contract gets an obligation and an adapt task, in one step.
//! 2. **Stall detection.** An adapt task that is free when its time is up is opened to
//!    delegates and its obligation marked stalled, in one step. The same happens at once to
//!    a task that was given up after too many expired leases. If delegates wear it out as
//!    well, a problem is raised.
//! 3. **Removal gate.** Once every consumer is settled and nothing is in question, the
//!    provider gets the task to remove the old behaviour.
//!
//! The breaking changes of a contract go through this one after the other: nothing happens
//! for a change until the removals of all earlier ones have merged. The merge actor verifies
//! a removal against the consumers whose obligations name that change, and a realm has only
//! one obligation per contract.
//!
//! [`status`] says where a contract change stands and what holds the removal back.
//!
//! The rules keep no state of their own. Each pass reads the space and issues steps that
//! check atomically whatever may have changed since, so a pass can be repeated, cut short
//! at any point, or run in several copies at the same time.
//!
//! # Why the removal cannot overtake the fan-out
//!
//! "No obligation is open" also holds before the obligations exist. The gate therefore
//! rests on two facts:
//!
//! - Obligations are never withdrawn, only replaced by a successor in the same step, and
//!   by one for a later change only after the removal has merged. Once a scan has shown a
//!   consumer's obligation for this change, there is one until then.
//! - Tuple ids only grow. If the newest dependency on the contract in a scan has id `n`,
//!   then `absent(dependency{contract, id > n})` says that no dependency has been added
//!   since.
//!
//! So a pass first reads the dependencies, then checks that each has an obligation, and
//! only then issues the gate's step, which contains that `absent` guard. If it commits,
//! every dependency existing at that instant had an obligation, and none of these was
//! blocking. This needs no marker tuple, which would have to be kept up to date and for
//! which there is neither a kind nor a permission.

mod briefs;
mod rules;
mod status;
mod world;

pub use rules::{FlowConfig, Rules, Tick, FIRST_ROUND};
pub use status::{
    status, status_in, ChangeStatus, EvidenceStatus, ObligationStatus, RealmStatus, Removal,
    RequestStatus, Status, TaskStatus,
};
pub use world::{Blocker, Unreadable};
