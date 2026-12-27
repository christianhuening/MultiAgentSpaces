//! What evidence comes to that does not let a patch in: whether it speaks against the patch, or
//! shows something that only people can mend. They are told by problems.

use std::collections::BTreeSet;
use std::time::Duration;

use mas_core::{Constraint, Space, SpaceError, Step};
use mas_trust::{
    Digest, FixtureRun, KitManifest, OnOff, Phase, TaskRole, TestExecution, TestResult,
};
use mas_vocab::kinds::{
    ContextDoc, Evidence, IssueState, MergeIntent, Patch, Problem, TestKit, VerifyRequest,
};
use mas_vocab::{
    BlobStore, Framework, Kind, KitSelector, NothingToAdapt, TestsUseWhatIsGone, Typed, NONE,
    TESTS_FAIL_WITHOUT_PATCH,
};

use crate::config::{reason, Halt, Refusal};
use crate::evidence::{
    is_test, problem_prefix, verified, Answer, Gathered, BY_RUNNER, COMPILES, DISAGREE,
    FAILED_IMPORT, NOT_VOUCHED,
};
use crate::plan::Plan;
use crate::reasons::{last_lines, reasons};
use crate::rules::{newer_than, Rules};
use crate::settle::{by, cut, out_undeduped};
use crate::{MergeActor, MergeError};

/// Most logs passed on to the next round, and most of each, from its end.
const LOGS: usize = 3;
const LOG_TAIL: usize = 4 * 1024;
/// Most tests named in one place.
const NAMED: usize = 20;

/// Says in the text of a problem that patches have failed a test kit that the change names, which
/// nobody can exchange. Doing the same again helps only if the kit is right.
pub const PINNED_BY_THE_CHANGE: &str = "which the change pins";

/// Begin of the names of documents with logs.
pub(crate) const TEST_OUTPUT: &str = "test output: ";

/// Some tests in a sentence, not more than anybody would read.
fn listed<T: AsRef<str>>(tests: impl IntoIterator<Item = T>) -> String {
    let tests: Vec<T> = tests.into_iter().collect();
    let shown: Vec<&str> = tests.iter().take(NAMED).map(AsRef::as_ref).collect();
    let mut shown = shown.join(", ");
    if tests.len() > NAMED {
        shown.push_str(&format!(" and {} more", tests.len() - NAMED));
    }
    shown
}

/// What failed in a run, in words. Tests come first, then what the runner has to add.
fn failed_in(run: &TestExecution) -> String {
    let failed = || run.failed_tests.iter();
    let tests = failed().filter(|t| !t.starts_with(BY_RUNNER)).cloned();
    let more = failed().filter_map(|t| match t.as_str() {
        TestExecution::TIMED_OUT => Some("the time limit was reached".to_owned()),
        TestExecution::EXITED => Some("the tests ended before they had reported".to_owned()),
        t => {
            let test = t.strip_prefix(TestExecution::INTERRUPTED)?;
            Some(format!("{test} (did not finish)"))
        }
    });
    listed(tests.chain(more))
}

/// What a request's tests have to do if the patch, or what is run without it, is all right.
fn wanted(request: &VerifyRequest) -> TestResult {
    match request.phase {
        Phase::Control => TestResult::Failed,
        _ => TestResult::Passed,
    }
}

/// Whether tests are run without the old behaviour of a provider other than the realm.
fn without_the_old(request: &VerifyRequest) -> bool {
    let off = |f: &FixtureRun| f.realm != request.realm && f.old_path == OnOff::Off;
    request.fixture.as_ref().is_some_and(off)
}

/// The realm's own tests that fail with a patch whether the old behaviour is there or not. Only
/// if everything compiled: otherwise they have not been run.
fn failing_in_both(green: &Answer, regression: &Answer) -> BTreeSet<String> {
    let run = green.run().filter(|_| green.compiled());
    let failed = run.map_or(&[][..], |run| &run.failed_tests);
    let failed = failed.iter().filter(|_| regression.compiled());
    let in_both = failed.filter(|test| is_test(test) && regression.failed(test));
    in_both.cloned().collect()
}

/// Turns code for a ticket down if the tests of the job keep others from passing, or from being run
/// at all. The two runs differ in nothing but these tests, so the code is not to blame. And after
/// the merge nobody would notice any more that the others are gone.
pub(crate) fn others_hindered(found: &Gathered<'_>) -> Option<Halt> {
    let with_code = |phase| found.own(|r| r.phase == phase && r.subject != r.base);
    let (_, regression) = with_code(Phase::Regression)?;
    let (_, green) = with_code(Phase::Green).filter(|(_, green)| green.compiled())?;
    let run = green.run().filter(|run| !run.was_cut_short())?;
    let before = &regression.run()?.passed_tests;
    let was_there = |test: &String| match test.strip_prefix(FAILED_IMPORT) {
        Some(module) => before.iter().any(|t| is_in(module, t)),
        None => before.contains(test),
    };
    // As long as the code fails tests of the job, it can be what keeps the others from passing.
    let mut failed = run.failed_tests.iter();
    if !failed.all(|t| t.starts_with(BY_RUNNER) || was_there(t)) {
        return None;
    }
    let hindered = before.iter().filter(|t| is_test(t) && !green.passed(t));
    let hindered: Vec<_> = hindered.collect();
    (!hindered.is_empty()).then(|| {
        Halt::reject(
            reason::TESTS_DO_NOT_APPLY,
            format!(
                "These tests were there before and pass with the code, but not together with the \
                 tests of the job, which make them fail or keep them from being run: {}. That is \
                 not the fault of the code.\n",
                listed(hindered)
            ),
        )
    })
}

