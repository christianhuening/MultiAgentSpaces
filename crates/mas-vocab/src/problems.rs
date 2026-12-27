//! Problems that more than one actor raises or looks for: their keys, and what they tell
//! people.

use mas_trust::Verifier;

use crate::kinds::{IssueState, Job, Problem, Task};
use crate::{roles, written_by_merge_actor, CommitId, Typed};

/// Begins the slug of a problem that a realm has nothing to adapt; the key of the task follows.
pub const NOTHING_TO_ADAPT: &str = "nothing-to-adapt:";
/// Begins the slug of a problem that a realm's tests use the old behaviour, which no patch may
/// change; realm and target follow.
pub const TESTS_USE_WHAT_IS_GONE: &str = "tests-use-what-is-gone:";
/// Begins the slug of a problem that the runner gives a request back again and again; the realm
/// to test follows. The merge actor that raised it closes it itself.
pub const RUNNER_CANNOT_RUN: &str = "runner-cannot-run:";
/// Begins the slug of a problem that no runner takes any request; the realm whose patch waits
/// follows. The merge actor that raised it closes it itself.
pub const NO_RUNNER: &str = "no-runner:";
/// Begins the slug of a problem that the rounds of a task for a contract change are used up; the
/// key of the task follows. For work on a ticket see [`JOB_FAILED`].
pub const EXHAUSTED: &str = "exhausted:";
/// Begins the slug of a problem that a job of a ticket has failed; the number of the job follows,
/// and the id of its tuple.
pub const JOB_FAILED: &str = "failed:";
/// Begins the slug of a problem that the tests of a realm fail without the patch as well; the realm
/// follows, and the id of the evidence. A merge actor raises it.
pub const TESTS_FAIL_WITHOUT_PATCH: &str = "tests-fail-without-patch:";

impl Problem {
    /// Key of the problem that there is nothing to adapt, see [`NothingToAdapt`].
    pub fn nothing_to_adapt(task: &Task) -> String {
        Problem::key_for(&task.contract, &format!("{NOTHING_TO_ADAPT}{}", task.key()))
    }

    /// The same key up to the round: what is found out in one round is so in the next.
    pub fn nothing_to_adapt_in_any_round(task: &Task) -> String {
        let mut key = Problem::nothing_to_adapt(task);
        key.truncate(key.rfind('/').map_or(key.len(), |at| at + 1));
        key
    }

    /// Whether it says, open or not, that there is nothing to adapt for a task, whichever round it
    /// was raised in.
    pub fn is_nothing_to_adapt(&self, task: &Task) -> bool {
        let before_round = Problem::nothing_to_adapt_in_any_round(task);
        let round = self.key.strip_prefix(&before_round);
        round.is_some_and(|round| round.parse::<u32>().is_ok())
    }

    /// Key of the problem that tests use the old behaviour, see [`TestsUseWhatIsGone`]. It is
    /// the same in every round, as the tests are.
    pub fn tests_use_what_is_gone(contract: &str, realm: &str, target: &str) -> String {
        let slug = format!("{TESTS_USE_WHAT_IS_GONE}{realm}/{target}");
        Problem::key_for(contract, &slug)
    }

    /// Key of the problem that a job has failed: `<ticket>/failed:<job>#<id of the tuple>`. The
    /// tuple is the one in state `failed`, so a job that fails again has another problem, and
    /// that somebody closed the first says nothing about the second.
    pub fn job_failed(job: &Typed<Job>) -> String {
        Problem::key_for(
            &job.ticket,
            &format!("{JOB_FAILED}{}#{}", job.job, job.id()),
        )
    }

    /// The part of the key after the contract. `None` if it does not name one.
    pub fn slug(&self) -> Option<&str> {
        self.key.split_once('/').map(|(_, slug)| slug)
    }
}

/// Whether a problem says no more than that a runner cannot do its work at the moment. It passes
/// by itself, is closed by the merge actor that raised it, and must not hold up what does not
/// need that runner: that could be the very thing the runner is waiting for.
pub fn is_passing(problem: &Typed<Problem>) -> bool {
    problem.envelope.role == roles::MERGE_ACTOR
        && problem.slug().is_some_and(|slug| {
            let begins = |what| slug.starts_with(what);
            [RUNNER_CANNOT_RUN, NO_RUNNER].into_iter().any(begins)
        })
}

/// Whether an open problem says that nobody has to work on an adapt task for now: that there is
/// nothing to adapt, or that the tests, which no patch may change, use the old behaviour.
///
/// Everybody may write one. It counts from the realm's merge actor, who has seen signed
/// evidence, and for `person` from an agent of the same person, who has tried.
pub fn holds_back(
    problem: &Typed<Problem>,
    task: &Task,
    person: &str,
    verifier: Option<&Verifier>,
) -> bool {
    let tests_use = Problem::tests_use_what_is_gone(&task.contract, &task.realm, &task.target);
    let envelope = &problem.envelope;
    let merge_actor = || match verifier {
        Some(verifier) => written_by_merge_actor(verifier, envelope, &task.realm),
        None => envelope.role == roles::MERGE_ACTOR,
    };
    problem.state == IssueState::Open
        && (problem.key == tests_use || problem.is_nothing_to_adapt(task))
        && (envelope.owner.as_deref() == Some(person) || merge_actor())
}

