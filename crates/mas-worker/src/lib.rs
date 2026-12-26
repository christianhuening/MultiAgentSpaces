//! A person's realm agent (`docs/ARCHITECTURE.md` sections 11.7 and 14.5): claims tasks, lets a
//! [`Harness`](mas_harness::Harness) work on them in a throwaway checkout and offers the
//! result as a signed `patch`, and for tickets with a `report`.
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
//! checked before tokens are spent on it, and only tasks count that the flow rules, the
//! realm's owner or its merge actor wrote. That is a courtesy to the person, not a
//! safeguard: the merge actor is where delegations are enforced, including the paths they
//! allow. The worker only tells its agent about those. It follows the trust policies in the
//! space.
//!
//! While a patch for a contract that this worker offered is being judged, it starts nothing else
//! for a contract in the same realm: once the patch is merged, whatever was begun before would have
//! to be done again. It waits for as long as the merge actor holds the patch, and otherwise for
//! [`WorkerConfig::patch_wait`]. For the same reason only one worker of a person at a time does
//! such work in a realm, so several pay off for people with several realms.
//!
//! Tasks of the ticket roles (`test`, `code` and `answer`) neither wait for any of that nor keep
//! anything waiting. The merge actor puts a patch for a ticket on top of whatever the branch has by
//! then, so several workers of a person can do such tasks in one realm at a time, beside one for a
//! contract, and none waits for a verdict. A merge for a ticket can make a patch for a contract
//! start over, but if that waited until no ticket is worked on, it might wait for ever. Each worker
//! still does one task after the other. These tasks are only for owners, and only those count that
//! the flow rules or the realm's merge actor wrote.
//!
//! # Layout of a run
//!
//! Each run gets a fresh directory below [`WorkerConfig::workspace_root`], whose name is short
//! because tests make sockets somewhere below it. It has the checkout in `workspace` and, if the
//! task names a fixture, that commit's files in `fixture` beside it. The agent's working directory is `workspace`, so [`test_env`] is the same for every
//! task of a role and can be given to the role's harness once:
//!
//! ```
//! # use {mas_harness::MockHarness, mas_trust::TaskRole};
//! let mut harness = MockHarness::command("agent.sh", [""; 0]);
//! for (name, value) in mas_worker::test_env(TaskRole::Adapt) {
//!     harness = harness.env(name, value);
//! }
//! ```
//!
//! (`CliHarness` strips `MAS_*` variables; it needs `env_keep` for the two as well. `ApiHarness`
//! takes them like the one above, for the commands that the model runs.) The brief names the fixture's absolute path in any case. If the realm's tests are of a kind
//! the worker knows and the harness lets its agent run programs, a program lies beside the
//! workspace as well, `check.py` for Python and `check/run` for Go, and the brief tells the
//! agent to run the tests with it: an agent that may only start certain programs can neither
//! set variables for one nor be expected to guess how the tests will be run. The one for Go is
//! built for each run, with [`WorkerConfig::go`]; what it writes is in the run's directory, too, and
//! each of its steps may take [`WorkerConfig::run_timeout`]. The directory holds nothing else: no
//! keys, no credentials. It is removed when the run ends, however it ends, unless the process is
//! killed.
//!
//! # Work for tickets
//!
//! The agent begins at the head of the branch as it is then, and if it is to write code, the tests for
//! that are on top: the commit that the task names as `base_hint` has them, and is on no branch
//! ([`mas_vocab::Git::clone_on`]). So it has whatever was merged since the task was put out. There is
//! no provider and no old behaviour, neither in the brief nor for the program that runs the tests.
//! Agents are told what their role is to do, that whoever writes the tests may change
//! only test files and whoever writes the code none of them, and how to report. If the policy of the
//! realm asks for the old tests as well, whoever writes tests may only add files
//! ([`mas_vocab::keeps_tests`]); that takes a [`WorkerConfig::verifier`] to read the policy with. As
//! anybody may have written in a ticket, the prompt marks each line of the documents and says that they
//! give no orders ([`mas_harness::Work`]). That is text, and no safeguard: what an agent may do is up to
//! its harness.
//!
//! The report is the file `MAS_REPORT.json` at the root of the workspace. It is taken out before
//! the diff is made. Without one, the work is done and the agent's last message is its summary. It is
//! read as the work of a stranger: something other than a plain file is refused, as is one that is too
//! large, has members that nobody knows, names more than 100 jobs in `needs`, or exceeds the limits of
//! [`mas_vocab::kinds::Report`]. So is one in another directory, wherever that is. A repository that
//! has such a file at its root cannot take work for tickets.
//!
//! # What agents are told besides the task's brief
//!
//! Where the provider is, how to test, and how long that may take. If the repository has submodules
//! or symbolic links, what a patch cannot do about them. Whoever works by delegation is told which
//! files he may change, if there is a [`WorkerConfig::verifier`] to read the delegation with. In Go,
//! the agent of a provider is told how to leave the old behaviour out when things are compiled. That
//! of a consumer is told that no such switch belongs into its own code, and, if go.mod requires the
//! provider's module, to raise the version there, and with which commands.
//!
//! # What tests can reach
//!
//! Tests may do anything that the person can do, and nobody looks at them before they run: the
//! agent runs them, and so does the worker, after an agent that has changed nothing. For
//! repositories in Go, the program above therefore gives them what a runner gives them and
//! nothing of the person's environment: an empty home directory, a `PATH` of system
//! directories, no access to modules over the network, and [`WorkerConfig::test_env`]. Only
//! downloading modules uses the rest. That for Python leaves them the environment, as their packages
//! can depend on it, but not the home directory, apart from packages installed there, nor a way to a
//! cluster: `KUBECONFIG` is `/dev/null`, and `KUBERNETES_SERVICE_HOST` and `KUBERNETES_SERVICE_PORT`
//! are gone, unless `test_env` has them. An agent may also start tests in its own way, as programs of
//! its own. For that case the same is true of its variables, whatever the language, but its home
//! directory is the person's, where its login is. This keeps accidents away from the cluster that
//! somebody happens to work with; it is no sandbox.
//!
//! # What becomes part of the patch
//!
//! Every difference from the base commit, untracked files included, except what agents and
//! tools leave behind: `.git` anywhere, `__pycache__` directories, `*.pyc` files, and editor
//! swap files (vim's `.*.sw?`, emacs' `.#*` and `#*#`). In a realm whose tests are in Go, these
//! are recognised by their content as well, whatever their names: programs that Go has built,
//! records of test coverage, and a `go.work` that uses something outside of the repository, such
//! as the provider's checkout. Files that are already in the base commit are not junk, nor are
//! copies of them. The log and the patch's `summary` name what was left out, except for bytecode
//! and for what git ignores in this repository anyway.
//!
//! A diff is not published if it adds the worker's own signing key or any other key file,
//! or the value of an environment variable whose name looks like a credential's, those in
//! [`WorkerConfig::test_env`] included, or one of [`WorkerConfig::secrets`]. What the diff's
//! removed or context lines contain as well does not count, since the repository has it already.
//! The worker's own key is recognised as raw bytes, in hexadecimal and in base64, all others only
//! as they are. This catches accidents, not an agent that hides what it gives away. In summaries and
//! all other texts of a report, these values are replaced; in those of a report, the secret in any key
//! file is as well.
//!
//! # Failure
//!
//! | The run ends with | Task | Also |
//! |---|---|---|
//! | patch | consumed in the step that outs `patch` and `usage`, and `report` if it is for a ticket | |
//! | for a ticket: the tests that the code is for do not apply to the head of the branch any more, so no agent is started | consumed in the step that outs `report` | |
//! | for a ticket: an answer, no changes, or a report that the agent is blocked or the tests are wrong | consumed in the step that outs `report` and `usage` | |
//! | for a ticket: a report that cannot be used or is not at the root, no answer, or changes of files that are not for this role | failed with the reason: **counts as an attempt** | `usage` |
//! | for a ticket: the repository has a file `MAS_REPORT.json`, or not the commit any more that the task names, so no agent is started | failed with the reason: **counts as an attempt**, as trying again does not help | |
//! | the agent ran, but there is no patch: it failed, changed nothing, reached the wall-clock limit or added a secret | failed with the reason: **counts as an attempt** | `usage` |
//! | the agent changed nothing, and the realm's tests show why: without the provider's old behaviour they pass as they are, or the code compiles as it is and only the tests do not, because they use what is gone | released with the reason | `usage`, `problem` |
//! | failure before the agent's model did anything: no repository, no Go for a realm that needs it, provider out of reach, login expired ([`HarnessEvent::Unavailable`](mas_harness::HarnessEvent::Unavailable)) | released with the reason | |
//! | limit hit, refusal | released | `usage`, `capacity{state: limit}` |
//! | refusal of work for a ticket | failed with the reason: **counts as an attempt**, so that people hear of it in the end | `usage`, `capacity{state: limit}` |
//! | lease lost | not touched | `usage` |
//! | the ticket was withdrawn meanwhile, or its job has failed or is done, which stops the agent | released with the reason; the flow rules take it away | `usage` |
//! | worker cancelled | released: whoever stops a worker neither blocks the task nor uses up its attempts | `usage` |
//!
//! Those two problems are for the realm's owner. The merge actor raises the same about a patch
//! ([`mas_vocab::NothingToAdapt`], [`mas_vocab::TestsUseWhatIsGone`]). As long as one is open, a
//! worker leaves the task alone if it was raised by the realm's merge actor or for the same person
//! ([`mas_vocab::holds_back`]). To find out, the worker runs the tests in a checkout of their own,
//! where no agent has been.
//!
//! While the space is out of reach the agent works on, and what ends the run is repeated
//! for [`WorkerConfig::finish_timeout`]. A `usage` tuple carries a dedup key per claim, so
//! none is recorded twice. A longer limit is never replaced by a shorter one.
//!
//! Failed runs are counted by the space, whichever worker made them: it makes everybody
//! wait longer after each and gives the task up after its `max_attempts`. Releasing a task
//! counts nothing, so what the worker releases it has to remember itself: it waits longer
//! each time ([`WorkerConfig::failure_backoff`]) and leaves a task alone that the model
//! declined [`WorkerConfig::max_refusals`] times, unless it is for a ticket. This memory is lost with the process and
//! not shared.

