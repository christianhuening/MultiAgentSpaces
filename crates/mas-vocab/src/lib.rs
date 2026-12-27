//! What the actors of MultiAgentSpaces share (`docs/ARCHITECTURE.md` sections 5, 11 and 14):
//! typed tuple kinds, identifiers, the standard permission table, the blob store, tree
//! digests and kit archives, and git helpers.
//!
//! Nothing above this crate builds tuples, digests a test tree or runs git by hand.
//!
//! - [`kinds`] has one struct per tuple kind. All implement [`Kind`]; [`TemplateOf`]
//!   builds templates over their fields, [`Typed`] is one read back from the space, and
//!   [`out_kind`], [`rd_kind`], [`scan_kind`], [`scan_pages`], [`transition`] and
//!   [`StepExt`] move them through a [`mas_core::Space`].
//! - [`verifier_from`] and [`adopt`] take the trust policies from the space.
//! - [`standard_rules`] is the default permission table. It keeps order among roles;
//!   [`check_change`], [`Dependencies`], [`Announced`], [`Merges`], [`in_charge`],
//!   [`written_by_owner`] and [`written_by_merge_actor`] say which of the tuples it lets
//!   through count. For tickets, [`ticket_counts`], [`ticket_in_force`], [`task_counts`],
//!   [`job_counts`], [`follow_up_counts`], [`answered_task`] and [`tests_in_force`] do.
//!   [`newest_policy`] is what a realm's owner accepts, [`takes_tickets`] whether any work on tickets
//!   can satisfy it, and [`keeps_tests`] whether such work leaves the tests alone that are there.
//! - [`GithubIssue`], [`split_run`] and [`with_run`] make the ids of tickets and take them apart.
//! - [`NothingToAdapt`], [`TestsUseWhatIsGone`], [`holds_back`] and [`is_passing`] are what
//!   several actors have to agree on about problems; [`Returned`] says what was given back.
//! - [`BlobStore`] holds what is too large for a tuple.
//! - [`TestFiles`] says which files of a repository are its tests, and puts a kit in their
//!   place. [`tree_digest`], [`pack_dir`] and [`unpack_archive`] turn them into digests and
//!   archives and back.
//! - [`Git`] wraps the system git binary. [`Missing`] is what an export lacks of its commit;
//!   [`copy_checkout`] copies a working copy in the same way.
//! - [`one_line`] and [`block`] make text from the space safe to print.
//!
//! ```
//! use mas_trust::TaskRole;
//! use mas_vocab::{kinds::{OpenTo, Task}, Kind, DEFAULT_SPACE};
//!
//! let t: mas_core::Template = Task::template()
//!     .realm("B")
//!     .role([TaskRole::Adapt, TaskRole::Expand])
//!     .open_to(OpenTo::Owner)
//!     .into();
//! assert_eq!((t.space.as_str(), t.kind.as_str()), (DEFAULT_SPACE, "task"));
//! ```

mod authority;
mod blob;
mod field;
mod git;
mod given_back;
mod ident;
mod kind;
pub mod kinds;
mod links;
mod problems;
mod rules;
mod test_files;
mod text;
mod ticket_id;
mod ticket_policy;
mod tree;

pub use authority::{
    adopt, answered_task, check_change, consumed_tasks, decided_at, follow_up_counts, in_charge,
    job_counts, newest_policy, realm_by_owner, task_counts, tests_in_force, ticket_counts,
    ticket_in_force, verifier_from, written_by_merge_actor, written_by_owner, Announced,
    Dependencies, Merges,
};
pub use blob::{BlobError, BlobStore, FsBlobStore, MemBlobStore};
pub use field::{Field, FieldArg, FieldReader};
pub use git::{
    Advance, Candidate, Git, GitError, TestBehindLink, TicketWork, WorkspaceDiff,
    CANDIDATE_REF_PREFIX,
};
pub use given_back::{GivenBack, Returned};
pub use ident::{
    check_name, job_key, job_number, obligation_key, task_key, BranchName, BuildTag, CommitId,
    IdentError, KitSelector, PackagePattern, RelPath, RepoDir, RepoUrl, FIRST_ROUND, NONE,
    OLD_PATH_OFF_TAG, PRE_EXISTING,
};
pub use kind::{
    out_kind, out_kind_with, rd_kind, scan_kind, scan_pages, transition, Kind, Malformed,
    SignedKind, StepExt, TemplateOf, Typed, TypedSnapshot, VocabError, DEFAULT_SPACE,
};
pub use links::{copy_checkout, Missing, MissingLink};
pub use problems::{
    holds_back, is_passing, NothingToAdapt, TestsUseWhatIsGone, EXHAUSTED, JOB_FAILED,
    NOTHING_TO_ADAPT, NO_RUNNER, RUNNER_CANNOT_RUN, TESTS_FAIL_WITHOUT_PATCH,
    TESTS_USE_WHAT_IS_GONE,
};
pub use rules::{roles, standard_rules};
pub use test_files::{Framework, KitFiles, TestFiles};
pub use text::{block, one_line};
pub use ticket_id::{split_run, with_run, GithubIssue};
pub use ticket_policy::{keeps_tests, takes_tickets, takes_tickets_for};
pub use tree::{pack_dir, tree_digest, unpack_archive, TreeError};
