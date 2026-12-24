//! A person's realm agent (`docs/ARCHITECTURE.md` section 11.7): claims tasks, lets a
//! [`Harness`](mas_harness::Harness) work on them in a throwaway checkout and offers the
//! result as a signed `patch`.
//!
//! It only ever fetches from repositories and never talks to a model itself. What it
//! offers is a claim of authorship; the realm's merge actor decides.
//!
//! [`Worker::run`] works until cancelled, [`Worker::work_one`] does at most one task.
//!
//! # Which tasks
//!
//! Tasks of the owned realms first, oldest first, whoever they are open to; then tasks
//! that are `open_to = delegates` in realms whose owner delegated the task's contract to
//! this person. With a [`WorkerConfig::verifier`] the delegation's signature and expiry are
//! checked before tokens are spent on it. That is a courtesy to the person, not a
//! safeguard: the merge actor is where delegations are enforced, including their path
//! allowlist, which the worker does not look at.
//!
//! # Layout of a run
//!
//! Each run gets a fresh directory below [`WorkerConfig::workspace_root`] with the checkout
//! in `workspace` and, if the task names a fixture, that commit's files in `fixture` beside
//! it. The agent's working directory is `workspace`, so [`FIXTURE_ENV`] is the same for
//! every run and can be given to the harness once:
//!
//! ```
//! # use mas_harness::MockHarness;
//! let mut harness = MockHarness::command("agent.sh", [""; 0]);
//! for (name, value) in mas_worker::FIXTURE_ENV {
//!     harness = harness.env(name, value);
//! }
//! ```
//!
//! (`CliHarness` strips `MAS_*` variables; it needs `env_keep` for the two as well.) The
//! brief names the absolute path in any case. The run's directory holds nothing else: no
//! keys, no credentials. It is removed when the run ends, however it ends, unless the
//! process is killed.
//!
//! # What becomes part of the patch
//!
//! Every difference from the base commit, untracked files included, except what agents and
//! tools leave behind: `.git` anywhere, `__pycache__` directories, `*.pyc` files, and editor
//! swap files (vim's `.*.sw?`, emacs' `.#*` and `#*#`). Files with such names that are
//! already in the base commit are not junk.
//!
//! A diff is not published if it adds the worker's own signing key or any other key file,
//! or the value of an environment variable whose name looks like a credential's, or one of
//! [`WorkerConfig::secrets`]. What the diff's removed or context lines contain as well does
//! not count, since the repository has it already. The worker's own key is recognised as raw
//! bytes, in hexadecimal and in base64, all others only as they are. This catches accidents,
//! not an agent that hides what it gives away.
//!
//! # Failure
//!
//! | The run ends with | Task | Also |
//! |---|---|---|
//! | patch | consumed in the step that outs `patch` and `usage` | |
//! | the agent ran, but there is no patch: it failed, changed nothing, reached the wall-clock limit or added a secret | failed with the reason: **counts as an attempt** | `usage` |
//! | failure before the agent's model did anything: no repository, provider out of reach, login expired ([`HarnessEvent::Unavailable`](mas_harness::HarnessEvent::Unavailable)) | released with the reason | |
//! | limit hit, refusal | released | `usage`, `capacity{state: limit}` |
//! | lease lost | not touched | `usage` |
//! | worker cancelled | **not** released: the lease runs out and counts as an attempt | `usage` |
//!
//! While the space is out of reach the agent works on, and what ends the run is repeated
//! for [`WorkerConfig::finish_timeout`]. A `usage` tuple carries a dedup key per claim, so
//! none is recorded twice. A longer limit is never replaced by a shorter one.
//!
//! Failed runs are counted by the space, whichever worker made them: it makes everybody
//! wait longer after each and gives the task up after its `max_attempts`. Releasing a task
//! counts nothing, so what the worker releases it has to remember itself: it waits longer
//! each time ([`WorkerConfig::failure_backoff`]) and leaves a task alone that the model
//! declined [`WorkerConfig::max_refusals`] times. This memory is lost with the process and
//! not shared.

mod config;
mod job;
mod secrets;
mod worker;
mod workspace;

pub use config::WorkerConfig;
pub use worker::{Outcome, Worker, WorkerError};

/// Environment for the harness's child that makes a fixture usable as section 11.5
/// describes: where it is, relative to the workspace, and that it should show only its new
/// behaviour. Harmless for tasks without a fixture.
pub const FIXTURE_ENV: [(&str, &str); 2] =
    [("MAS_FIXTURE_DIR", "../fixture"), ("MAS_OLD_PATH", "off")];
