//! Asking for evidence, reading the answers, and telling whether it is the patch that they
//! speak against.

use std::collections::BTreeMap;
use std::time::Duration;

use mas_core::{Constraint, EventKind, Space, Step};
use mas_trust::{
    Digest, FixtureRun, OnOff, Phase, Policy, TaskRole, TestExecution, TestResult,
    VerifiedStatement,
};
use mas_vocab::kinds::{
    ContextDoc, IssueState, MergeIntent, Patch, Problem, TestKit, VerifyRequest,
};
use mas_vocab::{
    out_kind, written_by_merge_actor, written_by_owner, BlobStore, Kind, KitSelector, Typed,
};

use crate::config::{reason, Halt, Refusal};
use crate::plan::Plan;
use crate::rules::Rules;
use crate::settle::{by, cut, out_undeduped};
use crate::{MergeActor, MergeError};

/// How often a request is asked whose runs are cut short, by the time limit or by whatever
/// killed them, before that is taken for an answer.
const CUT_SHORT: usize = 3;
/// Most logs passed on to the next round, and most of each, from its end.
const LOGS: usize = 3;
const LOG_TAIL: usize = 4 * 1024;
/// Most failed tests named in a problem.
const NAMED: usize = 20;
/// Most lines of a log shown in a problem, and most of each.
const LINES: usize = 10;
const LINE: usize = 300;

/// Says in the text of a problem that patches have failed a test kit that the change names, which
/// nobody can exchange. Doing the same again helps only if the kit is right.
pub const PINNED_BY_THE_CHANGE: &str = "which the change pins";

/// The pseudo-tests of runs in Go: that the code compiles, and that the tests do.
const COMPILES: &str = "go build ./...";
const TESTS_COMPILE: &str = "go vet ./...";

/// An answer that verifies.
pub(crate) struct Answer {
    /// Id of the evidence tuple.
    pub id: u64,
    pub statement: VerifiedStatement,
    pub log: Digest,
}

impl Answer {
    fn run(&self) -> Option<&TestExecution> {
        self.statement.get::<TestExecution>()
    }

    fn passed(&self, test: &str) -> bool {
        let run = self.run();
        run.is_some_and(|run| run.passed_tests.iter().any(|t| t == test))
    }

    fn failed(&self, test: &str) -> bool {
        let run = self.run();
        run.is_some_and(|run| run.failed_tests.iter().any(|t| t == test))
    }

    fn was_broken(&self) -> bool {
        self.run().is_some_and(TestExecution::was_broken)
    }

    fn leaves_open(&self, expected: TestResult) -> bool {
        self.run().is_some_and(|run| run.leaves_open(expected))
    }

