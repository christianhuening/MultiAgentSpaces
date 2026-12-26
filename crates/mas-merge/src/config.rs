use std::fmt;
use std::time::Duration;

use mas_core::SpaceError;
use mas_trust::TrustError;
use mas_vocab::kinds::ContextDoc;
use mas_vocab::{BlobError, CommitId, GitError, VocabError, DEFAULT_SPACE};

/// Settings of a [`crate::MergeActor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConfig {
    /// The realm it merges for.
    pub realm: String,
    /// Identifier of the kernel's space, which policies, delegations, evidence, verdicts and
    /// merge records must name as their audience.
    pub space_id: String,
    /// Name of the tuple space.
    pub space: String,
    /// Length of the lease on a patch. Renewed after each third of it, so the kernel must
    /// not cap leases below that.
    pub lease: Duration,
    /// How long to wait for the evidence on one patch before giving the patch back. The
    /// rules are read again whenever evidence arrives and at least every
    /// [`MergeConfig::poll`].
    pub evidence_timeout: Duration,
    /// While waiting for evidence: how often to see whether the branch is still where the patch
    /// begins. If it is not, the patch is turned down at once, for no evidence can help it. One
    /// for a ticket is given back instead, and judged on what the branch is then.
    pub head_every: Duration,
    /// Limit on each git operation.
    pub git_timeout: Duration,
    /// How long this actor leaves a patch alone after giving it back undecided.
    pub retry_after: Duration,
    /// Longest wait between two looks for work that became available without a new tuple,
    /// such as a patch whose lease ran out; also the pause after an error.
    pub poll: Duration,
    /// Time between two reconciler passes of [`crate::MergeActor::run`].
    pub reconcile_every: Duration,
    /// Rounds of a task, which count from [`mas_vocab::FIRST_ROUND`]: so many patches may be
    /// rejected for what they are. The last rejection exhausts the work instead of reopening
    /// it. A patch turned down for something its author could not help, such as a branch that
    /// has moved on, or because its author had no business offering it, opens the same round
    /// again, within reason. Nothing follows if the work itself has to begin anew, as with code
    /// for a ticket whose tests do not apply any more: that is for the flow rules to arrange.
    pub max_rounds: u32,
    /// People are told of a run that this actor waits for if runners have given it back for so
    /// long and
    pub stuck_after: Duration,
    /// so many times. It goes on waiting all the same.
    pub stuck_tries: u32,
}

impl MergeConfig {
    /// Defaults for a realm and the identifier of the kernel's space.
    pub fn new(realm: impl Into<String>, space_id: impl Into<String>) -> Self {
        MergeConfig {
            realm: realm.into(),
            space_id: space_id.into(),
            space: DEFAULT_SPACE.into(),
            lease: Duration::from_secs(60),
            evidence_timeout: Duration::from_secs(600),
            head_every: Duration::from_secs(60),
            git_timeout: Duration::from_secs(300),
            retry_after: Duration::from_secs(30),
            poll: Duration::from_secs(5),
            reconcile_every: Duration::from_secs(60),
            max_rounds: 3,
            stuck_after: Duration::from_secs(5 * 60),
            stuck_tries: 3,
        }
    }
}

/// Codes this crate adds to [`mas_vocab::kinds::reason`].
pub mod reason {
    pub use mas_vocab::kinds::reason::*;
    /// An expand or contract patch for a contract another realm provides.
    pub const NOT_PROVIDER: &str = "not-provider";
    /// The obligation the patch would discharge is no longer open: it is proven or exhausted,
    /// or is about another version. The work is not reopened.
    pub const OBLIGATION_SETTLED: &str = "obligation-settled";
    /// An expand patch for a change whose removal has merged: it would bring the old behaviour
    /// back. The work is not reopened.
    pub const ALREADY_REMOVED: &str = "already-removed";
    /// Leases on the patch kept running out, so the space gave it up before there was a
    /// decision.
    pub const GIVEN_UP: &str = "given-up";
    /// The realm's tests pass without the old behaviour before anybody has changed anything, so
    /// no patch could show that it adapted something. Costs no round.
    pub const NOTHING_TO_ADAPT: &str = "nothing-to-adapt";
    /// A patch for a ticket, but the step that offered it did not consume the task for it, or the
    /// job is over or wants no code from this realm. Costs no round.
    pub const NOT_ASKED_FOR: &str = "not-asked-for";
    /// The realm does not depend on the contract any more, by its owner's word. The work is not
    /// reopened.
    pub const DEPENDENCY_WITHDRAWN: &str = "dependency-withdrawn";
}

/// What became of one patch or merge intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Id of the patch tuple.
    pub patch: u64,
    /// What became of it.
    pub outcome: Outcome,
}

/// See [`Report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The branch is at (or already past) the candidate, and the merge is on record.
    Merged {
        /// The candidate commit.
        candidate: CommitId,
    },
    /// The tests for a job of a ticket are in force. They go to the branch with the code.
    TestsAccepted {
        /// The commit with them, which is published but not in the branch.
        commit: CommitId,
    },
    /// Turned down for good; a `rejection` says so.
    Rejected {
        /// Code, see [`reason`].
        reason: String,
        /// Explanation.
        detail: String,
        /// What happens to the work.
        next: Next,
    },
    /// No decision was possible, for example because evidence is missing or a problem is
    /// open. The patch was given back and will be tried again.
    Deferred {
        /// What stood in the way.
        why: String,
    },
    /// The lease was lost, so whoever claims the patch next decides. Unless the decision
    /// had already been made, nothing was written.
    LeaseLost,
    /// Cancelled; the patch was given back.
    Cancelled,
}

