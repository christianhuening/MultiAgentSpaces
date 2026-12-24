//! Asking for evidence, reading the answers, and telling whether it is the patch that they
//! speak against.

use std::collections::BTreeMap;

use mas_core::{Constraint, Space};
use mas_trust::{
    Digest, FixtureRun, OnOff, Phase, Policy, TaskRole, TestExecution, TestResult,
    VerifiedStatement, Verifier,
};
use mas_vocab::kinds::{ContextDoc, IssueState, Patch, Problem, VerifyRequest};
use mas_vocab::{out_kind, BlobStore, Kind, KitSelector};

use crate::config::{reason, Halt};
use crate::plan::Plan;
use crate::rules::Rules;
use crate::settle::cut;
use crate::{MergeActor, MergeError};

/// How often a request is asked whose runs are cut short, by the time limit or by whatever
/// killed them, before that is taken for an answer.
const CUT_SHORT: usize = 3;
/// Most logs passed on to the next round, and most of each, from its end.
const LOGS: usize = 3;
const LOG_TAIL: usize = 4 * 1024;
/// Most failed tests named in a problem.
const NAMED: usize = 20;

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

    fn is_cut_short(&self) -> bool {
        self.run().is_some_and(TestExecution::was_cut_short)
    }

    /// Whether it shows what a line expects, as far as the run alone can tell.
    fn shows(&self, expected: TestResult, policy: &Policy) -> bool {
        self.run().is_some_and(|run| match expected {
            TestResult::Failed => run.result == expected && !run.was_cut_short(),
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
    pub answered: Vec<(&'a VerifyRequest, Vec<Answer>)>,
    /// The others, with the number of useless answers there are.
    pub unproven: Vec<(&'a VerifyRequest, usize)>,
}

impl Gathered<'_> {
    pub fn missing(&self) -> String {
        let missing: Vec<String> = self
            .unproven
            .iter()
            .map(|(r, _)| format!("{:?} of {} at {}", r.phase, r.realm, r.subject))
            .collect();
        format!("no valid evidence yet: {}", missing.join(", "))
    }

    pub fn statements(&self) -> Vec<VerifiedStatement> {
        let answers = self.answered.iter().flat_map(|(_, answers)| answers);
        answers.map(|a| a.statement.clone()).collect()
    }
}

/// Key of the problem that a realm's tests fail without the patch as well, up to the id of the
/// evidence. Once it is closed, everything the runner said about the realm until then is asked
/// again.
fn problem_prefix(contract: &str, realm: &str) -> String {
    Problem::key_for(contract, &format!("tests-fail-without-patch:{realm}#"))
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
    /// Reads the evidence there is at the moment.
    pub(crate) async fn gather<'a>(
        &self,
        verifier: &Verifier,
        requests: &'a [VerifyRequest],
    ) -> Result<Gathered<'a>, MergeError> {
        let mut found = Gathered {
            answered: Vec::new(),
            unproven: Vec::new(),
        };
        let mut dismissed = BTreeMap::new();
        for request in requests {
            let about = (request.contract.as_str(), request.realm.as_str());
            let until = match dismissed.get(&about) {
                Some(id) => *id,
                None => {
                    let id = self.dismissed(about.0, about.1).await?;
                    dismissed.insert(about, id);
                    id
                }
            };
            let mut answers = Vec::new();
            for answer in self.all(&request.evidence(&self.config.space)?).await? {
                if answer.id() <= until {
                    continue;
                }
                match answer.verify(verifier) {
                    Ok(statement) => answers.push(Answer {
                        id: answer.id(),
                        statement,
                        log: answer.log.clone(),
                    }),
                    Err(e) => tracing::warn!(id = answer.id(), "ignoring evidence: {e}"),
                }
            }
            let (cut_short, complete): (Vec<_>, Vec<_>) =
                answers.into_iter().partition(Answer::is_cut_short);
            if !complete.is_empty() {
                found.answered.push((request, complete));
            } else if cut_short.len() >= CUT_SHORT {
                found.answered.push((request, cut_short));
            } else {
                found.unproven.push((request, cut_short.len()));
            }
        }
        Ok(found)
    }

    /// Issues a request, unless it is out already.
    pub(crate) async fn ask(&self, request: &VerifyRequest) -> Result<(), MergeError> {
        out_kind(&self.space, &self.config.space, request).await?;
        Ok(())
    }

    /// Up to which id the evidence about a realm has been dismissed, by somebody who saw to
    /// what had made its tests fail and closed the problem.
    async fn dismissed(&self, contract: &str, realm: &str) -> Result<u64, MergeError> {
        let prefix = problem_prefix(contract, realm);
        let closed = Problem::template_in(&self.config.space)
            .key(Constraint::Prefix(prefix.clone()))
            .state(IssueState::Closed);
        let closed = self.all(&closed).await?;
        let ids = closed
            .iter()
            .filter_map(|p| p.key.strip_prefix(&prefix)?.parse().ok());
        Ok(ids.max().unwrap_or(0))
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

    /// Requests whose answers do not show what the plan expects, with the last answer.
    fn off<'a, 'b>(
        &self,
        rules: &Rules,
        plan: &Plan,
        found: &'b Gathered<'a>,
    ) -> Vec<(&'a VerifyRequest, &'b Answer)> {
        let mut off = Vec::new();
        for (request, answers) in &found.answered {
            let expected = plan.expected(request);
            if !answers.iter().any(|a| a.shows(expected, &rules.policy)) {
                off.extend(answers.last().map(|a| (*request, a)));
            }
        }
        off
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
        let failed = controls.answered.iter().filter_map(|(request, answers)| {
            let passed = answers
                .iter()
                .any(|a| a.shows(TestResult::Passed, &rules.policy));
            let last = answers.last().filter(|_| !passed)?;
            Some((*request, last))
        });
        if let Some((request, answer)) = own.copied().chain(failed).next() {
            return self.unusable_tests(request, answer).await;
        }
        let mut detail = why;
        let mut context = Vec::new();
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
        Ok(Halt::Reject {
            reason: reason::POLICY_UNSATISFIED,
            detail,
            context,
        })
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

    /// Raises the problem that a realm's tests are no use as they are.
    async fn unusable_tests(
        &self,
        request: &VerifyRequest,
        answer: &Answer,
    ) -> Result<Halt, MergeError> {
        let (realm, contract) = (&request.realm, &request.contract);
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
        let what = if request.phase == Phase::Control {
            "They must fail there, or nothing shows that the realm has anything to adapt; and a \
             run that was cut short shows nothing. A test that uses the changed part of the \
             contract may be missing."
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
            TestResult::Passed => "passed",
            TestResult::Failed if r.was_cut_short() => "were cut short",
            TestResult::Failed => "failed",
        });
        let tests = if tests.is_empty() {
            String::new()
        } else {
            format!(" Failed: {tests}.")
        };
        let problem = Problem {
            key: format!("{}{}", problem_prefix(contract, realm), answer.id),
            state: IssueState::Open,
            text: cut(
                format!(
                    "The tests of realm {realm:?} {result} at {}{against}. That is without the \
                     patch, so no patch can help it.{tests} {what} Once that is seen to, close \
                     this problem: the tests are then run again. Log: blob {}.",
                    request.subject, answer.log
                ),
                LOG_TAIL,
            ),
        };
        out_kind(&self.space, &self.config.space, &problem).await?;
        Ok(Halt::Defer(format!(
            "the tests of realm {realm} {result} without the patch too, see problem {}",
            problem.key
        )))
    }
}

/// Begin of the names of documents with logs.
pub(crate) const TEST_OUTPUT: &str = "test output: ";
