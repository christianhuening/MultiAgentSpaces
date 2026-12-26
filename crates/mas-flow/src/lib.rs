//! The flow rules of `docs/ARCHITECTURE.md` sections 6 and 14.4: they decide what work exists.
//! No model takes part and nothing is signed here.
//!
//! [`Rules`] applies them to a space. For a change of a contract:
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
//! # Tickets
//!
//! A ticket becomes a job, and a job a task for an agent: one that writes tests, then one that
//! writes the code, or one that finds an answer. The rules go by what comes back:
//!
//! - **Reports.** Work that the agent found becomes a further job if the ticket needs it, or else
//!   a follow-up. A job waits for those it cannot go on without, and then goes on with their
//!   results. If a round has led to nothing, there is another one, up to a limit.
//! - **The merge actor's word.** With accepted tests a job goes on to the code, and with a merge
//!   it is done. If the tests turn out to be of no use for the code, or none that count are left,
//!   others are written. What becomes of a patch is not for the rules to say.
//! - **People.** A job that cannot go on has failed, and a problem says why. When an owner
//!   closes that, the job gets one more attempt. A ticket that is withdrawn takes its open jobs
//!   and tasks along. Problems about tickets hold no contract change back.
//!
//! A ticket is done when all its jobs are. [`tickets`] says where they stand, for whatever shows
//! it to people; [`Status::tickets`] has those that are still open.
//!
//! Only the rules write jobs. A report counts if its step consumed the task that it is about, by
//! the space's history, and if the realm accepts work from its author, see
//! [`mas_vocab::answered_task`]. Others are taken away, and the task that such a step may have
//! consumed is put out again, a few times. Nothing begins that has to be merged in a realm whose
//! policy no work on a ticket can satisfy, see [`mas_vocab::takes_tickets`]. As every change of a job is a new tuple, each step can check that no job of
//! the ticket is newer than those it has read. A ticket gets one step further in a pass. What an
//! agent has said goes to the next one as a quotation.
//!
//! # Changes of a contract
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
mod tickets;
mod world;

#[doc(no_inline)]
pub use mas_vocab::GivenBack;
pub use rules::{FlowConfig, Rules, Tick};
pub use status::{
    status, status_in, ChangeStatus, EvidenceStatus, ObligationStatus, PatchStatus, RealmStatus,
    Removal, RequestStatus, Status, TaskStatus,
};
pub use tickets::{
    shell_word, tickets, Activity, Awaits, FollowUpStatus, JobStatus, TicketStatus, Tickets,
};
pub use world::{Blocker, Unreadable, Unverified};