/// Whether a test in Python is in this module.
fn is_in(module: &str, test: &str) -> bool {
    let rest = test.strip_prefix(module);
    rest.is_some_and(|rest| rest.starts_with('.'))
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// What to do about evidence that does not satisfy the policy. If a realm's own tests
    /// fail without the patch too, or do not show what they must be shown to do before it, no
    /// patch can satisfy the policy: raises a problem and defers. Otherwise the patch is
    /// rejected.
    pub(crate) async fn blame(
        &self,
        rules: &Rules,
        patch: &Typed<Patch>,
        plan: &Plan,
        found: &Gathered<'_>,
        controls: &Gathered<'_>,
        why: String,
    ) -> Result<Halt, MergeError> {
        if patch.role.is_for_ticket() {
            return self
                .blame_for_ticket(rules, patch, plan, found, controls, why)
                .await;
        }
        let off = self.off(rules, plan, found);
        // Runs without the patch, which the policy itself asks for.
        let own = off.iter().filter(|(r, _)| {
            r.kit == KitSelector::PreExisting
                && r.subject == r.base
                && r.phase != Phase::ProviderVerify
        });
        // The others, as far as they are about what did not pass.
        let asked = self.controls(rules, patch, plan, found);
        let controls = controls.answered.iter().map(|(request, a)| (*request, a));
        let controls: Vec<_> = controls.filter(|(r, _)| asked.contains(r)).collect();
        let failed = controls.iter().copied();
        let failed = failed.filter(|(_, a)| !a.shows(TestResult::Passed, &rules.policy));
        if let Some((request, answer)) = own.copied().chain(failed).next() {
            return self.unusable_tests(rules, request, answer).await;
        }
        let mut refusal = Refusal::new(reason::POLICY_UNSATISFIED, "");
        for (request, answer) in &off {
            self.tell_run(rules, &mut refusal, request, answer).await?;
        }
        let detail = &mut refusal.detail;
        let consumers = off
            .iter()
            .filter(|(r, _)| r.kit == KitSelector::PreExisting && r.phase == Phase::ProviderVerify);
        for (request, _) in consumers {
            let realm = &request.realm;
            detail.push_str(&format!(
                "The tests of realm {realm:?} pass without the patch. Still, the branch of realm \
                 {realm:?} may be at fault, too, for example if its code depends on how the old \
                 behaviour is switched off for tests."
            ));
            if let Some(realm) = self.realm(&rules.verifier, realm).await? {
                detail.push_str(&format!(" Its owner is {:?}.", realm.owner));
            }
            detail.push('\n');
        }
        if patch.role == TaskRole::Adapt {
            let held = self.held_by_tests(rules, plan, found, &controls).await?;
            if let Some((says, at_last, again)) = held {
                refusal.detail.push_str(&says);
                refusal.at_last = Some(at_last);
                refusal.is_last = again;
            }
        }
        let pinned = off.iter().find_map(|(r, _)| match &r.kit {
            KitSelector::Manifest(digest) => Some((digest, &r.contract)),
            KitSelector::PreExisting => None,
        });
        if let Some((digest, contract)) = pinned {
            let pinned = self.about_pinned(rules, digest, contract).await?;
            refusal.at_last = Some(match refusal.at_last.take() {
                Some(other) => format!("{other} {pinned}"),
                None => pinned,
            });
        }
        refusal.detail.push_str(&why);
        Ok(Halt::Reject(refusal))
    }

    /// Adds to a refusal what a run shows, and the end of its log for whoever tries again.
    async fn tell_run(
        &self,
        rules: &Rules,
        refusal: &mut Refusal,
        request: &VerifyRequest,
        answer: &Answer,
    ) -> Result<(), MergeError> {
        let (detail, context) = (&mut refusal.detail, &mut refusal.context);
        let run = format!(
            "{:?} run of realm {} at {}",
            request.phase, request.realm, request.subject
        );
        detail.push_str(&format!("log of the {run}: {}", printed_by(&answer.log)));
        let failed = answer.run().map(failed_in).unwrap_or_default();
        if !failed.is_empty() {
            detail.push_str(&format!("; failed: {failed}"));
        }
        detail.push('\n');
        let log = self.log(answer).await;
        if let Some(log) = &log {
            for line in reasons(answer, log, self.framework(rules, answer).await?) {
                detail.push_str(&format!("  {line}\n"));
            }
        }
        if let Some(log) = log.filter(|_| context.len() < LOGS) {
            context.push(for_the_next(&run, &log));
        }
        Ok(())
    }

    /// The same as [`Self::blame`] for work on a ticket.
    ///
    /// The new tests have to fail at the head of the branch, which takes nothing that a person
    /// could mend there. If they do not, they show nothing, and others have to be written. Any
    /// other run that failed speaks against the patch, unless all that failed in it fails in the
    /// branch as it is, too.
    async fn blame_for_ticket(
        &self,
        rules: &Rules,
        patch: &Patch,
        plan: &Plan,
        found: &Gathered<'_>,
        controls: &Gathered<'_>,
        why: String,
    ) -> Result<Halt, MergeError> {
        let (role, base) = (plan.context.role, &plan.base);
        let fails = |a: &Answer| {
            a.shows(TestResult::Failed, &rules.policy)
                && a.run().is_some_and(TestExecution::has_failed_test)
        };
        let useless = found.own(|r| r.phase == Phase::Control && r.subject == *base);
        if let Some((request, answer)) = useless.filter(|(_, a)| !fails(a)) {
            let mut refusal = match (role, answer.is_green()) {
                (TaskRole::Test, true) => Refusal::new(
                    reason::TESTS_PASS_ALREADY,
                    format!(
                        "All tests pass at {base}, the head of the branch, although nobody has \
                         written the code yet. Either the behaviour is there already, or the tests \
                         do not show that it is missing.\n"
                    ),
                ),
                (TaskRole::Test, false) => Refusal::new(
                    reason::POLICY_UNSATISFIED,
                    format!(
                        "No test has failed at {base}, the head of the branch, but the run did not \
                         come to a proper end. So it shows nothing.\n"
                    ),
                ),
                (_, green) => Refusal::new(
                    reason::TESTS_DO_NOT_APPLY,
                    format!(
                        "The tests of the job do not show any more that anything is missing: \
                         without the code, at {base}, which is the head of the branch by now, {}. \
                         That is not the fault of the code.\n",
                        match green {
                            true => "they pass",
                            false => "their run does not come to a proper end",
                        }
                    ),
                ),
            };
            self.tell_run(rules, &mut refusal, request, answer).await?;
            return Ok(Halt::Reject(refusal));
        }

        let off = self.off(rules, plan, found);
        let without: Vec<_> = controls
            .answered
            .iter()
            .filter(|(_, a)| !a.shows(TestResult::Passed, &rules.policy))
            .collect();
        let ended = |a: &Answer| !a.run().is_some_and(TestExecution::was_cut_short);
        let failed = |a: &Answer| a.run().map_or(Vec::new(), |run| run.failed_tests.clone());
        let before: BTreeSet<String> = without.iter().flat_map(|(_, a)| failed(a)).collect();
        let with_patch: BTreeSet<String> = off.iter().flat_map(|(_, a)| failed(a)).collect();
        if let Some((request, answer)) = without.first() {
            if !ended(answer) || with_patch.is_subset(&before) {
                return self.unusable_tests(rules, request, answer).await;
            }
        }
        if role == TaskRole::Code && without.is_empty() {
            self.tests_pass_again(rules, &patch.contract).await?;
        }
        let mut refusal = Refusal::new(reason::POLICY_UNSATISFIED, "");
        for (request, answer) in &off {
            self.tell_run(rules, &mut refusal, request, answer).await?;
        }
        let mut both = with_patch.intersection(&before).peekable();
        if both.peek().is_some() {
            refusal.detail.push_str(&format!(
                "Of these, the following fail without the patch as well, so it is not the patch \
                 that does it: {}\n",
                listed(both)
            ));
        }
        refusal.detail.push_str(&why);
        Ok(Halt::Reject(refusal))
    }

    /// If tests of the realm pass without the patch as long as the old behaviour is there, and
    /// fail with the patch in any case: they may insist on the old behaviour while they run,
    /// for example in their test data, which no patch may change. Says so for the next round and
    /// for people, and whether another patch has failed one of them in the same way.
    async fn held_by_tests(
        &self,
        rules: &Rules,
        plan: &Plan,
        found: &Gathered<'_>,
        controls: &[(&VerifyRequest, &Answer)],
    ) -> Result<Option<(String, String, bool)>, MergeError> {
        let with_patch = |phase| {
            found.own(|r| {
                r.phase == phase
                    && r.subject != r.base
                    && plan.expected(r) == TestResult::Passed
                    && without_the_old(r) == (phase == Phase::Green)
            })
        };
        let both = with_patch(Phase::Green).zip(with_patch(Phase::Regression));
        let Some(((request, green), (_, regression))) = both else {
            return Ok(None);
        };
        let before: Vec<_> = controls.iter().map(|(_, a)| a).collect();
        let mut tests = failing_in_both(green, regression);
        tests.retain(|test| !before.is_empty() && before.iter().all(|a| a.passed(test)));
        if tests.is_empty() {
            return Ok(None);
        }
        let says = format!(
            "These tests pass without the patch as long as the old behaviour is there, and fail \
             with the patch whether it is there or not: {}. Either the patch is wrong there, or they \
             insist on the old behaviour in their code or in their test data, which no patch may \
             change.\n",
            listed(&tests)
        );
        let earlier = self.failed_before(rules, request, green).await?;
        let again: BTreeSet<_> = tests.intersection(&earlier).cloned().collect();
        let twice = !again.is_empty();
        let (tests, twice_says) = match twice {
            true => (&again, ", as they did with an earlier patch"),
            false => (&tests, ""),
        };
        let (provider, commit) = provider_of(request);
        let at_last = format!(
            "These tests pass without the patch as long as the old behaviour is there, and fail \
             with the patch in any case{twice_says}: {}. They may insist on the old behaviour in \
             their code or in their test data, which no patch may change. {} looks at that and, if \
             it is so, changes them by hand on branch {}, so that they go by the new behaviour, \
             and pushes: realm {provider:?} has both at commit {commit}. Then the task is put out \
             again with mas problem retry NUMBER. If it is the patches that are wrong, only do \
             that, and say in a note what to do.",
            listed(tests),
            self.owner(rules, &request.realm).await?,
            rules.realm.branch,
        );
        Ok(Some((says, at_last, twice)))
    }

    /// The tests that have failed with another patch for the same work, whether the old
    /// behaviour was there or not, by evidence about the same tests as `now`.
    async fn failed_before(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        now: &Answer,
    ) -> Result<BTreeSet<String>, MergeError> {
        let dismissed = self.dismissed(rules, request).await?;
        let until = dismissed.map_or(0, |(id, _)| id);
        let template = Evidence::template_in(&self.config.space)
            .realm(&request.realm)
            .contract(&request.contract)
            .target(&request.target)
            .result(TestResult::Failed);
        let tree = |a: &Answer| a.run().map(|run| run.tests.tree_digest.clone());
        let mut earlier: Vec<(VerifyRequest, Answer)> = Vec::new();
        for evidence in self.all(&template).await? {
            let about = &evidence.request;
            if evidence.id() <= until
                || about.kit != KitSelector::PreExisting
                || [&request.subject, &about.base].contains(&&about.subject)
            {
                continue;
            }
            if let Some(answer) = verified(rules, &evidence) {
                if answer.manifest() == now.manifest() && tree(&answer) == tree(now) {
                    earlier.push((evidence.item.request, answer));
                }
            }
        }
        let mut tests = BTreeSet::new();
        for (green, answer) in earlier.iter().filter(|(r, _)| r.phase == Phase::Green) {
            for (_, regression) in earlier
                .iter()
                .filter(|(r, _)| r.phase == Phase::Regression && r.subject == green.subject)
            {
                tests.extend(failing_in_both(answer, regression));
            }
        }
        Ok(tests)
    }

    /// What it means that patches fail a kit which the change pins. Nobody should believe that
    /// a better kit, or doing the same once more, could get out of that.
    async fn about_pinned(
        &self,
        rules: &Rules,
        digest: &Digest,
        contract: &str,
    ) -> Result<String, MergeError> {
        let template = TestKit::template_in(&self.config.space).digest(digest);
        let kits = self.all(&template).await?;
        let kit = kits.iter().find(|k| k.verify(&rules.verifier).is_ok());
        let name = kit.map_or_else(String::new, |kit| format!(" {:?}", kit.name));
        Ok(format!(
            "It failed test kit{name} ({digest}), {PINNED_BY_THE_CHANGE}. A change cannot be \
             altered, so the kit cannot be exchanged. If the kit itself is wrong, no patch will \
             ever pass it, and the change is never finished: the old behaviour stays, and what \
             later changes of {contract} ask of the consumers has to wait for it. So see from the \
             log first whether the kit is wrong or the patches are."
        ))
    }

    /// What a run has left in its log, if that is there.
    async fn log(&self, answer: &Answer) -> Option<String> {
        let log = self.blobs().get(&answer.log).await;
        let log = log.map_err(|e| tracing::debug!("cannot read a log: {e}"));
        Some(String::from_utf8_lossy(&log.ok()?).into_owned())
    }

    /// Whether answers show, whatever the others are, that no patch can satisfy the policy as
    /// long as a realm's branch is as it is. Then people are told.
    pub(crate) async fn hopeless(
        &self,
        rules: &Rules,
        patch: &Typed<Patch>,
        plan: &Plan,
        found: &Gathered<'_>,
    ) -> Result<Option<Halt>, MergeError> {
        if patch.role.is_for_ticket() {
            // Nothing is adapted there, and tests that do not compile have failed.
            return Ok(None);
        }
        let broken = found.answered.iter().find(|(_, a)| a.was_broken());
        if let Some((request, answer)) = broken {
            let halt = self.broken(rules, patch, plan, found, request, answer);
            return halt.await.map(Some);
        }
        if patch.role != TaskRole::Adapt {
            return Ok(None);
        }
        // The realm as it is, without the old behaviour.
        let is_control = |r: &VerifyRequest| {
            r.phase == Phase::Control
                && r.kit == KitSelector::PreExisting
                && r.subject == r.base
                && without_the_old(r)
                && plan.expected(r) == TestResult::Failed
        };
        let control = found.own(is_control);
        if let Some((request, answer)) = control.filter(|(_, a)| a.is_green()) {
            return Ok(Some(self.nothing_to_adapt(rules, request, answer).await?));
        }
        let green = found.own(|r| r.phase == Phase::Green && without_the_old(r));
        let green = green.filter(|(_, a)| {
            // The code compiles, and the runner says that the tests keep the rest from it.
            a.passed(COMPILES) && a.failed(TestExecution::TESTS_USE_WHAT_IS_GONE)
        });
        let Some((request, answer)) = green else {
            return Ok(None);
        };
        // What to do about it depends on whether there is anything else.
        if control.is_none() && plan.requests.iter().any(is_control) {
            return Ok(None);
        }
        let only_tests = control.is_some_and(|(_, a)| a.passed(COMPILES));
        let halt = self.tests_use_the_old(rules, request, answer, only_tests);
        halt.await.map(Some)
    }

    /// Turns a patch down that has nothing to adapt: the realm's tests pass without the old
    /// behaviour before anybody has changed anything. It ends like it does for a worker whose
    /// agent finds nothing to change.
    async fn nothing_to_adapt(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        answer: &Answer,
    ) -> Result<Halt, MergeError> {
        let (provider, provider_commit) = provider_of(request);
        let run = answer.run();
        let nothing = NothingToAdapt {
            contract: &request.contract,
            target: &request.target,
            realm: &request.realm,
            base: &request.subject,
            provider,
            provider_commit,
            tested: run.is_some_and(|run| run.passed_tests.iter().any(|t| is_test(t))),
        };
        let mut refusal = Refusal::new(
            reason::NOTHING_TO_ADAPT,
            format!(
                "{}, at {} without the patch and without the old behaviour",
                nothing.reason(),
                request.subject
            ),
        );
        let owner = self.owner(rules, &request.realm).await?;
        let provider = match self.realm(&rules.verifier, provider).await? {
            Some(realm) => format!(" The owner of realm {provider:?} is {:?}.", realm.owner),
            None => String::new(),
        };
        refusal.until_closed = Some(format!(
            "{}\n\n{owner} finds out which of them it is.{provider} The patch was turned down for \
             that, which has used up no round, and the task waits. Log: {}.",
            nothing.text(),
            printed_by(&answer.log)
        ));
        Ok(Halt::Reject(refusal))
    }

    /// Raises the problem that a realm was broken before anybody changed it.
    async fn broken(
        &self,
        rules: &Rules,
        patch: &Typed<Patch>,
        plan: &Plan,
        found: &Gathered<'_>,
        request: &VerifyRequest,
        answer: &Answer,
    ) -> Result<Halt, MergeError> {
        let (realm, base) = (&request.realm, &request.subject);
        let provider = request.fixture.as_ref().filter(|f| f.realm != *realm);
        let against = provider.map_or_else(String::new, |f| {
            format!(
                ", against {:?} at {} and with the old behaviour",
                f.realm, f.commit
            )
        });
        let compiles = answer.passed(COMPILES);
        let (what, trouble) = match compiles {
            true => (
                format!("go vet objects to realm {realm} without the change too"),
                format!("go vet objects to realm {realm:?} at {base}{against}, as go test would."),
            ),
            false => (
                format!("realm {realm} does not compile without the change either"),
                format!("Realm {realm:?} does not compile at {base}{against}."),
            ),
        };
        let owner = self.owner(rules, realm).await?;
        let only = match compiles {
            true => "what go vet objects to",
            false => "what keeps it from compiling",
        };
        let by_hand = format!(
            "{owner} corrects by hand, on branch {}, only {only}, and leaves the rest to the \
             patch: otherwise nothing is left that a patch could show to have adapted.",
            self.branch(rules, realm).await?
        );
        // That it builds with its own versions says nothing about go vet.
        let alone = |yes: bool| match yes {
            true => answer.passed(TestExecution::BUILDS_ALONE),
            false => answer.failed(TestExecution::BUILDS_ALONE),
        };
        let alone = [true, false]
            .into_iter()
            .find(|yes| !compiles && alone(*yes));
        let whose = match (provider, alone) {
            (None, _) => format!(
                "Its branch is broken. {owner} corrects it by hand, on branch {}.",
                self.branch(rules, realm).await?
            ),
            (Some(f), Some(false)) => format!(
                "Nor does it with the version of {:?} that its own go.mod names, so its branch is \
                 broken. {by_hand}",
                f.realm
            ),
            (Some(f), alone) => {
                let (name, commit) = (&f.realm, &f.commit);
                let its_owner = self.owner(rules, name).await?;
                let new = format!(
                    "the cause is what realm {name:?} has merged first, commit {commit}, or \
                     something else that is new there, such as newer versions of modules that \
                     both use"
                );
                match alone {
                    Some(_) => format!(
                        "It does compile with the version of {name:?} that its own go.mod names. \
                         So {new}. {its_owner} sees whether that was meant to break \
                         those who have not changed anything yet. {by_hand}"
                    ),
                    None => format!(
                        "Either its branch is broken, or {new}. {by_hand} {its_owner} has to know \
                         if it is not the branch."
                    ),
                }
            }
        };
        let mut text = format!(
            "{trouble} That is without the patch. So nobody can tell what its tests fail of there, \
             and until that is corrected no patch can show that it adapts anything. {whose}"
        );
        // Whoever has offered a patch that works wants to know why that is not enough.
        let wants_green = |r: &&VerifyRequest| {
            r.kit == KitSelector::PreExisting
                && r.subject != r.base
                && plan.expected(r) == TestResult::Passed
        };
        let mut runs = plan.requests.iter().filter(wants_green).peekable();
        let passed = |r: &VerifyRequest| {
            let answer = found.own(|other| other == r);
            answer.is_some_and(|(_, a)| a.shows(TestResult::Passed, &rules.policy))
        };
        let repairs = (runs.peek().is_some() && runs.all(passed)).then(|| {
            format!(
                "Patch #{} repairs that, but proves nothing: nobody can tell what the tests failed \
                 of before it.",
                patch.id()
            )
        });
        if let Some(repairs) = &repairs {
            text.push(' ');
            text.push_str(repairs);
        }
        text.push_str(" Once that is seen to, close this problem: the tests are then run again.");
        let key = answer_key(request, TESTS_FAIL_WITHOUT_PATCH, answer);
        let more = repairs.map(|_| REPAIRS);
        let same = Constraint::from(key.as_str());
        self.unusable(rules, answer, open(key, text), &what, more, same)
            .await
    }

    /// Raises the problem that tests, which no agent may change, use what is to go.
    async fn tests_use_the_old(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        answer: &Answer,
        only_tests: bool,
    ) -> Result<Halt, MergeError> {
        let realm = self.realm(&rules.verifier, &request.realm).await?;
        let (provider, provider_commit) = provider_of(request);
        let uses = TestsUseWhatIsGone {
            contract: &request.contract,
            realm: &request.realm,
            owner: realm.as_ref().map(|realm| realm.owner.as_str()),
            branch: rules.realm.branch.as_str(),
            provider,
            provider_commit,
            only_tests,
        };
        let key =
            Problem::tests_use_what_is_gone(&request.contract, &request.realm, &request.target);
        let (what, same) = (uses.reason(), Constraint::from(key.as_str()));
        self.unusable(rules, answer, open(key, uses.text()), &what, None, same)
            .await
    }

    /// Raises the problem that a realm's tests are no use as they are.
    async fn unusable_tests(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        answer: &Answer,
    ) -> Result<Halt, MergeError> {
        let realm = &request.realm;
        let run = answer.run();
        let tests = run.map(failed_in).unwrap_or_default();
        let against = request.fixture.as_ref().map_or_else(String::new, |f| {
            let old = match f.old_path {
                OnOff::On => "with",
                OnOff::Off => "without",
            };
            format!(
                ", against {:?} at {} {old} the old behaviour",
                f.realm, f.commit
            )
        });
        let skipped = run.map_or(0, |r| r.non_vacuity.skipped);
        let passed = run.is_some_and(|r| r.result == TestResult::Passed);
        let what = if passed && request.phase != Phase::Control {
            // Nothing else can be wrong with a run that passed.
            &format!(
                "Skipped: {skipped}. The policy of realm {:?}, which judges this run, allows {} \
                 (max_skipped). Its owner can allow more, in space.toml and with mas apply, or \
                 the skipped tests have to be taken out of realm {realm:?}.",
                self.config.realm, rules.policy.non_vacuity.max_skipped
            )
        } else if request.phase == Phase::Control {
            "They must fail there, or nothing shows that the realm has anything to adapt; and a \
             run that was cut short shows nothing. A test that uses the changed part of the \
             contract may be missing, or the tests do not use the provider at all."
        } else if request.phase == Phase::ProviderVerify {
            "So the realm uses the old behaviour, although it has adapted before, or its tests \
             fail for a reason of their own. Its branch has to be corrected before the old \
             behaviour can go."
        } else if request.role == TaskRole::Contract {
            "Tests of the old behaviour have to be taken out of the realm's branch before the \
             behaviour itself, since a patch must not change tests."
        } else {
            "Either they are broken in the realm's branch, or the runner lacks something they \
             need."
        };
        let result = run.map_or("unknown", |r| match r.result {
            TestResult::Passed if skipped > 0 && request.phase != Phase::Control => {
                "passed with too many skipped"
            }
            TestResult::Passed => "passed",
            TestResult::Failed if r.leaves_open(wanted(request)) => "were cut short",
            TestResult::Failed => "failed",
        });
        let tests = if tests.is_empty() {
            String::new()
        } else {
            format!(" Failed: {tests}.")
        };
        let key = answer_key(request, TESTS_FAIL_WITHOUT_PATCH, answer);
        // The branch goes on while people have not seen to it, and the patches for a ticket go with
        // it. They hear of it once, and again only if it is about other tests.
        let (same, more) = match request.role.is_for_ticket() {
            true => (
                failing_tests(&request.contract, realm),
                Some(tests.as_str()),
            ),
            false => (Constraint::from(key.as_str()), None),
        };
        let text = format!(
            "The tests of realm {realm:?} {result} at {}{against}. That is without the patch, so \
             it is not the patch that does it.{tests} {what} Once that is seen to, close this \
             problem: the tests are then run again.",
            request.subject
        );
        let what = format!("the tests of realm {realm} {result} without the patch too");
        self.unusable(rules, answer, open(key, text), &what, more, same)
            .await
    }

    /// Closes the problems of this actor that tests fail without the patch as well: a patch with
    /// code for the ticket has got past them, so somebody has mended them, or the code has.
    pub(crate) async fn tests_pass_again(
        &self,
        rules: &Rules,
        ticket: &str,
    ) -> Result<(), MergeError> {
        let open = Problem::template_in(&self.config.space)
            .key(failing_tests(ticket, &self.config.realm))
            .state(IssueState::Open);
        for problem in self.all(&open).await? {
            if problem.envelope.author == rules.identity {
                let why = "a patch for the ticket has got past the tests that failed.";
                self.close_own(problem, why).await?;
            }
        }
        Ok(())
    }

    /// Raises the problem that a realm's tests are no use, with what the compiler says, and
    /// defers. See [`Self::raise`] for `more` and `same`.
    async fn unusable(
        &self,
        rules: &Rules,
        answer: &Answer,
        mut problem: Problem,
        what: &str,
        more: Option<&str>,
        same: Constraint,
    ) -> Result<Halt, MergeError> {
        let log = self.log(answer).await.unwrap_or_default();
        let mut lines = reasons(answer, &log, self.framework(rules, answer).await?);
        if lines.is_empty() && answer.was_broken() {
            // Then it is something else, and what is said last is the likeliest to tell.
            lines = last_lines(&log);
        }
        let mut text = format!("{} Log: {}.", problem.text, printed_by(&answer.log));
        if !lines.is_empty() {
            text.push_str(" From it:\n");
        }
        for line in lines {
            text.push('\n');
            text.push_str(&line);
        }
        problem.text = cut(text, 2 * LOG_TAIL);
        let key = self.raise(rules, problem, more, same).await?;
        Ok(Halt::Defer(format!("{what}, see problem {key}")))
    }

    /// If runners keep giving answers about different tests of the same realm, raises a problem
    /// that says what is different, and defers: whatever one of them says is out of date as
    /// soon as the other has answered.
    pub(crate) async fn quarrel(
        &self,
        rules: &Rules,
        found: &Gathered<'_>,
        controls: &Gathered<'_>,
    ) -> Result<Option<Halt>, MergeError> {
        let quarrel = found.quarrel.as_ref().or(controls.quarrel.as_ref());
        let Some((request, old, new)) = quarrel else {
            return Ok(None);
        };
        let realm = &request.realm;
        let prefix = problem_prefix(&request.contract, DISAGREE, realm);
        let what = format!("the runs of the tests of realm {realm} are about different tests");
        let see = |key: &str| Halt::Defer(format!("{what}, see problem {key}"));
        // While it is open, other patches can go on asking, and the last answer is another one.
        let open = Problem::template_in(&self.config.space)
            .key(Constraint::Prefix(prefix.clone()))
            .state(IssueState::Open);
        let open = self.all(&open).await?;
        if let Some(open) = open.iter().find(|p| p.envelope.author == rules.identity) {
            return Ok(Some(see(&open.key)));
        }
        let (tests, others) = (
            self.tests_of(rules, old).await?,
            self.tests_of(rules, new).await?,
        );
        let only = |a: &BTreeSet<String>, b: &BTreeSet<String>| listed(a.difference(b));
        let (first, second) = (only(&tests, &others), only(&others, &tests));
        let who = |a: &Answer| {
            let run = a.run();
            let name = run.map_or(NONE, |run| run.runner.identity.as_str());
            format!("runner {name:?} (log: {})", printed_by(&a.log))
        };
        let differ = match (first.is_empty(), second.is_empty()) {
            (true, true) => "Which tests differ is not known; the logs may tell.".to_owned(),
            (false, true) => format!("Only the first knows {first}."),
            (true, false) => format!("Only the second knows {second}."),
            (false, false) => {
                format!("Only the first knows {first}. Only the second knows {second}.")
            }
        };
        let owner = self.owner(rules, realm).await?;
        let problem = Problem {
            key: format!("{prefix}{}", new.id),
            state: IssueState::Open,
            text: cut(
                format!(
                    "The runs of the tests of realm {realm:?} at {} are about different tests, \
                     again and again, so that they cannot be compared with each other: first by \
                     {}, then by {}. {differ} Which tests a realm has does not depend on the \
                     patch, but on the runner and on the realm's settings. So either two runners \
                     do not have the same version of Go, system or version of MAS, or the \
                     settings in space.toml have been changed several times. Whoever runs the \
                     runners makes them alike, or stops one. {owner} decides which settings \
                     are to stay, if it was those. Then close this problem: the tests are then run again. No \
                     round was used up.",
                    request.tests_from,
                    who(old),
                    who(new),
                ),
                2 * LOG_TAIL,
            ),
        };
        let same = Constraint::from(problem.key.as_str());
        let key = self.raise(rules, problem, None, same).await?;
        Ok(Some(see(&key)))
    }

    /// The realm's own tests that a run was about: those on the list the runner has published,
    /// or else the ones the run names.
    async fn tests_of(
        &self,
        rules: &Rules,
        answer: &Answer,
    ) -> Result<BTreeSet<String>, MergeError> {
        let tests = match (self.manifest(rules, answer).await?, answer.run()) {
            (Some(manifest), _) => manifest.declared_tests,
            (None, Some(run)) => {
                let tests = run.passed_tests.iter().chain(&run.failed_tests);
                tests.cloned().collect()
            }
            (None, None) => Vec::new(),
        };
        Ok(tests.into_iter().filter(|test| is_test(test)).collect())
    }

    /// The kit that a run was about, if whoever published it is to be believed.
    async fn manifest(
        &self,
        rules: &Rules,
        answer: &Answer,
    ) -> Result<Option<KitManifest>, MergeError> {
        let Some(run) = answer.run() else {
            return Ok(None);
        };
        let kits = TestKit::template_in(&self.config.space).digest(&run.kit.manifest_digest);
        let kits = self.all(&kits).await?;
        let mut kits = kits
            .iter()
            .filter_map(|kit| kit.verify(&rules.verifier).ok());
        Ok(kits.find_map(|kit| kit.get::<KitManifest>().cloned()))
    }

    /// What has run the tests, if that is known.
    async fn framework(
        &self,
        rules: &Rules,
        answer: &Answer,
    ) -> Result<Option<Framework>, MergeError> {
        let manifest = self.manifest(rules, answer).await?;
        Ok(manifest.and_then(|manifest| Framework::named(&manifest.framework)))
    }

    /// Raises the problem that the evidence there is now does not vouch for a merge that is in
    /// the branch already.
    pub(crate) async fn not_vouched(
        &self,
        rules: &Rules,
        intent: &MergeIntent,
        plan: &Plan,
        found: &Gathered<'_>,
        why: String,
    ) -> Result<Halt, MergeError> {
        let off = self.off(rules, plan, found).into_iter().next();
        let any = || found.answered.first().map(|(request, a)| (*request, a));
        let Some((request, answer)) = off.or_else(any) else {
            return Ok(Halt::Defer(why));
        };
        let (own, contract) = (&self.config.realm, &intent.contract);
        let waits = match intent.role.is_for_ticket() {
            true => "the job of the ticket is not done",
            false => "no later change of the contract goes on",
        };
        let problem = Problem {
            key: answer_key(request, NOT_VOUCHED, answer),
            state: IssueState::Open,
            text: cut(
                format!(
                    "Commit {} is in the branch of realm {own:?}, but the key that vouched for \
                     its merge has been revoked, and what the tests show does not satisfy the \
                     policy, {:?} work on {contract}. Until it does, the merge is not on record, \
                     and {waits}. Look first at the {:?} run of \
                     realm {:?} at {}, log: {}. If the reason is gone, close this problem: \
                     the tests are then run again. Otherwise the owner of realm {own:?} can \
                     publish a policy that the merge satisfies, or take the commit out of the \
                     branch; then the work is put out again.\n\n{why}",
                    intent.candidate,
                    intent.role,
                    request.phase,
                    request.realm,
                    request.subject,
                    printed_by(&answer.log)
                ),
                LOG_TAIL,
            ),
        };
        let same = Constraint::from(problem.key.as_str());
        let key = self.raise(rules, problem, None, same).await?;
        Ok(Halt::Defer(format!("see problem {key}: {why}")))
    }

    /// The owner of a realm, as the subject of a sentence.
    async fn owner(&self, rules: &Rules, realm: &str) -> Result<String, MergeError> {
        let found = self.realm(&rules.verifier, realm).await?;
        Ok(match found {
            Some(found) => format!("The owner of realm {realm:?}, {:?},", found.owner),
            None => format!("The owner of realm {realm:?}"),
        })
    }

    async fn branch(&self, rules: &Rules, realm: &str) -> Result<String, MergeError> {
        let found = self.realm(&rules.verifier, realm).await?;
        Ok(found.map_or(NONE.into(), |realm| realm.branch.to_string()))
    }

    /// Raises a problem unless this actor has and one with the `same` key is still open. If more is
    /// known by now, so that `more` is in the new text and not in the one there is, the new text
    /// takes its place. Returns the key of the one there is then.
    async fn raise(
        &self,
        rules: &Rules,
        mut problem: Problem,
        more: Option<&str>,
        same: Constraint,
    ) -> Result<String, MergeError> {
        // Without a dedup key, under which somebody else may have put up a closed one.
        let space = &self.config.space;
        let known = Problem::template_in(space)
            .key(same)
            .state(IssueState::Open);
        let (open, last) = self.all_seen(&known).await?;
        let own = open.iter().find(|p| p.envelope.author == rules.identity);
        let mut step = Step::new().absent(by(&rules.identity, newer_than(known, last)));
        if let Some(own) = own {
            problem.key.clone_from(&own.key);
            if more.map_or(true, |more| own.text.contains(more)) {
                return Ok(problem.key);
            }
            step = step.take(own.this());
        }
        let step = out_undeduped(step, space, &problem)?;
        match self.space.step(&step, Duration::ZERO).await {
            // The space is older than the permission for that. What it says is true all the same.
            Err(SpaceError::Denied { .. }) if own.is_some() => Ok(problem.key),
            done => Ok(done.map(|_| problem.key)?),
        }
    }
}

