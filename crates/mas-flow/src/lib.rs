//! The flow rules of `docs/ARCHITECTURE.md` section 6: they decide what work exists. No
//! model takes part and nothing is signed here.
//!
//! [`Rules`] applies them to a space:
//!
//! 1. **Fan-out.** Once the provider's expand patch has merged, every dependency on the
//!    contract gets an obligation and an adapt task, in one step.
//! 2. **Stall detection.** An adapt task that is free when its time is up is opened to
//!    delegates and its obligation marked stalled, in one step. The same happens at once to
//!    a task that the space gave up after too many attempts that failed or whose lease
//!    expired. If delegates wear it out as well, a problem is raised. So it is at once if the
//!    provider's expand or removal task is given up: nobody else could do that work, and the
//!    change would end there without a word.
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
//! The hub's permissions know roles, not realms, so any owner or merge actor can write tuples
//! about any realm. The rules go by those that count, as [`mas_vocab::Merges`] and
//! [`mas_vocab::check_change`] define it for all actors:
//!
//! - A merge record counts if a merge actor of that realm signed exactly what it says, and
//!   the newest one decides.
//! - A change counts if an owner of the realm it names wrote it and that realm provides the
//!   contract.
//! - A dependency counts if an owner of the realm declared it, until that owner withdraws it.
//!   That somebody else took the tuple changes nothing.
//! - An obligation or task counts if the rules, an owner of the realm or its merge actor wrote
//!   it. The rules take others away.
//! - An obligation marked as waived settles nothing, since there is no statement by which its
//!   owner could sign that. Its realm can still prove it.
//! - The removal is issued once the rules have written the task. One by somebody else does
//!   not take its place.
//!
//! Any merge actor can also take any obligation and consume any patch, and any agent any task.
//! The space's history shows what was there, and the rules put it back. A realm whose owner
//! withdraws the dependency is let go: its obligation is withdrawn with its task, unless it is
//! proven already or a patch is being judged.
//!
//! A realm that declares a contract, for the first time or again, after the removal for a change
//! has merged has no part in that change: it gets neither an obligation nor its former one, and
//! the next change is its first.
//!
//! What does not count triggers nothing and blocks nothing beyond that, and is listed in
//! [`Tick::unverified`] and [`Status::unverified`].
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
//! - Those in charge of an obligation only replace it, by a successor in the same step, and
//!   by one for a later change only after the removal has merged; it is withdrawn only when
//!   the consumer has withdrawn its dependency, or the change is finished. If somebody else took
//!   it, the merge actor of the provider still waits for that consumer: it goes by the
//!   dependencies in force and demands a signed merge record for each.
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

#[doc(no_inline)]
pub use mas_vocab::GivenBack;
pub use rules::{FlowConfig, Rules, Tick};
pub use status::{
    status, status_in, ChangeStatus, EvidenceStatus, ObligationStatus, PatchStatus, RealmStatus,
    Removal, RequestStatus, Status, TaskStatus,
};
pub use world::{Blocker, Unreadable, Unverified};