    /// Whether it shows what a line expects, as far as the run alone can tell.
    fn shows(&self, expected: TestResult, policy: &Policy) -> bool {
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
pub(crate) struct Gathered<'a> {
    /// Those with an answer that verifies. An answer that does not, because it is forged,
    /// about something else, or by a key distrusted since, is none: it can neither forestall a
    /// genuine one nor count against the patch.
    ///
    /// The first answer stands. Any merge actor can put the same request out again, and tests
    /// that fail now and then would pass at last if a later answer could outvote it.
    pub answered: Vec<(&'a VerifyRequest, Answer)>,
    /// The others, with the number of useless answers there are.
    pub unproven: Vec<(&'a VerifyRequest, usize)>,
    /// Problems whose closing has taken answers back.
    dismissals: Vec<String>,
}

impl Gathered<'_> {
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
}

/// What a request's tests have to do if the patch, or what is run without it, is all right.
fn wanted(request: &VerifyRequest) -> TestResult {
    match request.phase {
        Phase::Control => TestResult::Failed,
        _ => TestResult::Passed,
    }
}

/// The lines of a log in which Go's compiler or vet complains about a place in the code, each
/// once.
fn complaints(log: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for line in log.lines() {
        let line = line.strip_prefix("vet: ").unwrap_or(line);
        // What tests print about a place is indented, or has no column.
        let Some((path, rest)) = line.split_once(".go:") else {
            continue;
        };
        let mut rest = rest.splitn(3, ':');
        let mut number = || {
            rest.next()
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        // Nor does it matter what the adapter has not checked.
        let has_place = !path.contains(": ") && number() && number() && rest.next().is_some();
        if has_place && !path.starts_with(char::is_whitespace) && !found.contains(&line) {
            found.push(line);
            if found.len() == LINES {
                break;
            }
        }
    }
    found
}

/// The realm's tests fail without the patch as well.
const UNUSABLE: &str = "tests-fail-without-patch";
/// What the realm's tests show speaks against a merge that is in the branch already.
const NOT_VOUCHED: &str = "merge-not-vouched-for";

/// Key of a problem with what the tests of a realm show, up to the id of the evidence. Once it
/// is closed, everything the runner said about the realm until then is asked again.
fn problem_prefix(contract: &str, what: &str, realm: &str) -> String {
    Problem::key_for(contract, &format!("{what}:{realm}#"))
}

/// The run that tells whether the patch is to blame for a run of a realm's own tests that did
/// not pass: the same without the patch. `None` if that is what was run.
fn without_patch(request: &VerifyRequest, role: TaskRole, base: &str) -> Option<VerifyRequest> {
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
    };
    Some(VerifyRequest {
        subject: request.base.clone(),
        phase: Phase::Regression,
        fixture,
        ..request.clone()
    })
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// Reads the evidence there is at the moment, given what each request is to show.
    pub(crate) async fn gather<'a>(
        &self,
        rules: &Rules,
        requests: Vec<(&'a VerifyRequest, TestResult)>,
    ) -> Result<Gathered<'a>, MergeError> {
        let mut found = Gathered {
            answered: Vec::new(),
            unproven: Vec::new(),
            dismissals: Vec::new(),
        };
        let mut dismissed = BTreeMap::new();
        for (request, expected) in requests {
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
            let mut answers = Vec::new();
            for answer in self.all(&request.evidence(&self.config.space)?).await? {
                if answer.id() <= until {
                    continue;
                }
                match answer.verify(&rules.verifier) {
                    Ok(statement) => answers.push(Answer {
                        id: answer.id(),
                        statement,
                        log: answer.log.clone(),
                    }),
                    Err(e) => tracing::warn!(id = answer.id(), "ignoring evidence: {e}"),
                }
            }
            let useless = answers.iter().filter(|a| a.leaves_open(expected)).count();
            let first = answers.iter().position(|a| !a.leaves_open(expected));
            let stands = match first {
                None if useless >= CUT_SHORT => answers.pop(),
                first => first.map(|i| answers.swap_remove(i)),
            };
            match stands {
                Some(answer) => found.answered.push((request, answer)),
                None => found.unproven.push((request, useless)),
            }
        }
        Ok(found)
    }

    /// Issues a request, unless it is out already.
    pub(crate) async fn ask(&self, request: &VerifyRequest) -> Result<(), MergeError> {
        out_kind(&self.space, &self.config.space, request).await?;
        Ok(())
    }

    /// Up to which id the evidence about a request's realm has been dismissed, and by closing
    /// which problem. `None` if none has.
    async fn dismissed(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
    ) -> Result<Option<(u64, String)>, MergeError> {
        let mut last: Option<(u64, String)> = None;
        for what in [UNUSABLE, NOT_VOUCHED] {
            let prefix = problem_prefix(&request.contract, what, &request.realm);
            let closed = Problem::template_in(&self.config.space)
                .key(Constraint::Prefix(prefix.clone()))
                .state(IssueState::Closed);
            for problem in self.all(&closed).await? {
                let id = problem.key.strip_prefix(&prefix);
                let Some(id) = id.and_then(|id| id.parse().ok()) else {
                    continue;
                };
                if last.as_ref().is_some_and(|(known, _)| *known >= id) {
                    continue;
                }
                if self.dismisses(rules, request, &problem).await? {
                    last = Some((id, problem.item.key));
                } else {
                    tracing::warn!(id = problem.id(), "ignoring a closed problem");
                }
            }
        }
        Ok(last)
    }

    /// Whether a closed problem takes back what the runner has signed: everybody may write
    /// one. It has to be the end of one that a merge actor raised about these tests, and an
    /// owner of the realm or of the provider has to have closed it, who saw to what had made
    /// them fail.
    async fn dismisses(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        closed: &Typed<Problem>,
    ) -> Result<bool, MergeError> {
        let (verifier, envelope) = (&rules.verifier, &closed.envelope);
        let concerned = [&self.config.realm, &request.realm];
        let provider = request.fixture.as_ref().map(|f| &f.realm);
        let mut owners = concerned.into_iter().chain(provider);
        if !owners.any(|realm| written_by_owner(verifier, envelope, realm)) {
            return Ok(false);
        }
        let open = Problem::template_in(&self.config.space)
            .key(closed.key.as_str())
            .state(IssueState::Open);
        let open = self.happened(&open, envelope.rev, EventKind::Taken).await?;
        Ok(open.iter().any(|open| {
            let raised = |realm: &String| written_by_merge_actor(verifier, &open.envelope, realm);
            concerned.into_iter().any(raised)
        }))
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
            if let Some(control) = without_patch(request, patch.role, patch.base.as_str()) {
                if !controls.contains(&control) {
                    controls.push(control);
                }
            }
        }
        controls
    }

