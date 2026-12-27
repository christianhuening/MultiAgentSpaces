//! Asking for evidence and reading the answers. What follows from them is in [`crate::blame`].

use std::collections::{BTreeMap, BTreeSet};

use mas_core::{Constraint, EventKind, Space};
use mas_trust::{
    Digest, FixtureRun, OnOff, Phase, Policy, TaskRole, TestExecution, TestResult,
    VerifiedStatement,
};
use mas_vocab::kinds::{Evidence, IssueState, Patch, Problem, VerifyRequest};
use mas_vocab::{
    out_kind, roles, written_by_merge_actor, written_by_owner, BlobStore, CommitId, Kind,
    KitSelector, Typed, NOTHING_TO_ADAPT, TESTS_FAIL_WITHOUT_PATCH, TESTS_USE_WHAT_IS_GONE,
};

use crate::plan::Plan;
use crate::rules::Rules;
use crate::{MergeActor, MergeError};

/// How often a request is asked whose runs are cut short, by the time limit or by whatever
/// killed them, before that is taken for an answer.
const CUT_SHORT: usize = 3;
/// How often an answer may be out of date because the next one was about other tests, before
/// that is taken for a quarrel between runners.
const OUT_OF_DATE: usize = 3;
/// The pseudo-tests of runs in Go: that the code compiles, and that the tests do.
pub(crate) const COMPILES: &str = "go build ./...";
pub(crate) const TESTS_COMPILE: &str = "go vet ./...";
/// Those about go.mod, the second with the paths of modules after it.
pub(crate) const OWN_GO_MOD: &str = "go build -mod=readonly ./...";
const FROM_PROVIDER: &str = "go.mod takes from the provider: ";
/// What the log of a run says before the reason why the first of these failed.
pub(crate) const OWN_GO_MOD_LOG: [&str; 2] = [
    "It does not build with its own go.mod: ",
    "Its tests do not pass with its own go.mod: ",
];
/// Begin of the test that the adapter for Python has in the place of those in a module that cannot
/// be imported. The rest is the module.
pub(crate) const FAILED_IMPORT: &str = "unittest.loader._FailedTest.";
/// Begin of all that a runner adds to the tests.
pub(crate) const BY_RUNNER: &str = "mas-runner:";

/// Whether somebody wrote this test, as opposed to the adapter and the runner.
pub(crate) fn is_test(id: &str) -> bool {
    ![COMPILES, TESTS_COMPILE, OWN_GO_MOD].contains(&id)
        && !id.starts_with(FROM_PROVIDER)
        && !id.starts_with(BY_RUNNER)
}

/// An answer that verifies.
#[derive(Clone)]
pub(crate) struct Answer {
    /// Id of the evidence tuple.
    pub id: u64,
    pub statement: VerifiedStatement,
    pub log: Digest,
}

impl Answer {
    pub fn run(&self) -> Option<&TestExecution> {
        self.statement.get::<TestExecution>()
    }

    pub fn passed(&self, test: &str) -> bool {
        let run = self.run();
        run.is_some_and(|run| run.passed_tests.iter().any(|t| t == test))
    }

    pub fn failed(&self, test: &str) -> bool {
        let run = self.run();
        run.is_some_and(|run| run.failed_tests.iter().any(|t| t == test))
    }

    pub fn was_broken(&self) -> bool {
        self.run().is_some_and(TestExecution::was_broken)
    }

    /// Whether everything compiled, tests included, so that a test that failed has run.
    pub fn compiled(&self) -> bool {
        !self.failed(COMPILES) && !self.failed(TESTS_COMPILE)
    }

    /// Whether all tests that ran have passed.
    pub fn is_green(&self) -> bool {
        self.run()
            .is_some_and(|run| run.result == TestResult::Passed)
    }

    /// The list of tests that the run was about.
    pub fn manifest(&self) -> Option<&Digest> {
        self.run().map(|run| &run.kit.manifest_digest)
    }