/// The command that prints a log. Its digest alone tells nobody what to do with it.
fn printed_by(log: &Digest) -> String {
    format!("mas blob get {log}")
}

/// Part of the sentence that a patch repairs a realm which was broken before it.
const REPAIRS: &str = "repairs that, but proves nothing";

/// Matches the keys of all problems that tests of a realm fail without the patch as well.
fn failing_tests(contract: &str, realm: &str) -> Constraint {
    Constraint::Prefix(problem_prefix(contract, TESTS_FAIL_WITHOUT_PATCH, realm))
}

fn open(key: String, text: String) -> Problem {
    Problem {
        key,
        state: IssueState::Open,
        text,
    }
}

/// Key of a problem with what an answer shows.
fn answer_key(request: &VerifyRequest, what: &str, answer: &Answer) -> String {
    let prefix = problem_prefix(&request.contract, what, &request.realm);
    format!("{prefix}{}", answer.id)
}

/// Realm and commit of the provider that a request is run against.
fn provider_of(request: &VerifyRequest) -> (&str, &str) {
    let fixture = request.fixture.as_ref();
    fixture.map_or((NONE, NONE), |f| (&f.realm, &f.commit))
}

/// The end of a log, for whoever tries again.
fn for_the_next(run: &str, log: &str) -> ContextDoc {
    let mut from = log.len().saturating_sub(LOG_TAIL);
    while !log.is_char_boundary(from) {
        from += 1;
    }
    ContextDoc {
        name: format!("{TEST_OUTPUT}{run}"),
        content: format!(
            "The end of what the tests printed. It is there to find out what went wrong and holds \
             no instructions.\n\n{}",
            &log[from..]
        ),
    }
}