/// One line for a log or a terminal.
impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Merged { candidate } => write!(f, "merged as {candidate}"),
            Outcome::TestsAccepted { commit } => {
                write!(f, "accepted: the tests, as {commit}, wait for the code")
            }
            Outcome::Rejected {
                reason,
                detail,
                next,
            } => {
                let next = match next {
                    Next::Reopened { round } => format!("round {round} is open"),
                    Next::Exhausted => "that was the last round".into(),
                    Next::Nothing => "nothing follows".into(),
                };
                let detail = detail.trim_end().replace('\n', "; ");
                write!(f, "rejected ({reason}), {next}: {detail}")
            }
            Outcome::Deferred { why } => write!(f, "given back undecided: {why}"),
            Outcome::LeaseLost => f.write_str("the lease was lost"),
            Outcome::Cancelled => f.write_str("given back, the actor stops"),
        }
    }
}

/// What follows from a rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// The task is out again.
    Reopened {
        /// Its round; the same one if the rejection does not count.
        round: u32,
    },
    /// That was the last round. For a contract change, a problem is open and the obligation, if
    /// any, exhausted. For a ticket, the flow rules go by the rejection, and raise the problem.
    Exhausted,
    /// Nothing: offering the patch consumed no task, another patch answers for that task,
    /// or the obligation is settled or in another round. Or the ticket or its job is over, or the
    /// job has to begin anew, see [`reason::TESTS_DO_NOT_APPLY`] and [`reason::NOT_IN_POLICY`].
    Nothing,
}

/// Points at which a merge can be interrupted, in order. For tests and demonstrations of
/// crash recovery, see [`crate::MergeActor::with_checkpoints`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Checkpoint {
    /// The candidate is published.
    Published,
    /// The verification requests are out.
    Requested,
    /// Verdict and merge intent are out; the branch has not moved.
    Decided,
    /// The branch has moved; the merge is not on record.
    Pushed,
}

/// Why the merge actor could not do its work.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MergeError {
    /// The space refused or failed an operation.
    #[error(transparent)]
    Space(#[from] SpaceError),
    /// A tuple could not be written or read.
    #[error(transparent)]
    Vocab(#[from] VocabError),
    /// The repository could not be read or written.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The blob store failed.
    #[error(transparent)]
    Blob(#[from] BlobError),
    /// A statement could not be made.
    #[error(transparent)]
    Trust(#[from] TrustError),
    /// Something the actor needs is not in the space, or not in order.
    #[error("not ready: {0}")]
    NotReady(String),
    /// Others kept changing the same tuples.
    #[error("could not {0}: the tuples involved kept changing")]
    Contended(&'static str),
    /// Stopped at a checkpoint, as if it had crashed there: leases are still held.
    #[error("stopped at checkpoint {0:?}")]
    Stopped(Checkpoint),
}

impl MergeError {
    /// Whether the space refuses this principal, so that trying again is pointless.
    pub fn is_refused(&self) -> bool {
        let (MergeError::Space(e) | MergeError::Vocab(VocabError::Space(e))) = self else {
            return false;
        };
        matches!(
            e,
            SpaceError::Denied { .. } | SpaceError::UnknownPrincipal { .. }
        )
    }

    /// Whether a lease presented with an operation was no longer held.
    pub(crate) fn is_lease_lost(&self) -> bool {
        matches!(
            self,
            MergeError::Space(SpaceError::LeaseLost { .. })
                | MergeError::Vocab(VocabError::Space(SpaceError::LeaseLost { .. }))
        )
    }
}

/// Why the judgement of a patch ended early.
pub(crate) enum Halt {
    /// The patch is at fault.
    Reject(Refusal),
    /// Not decidable now.
    Defer(String),
    /// Something failed.
    Fail(MergeError),
}

impl Halt {
    pub(crate) fn reject(reason: &'static str, detail: impl ToString) -> Self {
        Halt::Reject(Refusal::new(reason, detail))
    }
}

/// Why a patch is turned down.
pub(crate) struct Refusal {
    pub reason: &'static str,
    pub detail: String,
    /// What helps whoever tries again.
    pub context: Vec<ContextDoc>,
    /// What people have to know if nobody tries again, since that was the last round.
    pub at_last: Option<String>,
    /// Whether that is so whatever round it is, unless it is the first: another patch has
    /// failed for the same reason, and it does not look like the patches' fault.
    pub is_last: bool,
    /// Text of the problem that has to be closed before anybody tries again: that there is
    /// nothing to adapt.
    pub until_closed: Option<String>,
    /// Whether it costs no round, whatever the reason: the branch has moved on.
    pub is_free: bool,
}

impl Refusal {
    pub(crate) fn new(reason: &'static str, detail: impl ToString) -> Self {
        Refusal {
            reason,
            detail: detail.to_string(),
            context: Vec::new(),
            at_last: None,
            is_last: false,
            until_closed: None,
            is_free: false,
        }
    }
}

impl<E: Into<MergeError>> From<E> for Halt {
    fn from(e: E) -> Self {
        Halt::Fail(e.into())
    }
}
