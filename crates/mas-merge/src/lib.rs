//! The merge actor of one realm (sections 6 step 5, 11.3, 11.4, 11.6 and 14.6 of the
//! architecture).
//!
//! It is the only writer to the realm's repository and holds the realm's merge-actor key.
//! It claims offered patches one at a time and lands or rejects each on signed facts alone:
//! who wrote the patch, what it touches, and what the trusted runner observed. No model
//! and no person takes part.
//!
//! A merge has two phases, so that a crash at any point can be repaired:
//!
//! 1. one step outs the signed `verdict` and a `merge-intent`;
//! 2. the branch is advanced by compare-and-swap;
//! 3. one step consumes the patch, outs the signed `merge-record` and proves the
//!    obligation.
//!
//! [`MergeActor::reconcile`] finishes intents left without a record. Every effect on the
//! repository is idempotent: a candidate's id depends only on the patch, and the branch
//! moves only from the patch's base to that candidate.
//!
//! Rules and keys may change at any time. A patch is held to those in force when the verdict
//! is written, not when it was claimed; the step that writes it fails if they have changed.
//! If the key behind a verdict or record is revoked later, the reconciler judges the merge
//! again and puts it on record anew. Verdicts, intents, records and rejections are written
//! without a dedup key, since any merge actor could occupy that; guards on this actor's own
//! tuples keep them unique instead.
//!
//! The policy in force is the newest one that an owner of the realm signed. If this actor
//! cannot follow it, because it has a rule that is unknown here or that nothing could ever
//! satisfy, the actor decides nothing and says which one it is. It does not go back to an
//! older one, which may be laxer.
//!
//! # Tickets
//!
//! Work on a ticket comes in two patches, first tests and then code. Several jobs share a
//! branch, so such a patch is built on the head of the branch, whatever it was made for, and
//! never stale: if the branch moves before the push, the patch is given back and judged again.
//! Tests that fail without the code are not merged but come into force, by one step that
//! consumes the patch and writes `tests` ([`Outcome::TestsAccepted`]). The merge of the code
//! brings both to the branch, as two commits.
//!
//! Only a patch counts whose step consumed the task for it, and only as long as the flow rules want
//! code for that job from this realm ([`reason::NOT_ASKED_FOR`]). Tests that are accepted are held
//! against policy and keys again until the code is merged. If the policy asks for `regression`,
//! patches with tests may only add files ([`mas_vocab::keeps_tests`]). Whatever test passes with the
//! code in that run has to pass next to those of the job as well. All that is the fault of the tests:
//! the code is turned down with [`reason::TESTS_DO_NOT_APPLY`].
//!
//! What a rejection leads to is up to the flow rules if nobody else puts work out
//! ([`Next::Nothing`]): after [`reason::TESTS_DO_NOT_APPLY`] a job begins again with tests, and
//! after [`reason::NOT_IN_POLICY`] it has failed. So it has when the rounds are used up
//! ([`Next::Exhausted`]): the rejection says so, and the rules raise the problem, one per job.
//! While no work on a ticket can satisfy the policy ([`mas_vocab::takes_tickets_for`]), its
//! patches wait.
//!
//! # What is trusted
//!
//! What the space says without a signature is trusted as far as the hub's stamp goes: the
//! `realm` and `change` tuples must have been written by an owner of the realm they speak
//! for, and a merge intent by the principal that is to carry it out. **A merge actor's
//! principal must therefore be named like its key's subject in the trust policy.** A merge
//! record is signed in all that matters, so it counts whoever wrote the tuple, and of several
//! the newest does. An obligation frees nobody from anything: a removal waits for every
//! consumer whose obligation is not proven, and a waiver, which no owner can sign as yet, is
//! no proof.
//!
//! ```no_run
//! # async fn demo<S: mas_core::Space>(space: S, blobs: mas_vocab::FsBlobStore,
//! #     key: mas_trust::KeyPair, root: mas_trust::PublicKey) -> Result<(), mas_merge::MergeError> {
//! use mas_merge::{MergeActor, MergeConfig};
//! let actor = MergeActor::new(space, blobs, key, root, MergeConfig::new("b", "my-space"));
//! actor.run(&tokio_util::sync::CancellationToken::new()).await
//! # }
//! ```

mod actor;
mod blame;
mod config;
mod evidence;
mod leftovers;
mod plan;
mod reasons;
mod reconcile;
mod rules;
mod settle;
mod ticket;
mod waiting;

pub use actor::MergeActor;
pub use blame::PINNED_BY_THE_CHANGE;
pub use config::{reason, Checkpoint, MergeConfig, MergeError, Next, Outcome, Report};