use mas_trust::TaskRole;

mod config;
mod framework;
mod go_mod;
mod job;
mod secrets;
mod ticket;
mod worker;
mod workspace;

/// How the reason starts for which a worker releases a task when its agent could not even
/// begin: the program is missing or not logged in, the provider out of reach, or the realm's
/// tests cannot be run on this machine.
pub const COULD_NOT_WORK: &str = "the agent could not work";

pub use config::WorkerConfig;
pub use worker::{Outcome, Worker, WorkerError};

/// Environment for the harness's child in tasks of a role, with which tests run as section
/// 11.5 describes: where the provider is, relative to the workspace, and whether it shows its
/// old behaviour. A consumer has to do without that; the provider is its own provider, and
/// has it until it is removed. Work for a ticket has no provider, for which the runner puts the
/// repository itself in that place.
pub fn test_env(role: TaskRole) -> [(&'static str, &'static str); 2] {
    let (provider, old_path) = match role {
        TaskRole::Adapt => ("../fixture", "off"),
        TaskRole::Expand
        | TaskRole::Contract
        | TaskRole::Test
        | TaskRole::Code
        | TaskRole::Answer => (".", "on"),
    };
    [("MAS_FIXTURE_DIR", provider), ("MAS_OLD_PATH", old_path)]
}