    fn leaves_open(&self, expected: TestResult) -> bool {
        self.run().is_some_and(|run| run.leaves_open(expected))
    }

    /// Whether it shows what a line expects, as far as the run alone can tell.
    pub fn shows(&self, expected: TestResult, policy: &Policy) -> bool {
        self.run().is_some_and(|run| match expected {
            TestResult::Failed => {
                run.result == expected && !run.was_cut_short() && !run.was_broken()
            }
            TestResult::Passed => {
                run.result == expected
                    && run.non_vacuity.executed > 0
                    && run.non_vacuity.skipped <= policy.non_vacuity.max_skipped
            }
        })
    }
}

/// What there is on a list of requests.
#[derive(Default)]
pub(crate) struct Gathered<'a> {
    /// Those with an answer that verifies. An answer that does not, because it is forged,
    /// about something else, or by a key distrusted since, is none: it can neither forestall a
    /// genuine one nor count against the patch.
    ///
    /// The first answer stands. Any merge actor can put the same request out again, and tests
    /// that fail now and then would pass at last if a later answer could outvote it. Only if
    /// the realm has other tests by now than it was about, it is out of date, see
    /// [`MergeActor::gather`].
    pub answered: Vec<(&'a VerifyRequest, Answer)>,
    /// The others, with the number of useless answers there are.
    pub unproven: Vec<(&'a VerifyRequest, usize)>,
    /// Two answers about a realm's tests, if they keep being about different ones.
    pub quarrel: Option<(&'a VerifyRequest, Answer, Answer)>,
    /// Problems whose closing has taken answers back.
    dismissals: Vec<String>,
}

impl<'a> Gathered<'a> {
    pub fn missing(&self) -> String {
        let missing: Vec<String> = self
            .unproven
            .iter()
            .map(|(r, _)| format!("{:?} of {} at {}", r.phase, r.realm, r.subject))
            .collect();
        let mut why = format!("no valid evidence yet: {}", missing.join(", "));
        if !self.dismissals.is_empty() {
            why.push_str(&format!(
                ". What there was does not count since {} was closed",
                self.dismissals.join(" and ")
            ));
        }
        why
    }

    pub fn statements(&self) -> Vec<VerifiedStatement> {
        let answers = self.answered.iter();
        answers.map(|(_, a)| a.statement.clone()).collect()
    }

    /// The answer to the first request, among those for the realm's own tests, that is `such`.
    pub fn own<'b>(
        &'b self,
        such: impl Fn(&VerifyRequest) -> bool,
    ) -> Option<(&'a VerifyRequest, &'b Answer)> {
        let mut answers = self.answered.iter().map(|(request, a)| (*request, a));
        answers.find(|(r, _)| r.kit == KitSelector::PreExisting && such(r))
    }
}

/// What the realm's tests show speaks against a merge that is in the branch already.
pub(crate) const NOT_VOUCHED: &str = "merge-not-vouched-for:";

/// Two runners do not know the same tests of the realm.
pub(crate) const DISAGREE: &str = "runners-disagree:";

/// Key of a problem with what the tests of a realm show, up to the id of the evidence. Once it
/// is closed, everything the runner said about the realm until then is asked again.
pub(crate) fn problem_prefix(contract: &str, what: &str, realm: &str) -> String {
    Problem::key_for(contract, &format!("{what}{realm}#"))
}

/// The run that tells whether the patch is to blame for a run of a realm's own tests that did
/// not pass: the same without the patch. `None` if that is what was run.
pub(crate) fn without_patch(
    request: &VerifyRequest,
    role: TaskRole,
    base: &str,
) -> Option<VerifyRequest> {
    if request.kit != KitSelector::PreExisting {
        // Written for the patched version.
        return None;
    }
    let provider = request.fixture.clone();
    if request.phase == Phase::ProviderVerify {
        // The consumer as it is, against the provider as it is, but without the behaviour
        // that is to go.
        let fixture = provider.map(|f| FixtureRun {
            commit: base.to_owned(),
            old_path: OnOff::Off,
            ..f
        });
        return Some(VerifyRequest {
            fixture,
            ..request.clone()
        });
    }
    if request.subject == request.base {
        return None;
    }
    let fixture = match role {
        // As consumers run before they adapt.
        TaskRole::Adapt => provider.map(|f| FixtureRun {
            old_path: OnOff::On,
            ..f
        }),
        TaskRole::Expand => provider.map(|f| FixtureRun {
            commit: base.to_owned(),
            ..f
        }),
        TaskRole::Contract => Some(FixtureRun {
            realm: request.realm.clone(),
            commit: base.to_owned(),
            old_path: OnOff::Off,
        }),
        TaskRole::Test | TaskRole::Code | TaskRole::Answer => None,
    };
    // The branch as it is, with the tests that it has.
    let tests_from = match role.is_for_ticket() {
        true => request.base.clone(),
        false => request.tests_from.clone(),
    };
    Some(VerifyRequest {
        subject: request.base.clone(),
        phase: Phase::Regression,
        tests_from,
        fixture,
        ..request.clone()
    })
}

/// The answer in an evidence tuple, if it verifies.
pub(crate) fn verified(rules: &Rules, evidence: &Typed<Evidence>) -> Option<Answer> {
    match evidence.verify(&rules.verifier) {
        Ok(statement) => Some(Answer {
            id: evidence.id(),
            statement,
            log: evidence.log.clone(),
        }),
        Err(e) => {
            tracing::warn!(id = evidence.id(), "ignoring evidence: {e}");
            None
        }
    }
}

/// How often the tests have changed after one of these answers, given all answers about the
/// same tests in their order. Several in a row between two changes are one.
fn changes_after(history: &[(u64, Digest)], answers: &[Answer]) -> usize {
    let mut eras = BTreeSet::new();
    let mut era = 0;
    for (i, (id, tests)) in history.iter().enumerate() {
        if i > 0 && history[i - 1].1 != *tests {
            era += 1;
        }
        if answers.iter().any(|a| a.id == *id) {
            eras.insert(era);
        }
    }
    eras.len()
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// Reads the evidence there is at the moment: for requests, given what each is to show, and
    /// for runs without the patch, whose tests are to pass.
    ///
    /// Which tests a realm has depends not only on the commit, but also on its settings and on
    /// the runner. Runs about different tests cannot be compared, and what is different about
    /// them is not the patch's doing. So of all answers about a realm's own tests as of one
    /// commit, those count that are about the same tests as the newest; the others are out of
    /// date and speak neither for nor against anything.
    pub(crate) async fn gather<'a>(
        &self,
        rules: &Rules,
        requests: Vec<(&'a VerifyRequest, TestResult)>,
        controls: &'a [VerifyRequest],
    ) -> Result<(Gathered<'a>, Gathered<'a>), MergeError> {
        let (mut found, mut without) = (Gathered::default(), Gathered::default());
        let mut dismissed = BTreeMap::new();
        let mut all = Vec::new();
        let controls = controls.iter().map(|r| (r, TestResult::Passed, true));
        let requests = requests
            .into_iter()
            .map(|(r, expected)| (r, expected, false));
        for (request, expected, is_control) in requests.chain(controls) {
            let about = (request.contract.as_str(), request.realm.as_str());
            let until = match dismissed.get(&about) {
                Some(until) => *until,
                None => {
                    let mut until = 0;
                    if let Some((id, problem)) = self.dismissed(rules, request).await? {
                        found.dismissals.push(format!("problem {problem}"));
                        until = id;
                    }
                    dismissed.insert(about, until);
                    until
                }
            };
            let answers = self.answers(rules, request, until).await?;
            all.push((request, expected, is_control, answers));
        }

        // By realm and commit, the ids of all answers with the tests they are about.
        let mut histories = BTreeMap::<(&str, &CommitId), Vec<(u64, Digest)>>::new();
        for (request, _, _, answers) in &all {
            if request.kit == KitSelector::PreExisting {
                let of_it = histories.entry((&request.realm, &request.tests_from));
                let ids = answers
                    .iter()
                    .filter_map(|a| Some((a.id, a.manifest()?.clone())));
                of_it.or_default().extend(ids);
            }
        }
        for history in histories.values_mut() {
            history.sort();
        }
        let last = |history: &Vec<(u64, Digest)>| history.last().map(|(id, _)| *id);
        let newest: Vec<u64> = histories.values().filter_map(last).collect();
        let newest: Vec<Answer> = all
            .iter()
            .flat_map(|(_, _, _, answers)| answers)
            .filter(|a| newest.contains(&a.id))
            .cloned()
            .collect();
        for (request, expected, is_control, mut answers) in all {
            let there = if is_control { &mut without } else { &mut found };
            let known = answers.len();
            let own = request.kit == KitSelector::PreExisting;
            let history = histories.get(&(request.realm.as_str(), &request.tests_from));
            let history = history.filter(|_| own).map_or(&[][..], Vec::as_slice);
            let mut old = Vec::new();
            if let Some((_, current)) = history.last() {
                let is_current = |a: &Answer| a.manifest() == Some(current);
                (answers, old) = answers.into_iter().partition(is_current);
            }
            let useless = answers.iter().filter(|a| a.leaves_open(expected)).count();
            let first = answers.iter().position(|a| !a.leaves_open(expected));
            let stands = match first {
                None if useless >= CUT_SHORT => answers.pop(),
                first => first.map(|i| answers.swap_remove(i)),
            };
            if let Some(answer) = stands {
                there.answered.push((request, answer));
                continue;
            }
            there.unproven.push((request, known));
            if there.quarrel.is_none() && changes_after(history, &old) >= OUT_OF_DATE {
                let new = newest
                    .iter()
                    .find(|a| Some(a.id) == history.last().map(|(id, _)| *id));
                let pair = old.pop().zip(new.cloned());
                there.quarrel = pair.map(|(old, new)| (request, old, new));
            }
        }
        Ok((found, without))
    }

    /// The answers to a request that verify, newer than `until`, the oldest first.
    pub(crate) async fn answers(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        until: u64,
    ) -> Result<Vec<Answer>, MergeError> {
        let mut answers = Vec::new();
        for answer in self.all(&request.evidence(&self.config.space)?).await? {
            if answer.id() > until {
                answers.extend(verified(rules, &answer));
            }
        }
        Ok(answers)
    }

    /// Issues a request, unless it is out already.
    pub(crate) async fn ask(&self, request: &VerifyRequest) -> Result<(), MergeError> {
        out_kind(&self.space, &self.config.space, request).await?;
        Ok(())
    }

    /// Up to which id the evidence about a request's realm has been dismissed, and by closing
    /// which problem. `None` if none has.
    ///
    /// Problems about what one run shows have the id of the answer in their key. The others
    /// stay the same whatever is run, and closing them dismisses all that was there when they
    /// were raised.
    ///
    /// For a ticket there is one problem about the tests that fail without the patch, however often
    /// the branch moves. So closing that dismisses what there was until then: whoever closes it has
    /// seen to the tests, not to the run that was the first to show them.
    pub(crate) async fn dismissed(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
    ) -> Result<Option<(u64, String)>, MergeError> {
        let mut last: Option<(u64, String)> = None;
        let (contract, realm) = (&request.contract, &request.realm);
        let by_evidence = [TESTS_FAIL_WITHOUT_PATCH, NOT_VOUCHED, DISAGREE];
        let by_evidence = by_evidence.map(|what| problem_prefix(contract, what, realm));
        let lasting = [TESTS_USE_WHAT_IS_GONE, NOTHING_TO_ADAPT];
        let lasting = lasting.map(|what| Problem::key_for(contract, &format!("{what}{realm}/")));
        let by_evidence = by_evidence.into_iter().map(|prefix| (prefix, true));
        let lasting = lasting.into_iter().map(|prefix| (prefix, false));
        for (prefix, has_id) in by_evidence.chain(lasting) {
            let closed = Problem::template_in(&self.config.space)
                .key(Constraint::Prefix(prefix.clone()))
                .state(IssueState::Closed);
            let is_one_for_all = request.role.is_for_ticket()
                && prefix == problem_prefix(contract, TESTS_FAIL_WITHOUT_PATCH, realm);
            for problem in self.all(&closed).await? {
                if problem.envelope.role == roles::MERGE_ACTOR {
                    // It passed by itself, and what has shown it says the truth.
                    continue;
                }
                // Nothing it could dismiss is newer than itself.
                let id = match problem.key.strip_prefix(&prefix) {
                    Some(id) if has_id && !is_one_for_all => match id.parse::<u64>() {
                        Ok(id) => id,
                        Err(_) => continue,
                    },
                    _ => problem.id(),
                };
                if last.as_ref().is_some_and(|(known, _)| *known >= id) {
                    continue;
                }
                match self.dismisses(rules, request, &problem).await? {
                    Some(raised) => {
                        let id = if has_id { id } else { raised };
                        last = last.max(Some((id, problem.item.key)));
                    }
                    None => tracing::warn!(id = problem.id(), "ignoring a closed problem"),
                }
            }
        }
        Ok(last)
    }

    /// Whether a closed problem takes back what the runner has signed: everybody may write
    /// one. It has to be the end of one that a merge actor raised about these tests, and an
    /// owner of the realm or of the provider has to have closed it, who saw to what had made
    /// them fail. Then the id under which it was raised.
    async fn dismisses(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        closed: &Typed<Problem>,
    ) -> Result<Option<u64>, MergeError> {
        let (verifier, envelope) = (&rules.verifier, &closed.envelope);
        let concerned = [&self.config.realm, &request.realm];
        let provider = request.fixture.as_ref().map(|f| &f.realm);
        let mut owners = concerned.into_iter().chain(provider);
        if !owners.any(|realm| written_by_owner(verifier, envelope, realm)) {
            return Ok(None);
        }
        let open = Problem::template_in(&self.config.space)
            .key(closed.key.as_str())
            .state(IssueState::Open);
        let open = self.happened(&open, envelope.rev, EventKind::Taken).await?;
        let raised = open.iter().find(|open| {
            let raised = |realm: &String| written_by_merge_actor(verifier, &open.envelope, realm);
            concerned.into_iter().any(raised)
        });
        Ok(raised.map(|open| open.id()))
    }

    /// The runs without the patch that are needed to tell whether evidence that does not
    /// satisfy the policy speaks against the patch.
    pub(crate) fn controls(
        &self,
        rules: &Rules,
        patch: &Patch,
        plan: &Plan,
        found: &Gathered<'_>,
    ) -> Vec<VerifyRequest> {
        let mut controls = Vec::new();
        for (request, _) in self.off(rules, plan, found) {
            if let Some(control) = without_patch(request, patch.role, plan.base.as_str()) {
                if !controls.contains(&control) {
                    controls.push(control);
                }
            }
        }
        controls
    }

    /// Requests whose answers do not show what the plan expects.
    pub(crate) fn off<'a, 'b>(
        &self,
        rules: &Rules,
        plan: &Plan,
        found: &'b Gathered<'a>,
    ) -> Vec<(&'a VerifyRequest, &'b Answer)> {
        let answered = found.answered.iter().map(|(request, a)| (*request, a));
        answered
            .filter(|(request, a)| !a.shows(plan.expected(request), &rules.policy))
            .collect()
    }
}