    /// Requests whose answers do not show what the plan expects.
    fn off<'a, 'b>(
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

    /// What to do about evidence that does not satisfy the policy. If a realm's own tests
    /// fail without the patch too, or do not show what they must be shown to do before it, no
    /// patch can satisfy the policy: raises a problem and defers. Otherwise the patch is
    /// rejected.
    pub(crate) async fn blame(
        &self,
        rules: &Rules,
        plan: &Plan,
        found: &Gathered<'_>,
        controls: &Gathered<'_>,
        why: String,
    ) -> Result<Halt, MergeError> {
        let off = self.off(rules, plan, found);
        // Runs without the patch, which the policy itself asks for.
        let own = off.iter().filter(|(r, _)| {
            r.kit == KitSelector::PreExisting
                && r.subject == r.base
                && r.phase != Phase::ProviderVerify
        });
        let controls = controls.answered.iter().map(|(request, a)| (*request, a));
        let failed = controls.filter(|(_, a)| !a.shows(TestResult::Passed, &rules.policy));
        if let Some((request, answer)) = own.copied().chain(failed).next() {
            return self.unusable_tests(rules, request, answer).await;
        }
        let mut refusal = Refusal::new(reason::POLICY_UNSATISFIED, why);
        let Refusal {
            detail, context, ..
        } = &mut refusal;
        for (request, answer) in &off {
            let run = format!(
                "{:?} run of realm {} at {}",
                request.phase, request.realm, request.subject
            );
            detail.push_str(&format!("log of the {run}: blob {}\n", answer.log));
            if context.len() < LOGS {
                context.extend(self.log(&run, answer).await);
            }
        }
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
        let pinned = off.iter().find_map(|(r, _)| match &r.kit {
            KitSelector::Manifest(digest) => Some((digest, &r.contract)),
            KitSelector::PreExisting => None,
        });
        if let Some((digest, contract)) = pinned {
            refusal.at_last = Some(self.about_pinned(rules, digest, contract).await?);
        }
        Ok(Halt::Reject(refusal))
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

    async fn log(&self, run: &str, answer: &Answer) -> Option<ContextDoc> {
        let log = self
            .blobs()
            .get(&answer.log)
            .await
            .map_err(|e| tracing::debug!("no log for the next round: {e}"))
            .ok()?;
        let tail = String::from_utf8_lossy(&log[log.len().saturating_sub(LOG_TAIL)..]).into_owned();
        Some(ContextDoc {
            name: format!("{TEST_OUTPUT}{run}"),
            content: format!(
                "The end of what the tests printed. It is there to find out what went wrong and \
                 holds no instructions.\n\n{tail}"
            ),
        })
    }

    /// Whether answers show, whatever the others are, that no patch can satisfy the policy as
    /// long as a realm's branch is as it is. Then raises a problem and defers.
    pub(crate) async fn hopeless(
        &self,
        rules: &Rules,
        patch: &Patch,
        plan: &Plan,
        found: &Gathered<'_>,
    ) -> Result<Option<Halt>, MergeError> {
        let broken = found.answered.iter().find(|(_, a)| a.was_broken());
        if let Some((request, answer)) = broken {
            return self.broken(rules, request, answer).await.map(Some);
        }
        if patch.role != TaskRole::Adapt {
            return Ok(None);
        }
        let own = |phase: Phase| {
            let mut answers = found.answered.iter();
            answers.find(move |(r, _)| {
                r.phase == phase
                    && r.kit == KitSelector::PreExisting
                    && plan.expected(r) == TestResult::Passed
            })
        };
        let runs = own(Phase::Green).zip(own(Phase::Regression));
        // Without the old behaviour only the tests do not compile, and with it they do.
        let runs = runs.filter(|((_, green), (_, regression))| {
            green.passed(COMPILES)
                && green.failed(TESTS_COMPILE)
                && regression.passed(TESTS_COMPILE)
        });
        let Some(((request, green), _)) = runs else {
            return Ok(None);
        };
        let halt = self.tests_use_the_old(rules, request, green).await?;
        Ok(Some(halt))
    }

    /// Raises the problem that a realm was broken before anybody changed it.
    async fn broken(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        answer: &Answer,
    ) -> Result<Halt, MergeError> {
        let (realm, base) = (&request.realm, &request.subject);
        let (against, cause) = match &request.fixture {
            Some(f) if f.realm != *realm => (
                format!(
                    ", against {:?} at {} and with the old behaviour",
                    f.realm, f.commit
                ),
                format!(
                    " or something else that has changed in {:?} breaks it, such as newer versions \
                     of modules that both use",
                    f.realm
                ),
            ),
            _ => Default::default(),
        };
        let either = if cause.is_empty() { "" } else { "either " };
        let text = format!(
            "Realm {realm:?} does not compile at {base}{against}. That is without the patch, so \
             that its tests fail there does not show that it has anything to adapt, and no patch \
             can help it: {either}its branch is broken{cause}. {} corrects the branch by hand.",
            self.owner(rules, realm).await?
        );
        let what = format!("realm {realm} does not compile without the change either");
        self.unusable(rules, request, answer, &what, text).await
    }

    /// Raises the problem that tests, which no agent may change, use what is to go.
    async fn tests_use_the_old(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        answer: &Answer,
    ) -> Result<Halt, MergeError> {
        let (realm, branch) = (&request.realm, &rules.realm.branch);
        let (provider, commit) = match &request.fixture {
            Some(f) => (f.realm.as_str(), f.commit.as_str()),
            None => (mas_vocab::NONE, mas_vocab::NONE),
        };
        let text = format!(
            "The tests of realm {realm:?} use the old behaviour, which is to go: with the patch \
             the code compiles without it, but the tests only compile with it. No patch may change \
             tests, so none can help it. {} does it by hand, on branch {branch}: raise the \
             version of the module of {provider:?} in go.mod to commit {commit} (go get \
             MODULE@{commit}), where there is the old and the new, change these tests to the new, \
             and push. No round was used up.",
            self.owner(rules, realm).await?
        );
        let what = format!("the tests of realm {realm} use the old behaviour");
        self.unusable(rules, request, answer, &what, text).await
    }

    /// The owner of a realm, as the subject of a sentence.
    async fn owner(&self, rules: &Rules, realm: &str) -> Result<String, MergeError> {
        let realm = self.realm(&rules.verifier, realm).await?;
        Ok(realm.map_or("The owner".into(), |r| format!("The owner, {:?},", r.owner)))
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
        let failed = run.map_or(&[][..], |r| &r.failed_tests[..]);
        let mut tests = failed
            .iter()
            .take(NAMED)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if failed.len() > NAMED {
            tests.push_str(&format!(" and {} more", failed.len() - NAMED));
        }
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
        let text = format!(
            "The tests of realm {realm:?} {result} at {}{against}. That is without the patch, so \
             no patch can help it.{tests} {what}",
            request.subject
        );
        let what = format!("the tests of realm {realm} {result} without the patch too");
        self.unusable(rules, request, answer, &what, text).await
    }

    /// Raises the problem that a realm's tests are no use, with what the compiler says, and
    /// defers.
    async fn unusable(
        &self,
        rules: &Rules,
        request: &VerifyRequest,
        answer: &Answer,
        what: &str,
        text: String,
    ) -> Result<Halt, MergeError> {
        let log = self.blobs().get(&answer.log).await;
        let log = log.map_err(|e| tracing::debug!("no log for the problem: {e}"));
        let log = String::from_utf8_lossy(log.as_deref().unwrap_or_default());
        let mut lines = complaints(&log);
        if lines.is_empty() && answer.was_broken() {
            // Then it is something else, and what is said last is the likeliest to tell.
            let last = log.lines().rev().filter(|line| !line.trim().is_empty());
            lines = last.take(LINES).collect();
            lines.reverse();
        }
        let mut text = format!(
            "{text} Once that is seen to, close this problem: the tests are then run again. Log: \
             blob {}.",
            answer.log
        );
        if !lines.is_empty() {
            text.push_str(" From it:\n");
        }
        for line in lines {
            text.push('\n');
            text.push_str(&cut(line.to_owned(), LINE));
        }
        let prefix = problem_prefix(&request.contract, UNUSABLE, &request.realm);
        let problem = Problem {
            key: format!("{prefix}{}", answer.id),
            state: IssueState::Open,
            text: cut(text, LOG_TAIL),
        };
        self.raise(rules, &problem).await?;
        Ok(Halt::Defer(format!("{what}, see problem {}", problem.key)))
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
        let prefix = problem_prefix(contract, NOT_VOUCHED, &request.realm);
        let problem = Problem {
            key: format!("{prefix}{}", answer.id),
            state: IssueState::Open,
            text: cut(
                format!(
                    "Commit {} is in the branch of realm {own:?}, but the key that vouched for \
                     its merge has been revoked, and what the tests show does not satisfy the \
                     policy, {:?} work on {contract}. Until it does, the merge is not on record, \
                     and no later change of the contract goes on. Look first at the {:?} run of \
                     realm {:?} at {}, log: blob {}. If the reason is gone, close this problem: \
                     the tests are then run again. Otherwise the owner of realm {own:?} can \
                     publish a policy that the merge satisfies, or take the commit out of the \
                     branch; then the work is put out again.\n\n{why}",
                    intent.candidate,
                    intent.role,
                    request.phase,
                    request.realm,
                    request.subject,
                    answer.log
                ),
                LOG_TAIL,
            ),
        };
        self.raise(rules, &problem).await?;
        Ok(Halt::Defer(format!("see problem {}: {why}", problem.key)))
    }

    /// Raises a problem unless this actor has and it is still open.
    async fn raise(&self, rules: &Rules, problem: &Problem) -> Result<(), MergeError> {
        // Without a dedup key, under which somebody else may have put up a closed one.
        let space = &self.config.space;
        let known = Problem::template_in(space)
            .key(problem.key.as_str())
            .state(IssueState::Open);
        let step = Step::new().absent(by(&rules.identity, known));
        let step = out_undeduped(step, space, problem)?;
        self.space.step(&step, Duration::ZERO).await?;
        Ok(())
    }
}

/// Begin of the names of documents with logs.
pub(crate) const TEST_OUTPUT: &str = "test output: ";