/// That a consumer's tests, run without its provider's old behaviour and without anybody having
/// changed the consumer, show nothing that a patch could mend.
#[derive(Debug, Clone, Copy)]
pub struct NothingToAdapt<'a> {
    /// The contract.
    pub contract: &'a str,
    /// Version to adapt to.
    pub target: &'a str,
    /// The consumer.
    pub realm: &'a str,
    /// Its commit that was tested.
    pub base: &'a CommitId,
    /// Realm of the provider.
    pub provider: &'a str,
    /// Its commit that was tested with.
    pub provider_commit: &'a str,
    /// Whether any test ran. If so, all have passed.
    pub tested: bool,
}

impl NothingToAdapt<'_> {
    /// In one line.
    pub fn reason(&self) -> &'static str {
        match self.tested {
            true => "there is nothing to adapt, the tests pass already",
            false => "no test shows whether there is anything to adapt",
        }
    }

    /// What is wrong and what to do about it.
    pub fn text(&self) -> String {
        let NothingToAdapt {
            contract,
            target,
            realm,
            base,
            provider,
            provider_commit,
            ..
        } = self;
        let commits =
            format!("commit {base} of {realm:?}, commit {provider_commit} of {provider:?}");
        let found = match self.tested {
            true => format!(
                "The tests of realm {realm:?} pass with version {target} of {contract:?} already, \
                 without the old behaviour ({commits}). So they show nothing for an agent to \
                 adapt"
            ),
            false => format!(
                "No test of realm {realm:?} shows whether it works with version {target} of \
                 {contract:?}: there are none, or all were skipped ({commits}). So an agent cannot \
                 find out what to adapt"
            ),
        };
        format!(
            "{found}, and no patch could show that it adapted anything: for that, tests have to \
             fail before it. Running an agent again changes nothing about that. The cause is one of \
             these. Look for it in this order, see to it, and then close this problem.\n\
             1. {realm:?} does not use what changes. Then take {contract:?} out of what it \
             consumes and publish that with mas apply --withdraw; the removal of the old \
             behaviour is then not tested with {realm:?}. If no other realm depends on \
             {contract:?}, nothing is left that could prove the removal, so the old behaviour \
             stays and the change is not finished.\n\
             2. {realm:?} uses it, and no test shows that. Then see to it that a test in its \
             repository runs and fails without the old behaviour.\n\
             3. There is such a test, and it passes all the same. Then commit {provider_commit} \
             of realm {provider:?} may still have the old behaviour with MAS_OLD_PATH=off (in Go: \
             with the build tag mas_old_path_off). The owner of {provider:?} has to have that \
             mended by another patch for the same change; a commit made by hand is not looked at. \
             For that, the task of the provider's first patch is put out again with mas out task: \
             mas --json watch task role=expand --from 0 shows it as it was. Close this problem \
             when that patch is merged. From then on {realm:?} is tested with it."
        )
    }
}

/// That a consumer's tests name what the provider is about to remove. No patch may change tests,
/// so it is for the realm's owner.
#[derive(Debug, Clone, Copy)]
pub struct TestsUseWhatIsGone<'a> {
    /// The contract.
    pub contract: &'a str,
    /// The consumer.
    pub realm: &'a str,
    /// Who answers for it, if that is known.
    pub owner: Option<&'a str>,
    /// Its branch.
    pub branch: &'a str,
    /// Realm of the provider.
    pub provider: &'a str,
    /// Its commit with the old and the new behaviour.
    pub provider_commit: &'a str,
    /// Whether the code, as opposed to the tests, compiles without the old behaviour although
    /// nobody has changed it.
    pub only_tests: bool,
}

impl TestsUseWhatIsGone<'_> {
    /// In one line.
    pub fn reason(&self) -> String {
        format!("the tests of realm {} use the old behaviour", self.realm)
    }

    /// What is wrong and what to do about it. The compiler's messages go well after it.
    pub fn text(&self) -> String {
        let TestsUseWhatIsGone {
            contract,
            realm,
            branch,
            provider,
            provider_commit,
            ..
        } = self;
        let owner = self
            .owner
            .map_or("The owner".into(), |owner| format!("The owner, {owner:?},"));
        let tests = format!(
            "raise the version of the module of {provider:?} in go.mod to commit \
             {provider_commit} (go get MODULE@{provider_commit}), where there is the old and the \
             new, change these tests to the new, and push"
        );
        if self.only_tests {
            format!(
                "The tests of realm {realm:?} use the old behaviour, which is to go, and as far \
                 as the compiler can tell nothing else there does: without it, the code compiles as \
                 it is, and the tests do not. No patch may change tests. {owner} does it by hand, on branch {branch}: {tests}. \
                 Once that is done, nothing is left that a patch could show to have adapted, as \
                 for that, tests have to fail before it. So the owner also takes {contract:?} out \
                 of what {realm:?} consumes, publishes that with mas apply --withdraw, and then \
                 closes this problem. The removal of the old behaviour is then not tested with \
                 {realm:?}. When the change is finished, {contract:?} is declared again. If no \
                 other realm depends on it, nothing is left that could prove the removal: the old \
                 behaviour then stays, and the change is not finished."
            )
        } else {
            format!(
                "The tests of realm {realm:?} use the old behaviour, which is to go: with the \
                 patch the code compiles without it, and the tests do not. No patch may change \
                 tests. {owner} does it by hand, on branch {branch}: {tests}. Then close this \
                 problem: what is left is adapted by the next patch. No round was used up."
            )
        }
    }
}
