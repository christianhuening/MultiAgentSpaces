use crate::digest::Digest;
use crate::error::TrustError;
use crate::policy::{Policy, RequireLine, SubjectSelector};
use crate::statement::{
    Audience, FixtureRef, Lineage, MergeRecord, OnOff, OracleClass, Phase, Statement, TaskRole,
    TestExecution, TestResult, Verdict,
};
use crate::verifier::VerifiedStatement;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// What the merge actor is deciding about. Comes from the merge actor's own knowledge,
/// never from the evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluationContext {
    /// Identifier of this space; evidence for another audience is refused.
    pub space_id: String,
    /// Realm the patch is for.
    pub realm: String,
    /// What kind of work the patch does; selects lines with `applies_to`.
    pub role: TaskRole,
    /// Commit the patch applies to. For a ticket it is the head of the branch, also for role
    /// `code`, whose patch applies to the commit with the tests on top of that.
    pub base: String,
    /// The patched commit.
    pub candidate: String,
    /// Person who authored the patch.
    pub patch_author: String,
    /// Obligation the patch would discharge, if any. If given, evidence must name it.
    pub obligation: Option<String>,
    /// Contract and target version the work is for, or ticket and job.
    pub lineage: Lineage,
    /// Provider commit that evidence with a fixture must have run against. With `None`,
    /// lines that set `fixture_old_path` cannot be satisfied, and for other lines a
    /// fixture is neither needed nor checked. Not used for `provider-verify`, where the
    /// fixture is this realm itself, nor for tickets, where there must be no fixture.
    pub fixture: Option<FixtureRef>,
    /// Merged consumers, each of which every `provider-verify` line must cover.
    pub consumers: Vec<ConsumerRef>,
}

/// A consumer's merged commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConsumerRef {
    /// Consumer realm.
    pub realm: String,
    /// Its merged commit.
    pub commit: String,
}

/// The explained decision of [`evaluate`] or [`evaluate_with`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Evaluation {
    /// Whether the candidate may land.
    pub satisfied: bool,
    /// Why no line could be considered at all, if so.
    pub blocked: Option<String>,
    /// One result per `require` line, in policy order.
    pub lines: Vec<LineResult>,
    /// One result per extra line given to [`evaluate_with`], in the order given.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_lines: Vec<LineResult>,
    /// [`extra_lines_digest`] of the extra lines, also when the evaluation was blocked;
    /// `None` if there were none. [`verdict_statement`] puts it in the verdict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_lines_digest: Option<Digest>,
}

/// Result for one `require` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineResult {
    /// The line.
    pub line: RequireLine,
    /// What became of it.
    pub outcome: LineOutcome,
}

/// What became of a `require` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum LineOutcome {
    /// These statements satisfy it: one, unless the signer threshold or the number of
    /// consumers calls for more.
    Satisfied {
        /// Statement digests.
        statements: Vec<Digest>,
    },
    /// Its `applies_to` does not include the role of this work.
    NotApplicable,
    /// It is not satisfied.
    Unsatisfied {
        /// Everything that stands in the way.
        failures: Vec<LineFailure>,
    },
}

/// One thing standing in the way of a `require` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "failure", rename_all = "snake_case")]
pub enum LineFailure {
    /// No test-execution statement of the line's phase was offered.
    NoEvidence {
        /// The consumer it is missing for (`provider-verify` only).
        consumer: Option<ConsumerRef>,
    },
    /// A statement of the right phase was offered, but does not fit.
    Rejected {
        /// The consumer it was considered for (`provider-verify` only).
        consumer: Option<ConsumerRef>,
        /// The statement.
        statement: Digest,
        /// Every reason, not only the first.
        reasons: Vec<Reason>,
    },
    /// Statements fit, but too few distinct identities signed them.
    SignerThreshold {
        /// The consumer it concerns (`provider-verify` only).
        consumer: Option<ConsumerRef>,
        /// Identities needed.
        required: u32,
        /// Identities present.
        present: u32,
    },
    /// A `provider-verify` line, but the context names no consumer to verify.
    NoConsumers,
    /// A `control` line that expects a failure, but no applicable `green` line that could
    /// show the same tests to pass on the candidate with the old path set the same way.
    /// Whatever the evidence, nothing could show that the patch made a difference.
    NoGreenLine,
}

/// Why a statement does not satisfy a line.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum Reason {
    /// None of the signers has a role the policy accepts.
    #[error("no signer has a role the policy accepts")]
    SignerRole,
    /// Made for another space.
    #[error("evidence was made for space {actual:?}, this is space {expected:?}")]
    Audience { expected: String, actual: String },
    /// Made for another contract or target version.
    #[error("evidence is for contract {contract:?} target {target:?}")]
    LineageTarget { contract: String, target: String },
    /// Made for another obligation.
    #[error("evidence is for obligation {actual:?}")]
    Obligation { actual: String },
    /// Made for no particular obligation, but one is to be discharged.
    #[error("evidence names no obligation, expected {expected:?}")]
    ObligationMissing { expected: String },
    /// Another repository was tested.
    #[error("tested realm is {actual:?}, expected {expected:?}")]
    SubjectRealm { expected: String, actual: String },
    /// Another commit was tested.
    #[error("tested commit is {actual:?}, expected {expected:?}")]
    SubjectCommit { expected: String, actual: String },
    /// The run was relative to another base commit.
    #[error("base commit is {actual:?}, expected {expected:?}")]
    BaseCommit { expected: String, actual: String },
    /// `pre-existing` tests that were not taken from the base commit.
    #[error("pre-existing tests are from commit {actual:?}, not from base {expected:?}")]
    TestsNotFromBase { expected: String, actual: String },
    /// Tests for a ticket that were not taken from the candidate, which has the new ones.
    #[error("tests are from commit {actual:?}, not from candidate {expected:?}")]
    TestsNotFromCandidate { expected: String, actual: String },
    /// `pre-existing` tests of a consumer that were not taken from its merged commit
    /// (`provider-verify` only).
    #[error(
        "consumer's tests are from commit {actual:?}, not from its merged commit {expected:?}"
    )]
    TestsNotFromConsumer { expected: String, actual: String },
    /// The line needs a provider fixture, and there was none.
    #[error("no provider fixture was used")]
    FixtureMissing,
    /// The line needs a provider fixture, but the context does not say which provider
    /// commit it must be, so the one used cannot be judged.
    #[error("the context names no provider commit to hold the fixture against")]
    FixtureUnpinned,
    /// The old path was in the wrong position.
    #[error("fixture old path was {actual:?}, expected {expected:?}")]
    FixtureOldPath { expected: OnOff, actual: OnOff },
    /// The run was against another provider commit.
    #[error("fixture was {actual:?}, expected {expected:?}")]
    FixtureCommit {
        expected: FixtureRef,
        actual: FixtureRef,
    },
    /// The run was against a provider, which work for a ticket has nothing to do with. What
    /// failed there may have failed because of it.
    #[error("a provider fixture was used, and there is none in work for a ticket")]
    FixtureUnexpected,
    /// The line does not accept this oracle class.
    #[error("oracle class {actual:?} is not accepted by this line")]
    OracleNotAccepted { actual: OracleClass },
    /// The line is pinned to another kit.
    #[error("kit manifest is {actual}, the line is pinned to {expected}")]
    KitNotPinned { expected: Digest, actual: Digest },
    /// The policy excludes this oracle class altogether.
    #[error("oracle class {actual:?} is excluded by the independence rule")]
    OracleExcluded { actual: OracleClass },
    /// The patch's author wrote the tests.
    #[error("kit and patch have the same author {author:?}")]
    KitAuthorIsPatchAuthor { author: String },
    /// The other result was observed.
    #[error("result is {actual}, expected {expected}")]
    Result {
        expected: TestResult,
        actual: TestResult,
    },
    /// Too few repetitions.
    #[error("{actual} runs, at least {required} required")]
    TooFewRuns { required: u32, actual: u32 },
    /// The statement's own counts do not bear out its result in every run.
    #[error("run and test counts do not consistently show {result}")]
    InconsistentResult { result: TestResult },
    /// The new tests are to fail, and only pseudo-tests of the runner did (role `test` only).
    #[error("no test failed, only the run as a whole: {}", failed.join(", "))]
    NoTestFailed { failed: Vec<String> },
    /// The listed test ids do not account for the executed tests, each exactly once.
    #[error("{listed} distinct tests listed in {entries} entries, but {executed} executed")]
    TestIdsDisagree {
        listed: usize,
        entries: usize,
        executed: u32,
    },
    /// A control run and this green run did not execute the same kit and tests.
    #[error("green run {green} executed another kit or other tests")]
    GreenRanOtherTests { green: Digest },
    /// A control run and this green run had different settings of the provider's old path,
    /// so what made the difference need not be the patch.
    #[error("green run {green} had another setting of the old path")]
    GreenOldPath { green: Digest },
    /// Tests that failed in the control run are not among those the green run passed.
    #[error("not passed by green run {green}: {}", tests.join(", "))]
    FailingTestsNotPassed { green: Digest, tests: Vec<String> },
    /// Nothing ran.
    #[error("no test was executed")]
    NothingExecuted,
    /// Too many tests were skipped.
    #[error("{actual} tests skipped, at most {allowed} allowed")]
    TooManySkipped { allowed: u32, actual: u32 },
    /// Declared and executed tests differ in number.
    #[error("{executed} of {declared} declared tests were executed")]
    DeclaredNotExecuted { declared: u32, executed: u32 },
}

impl Evaluation {
    /// Digests of all statements the decision relies on, sorted, each once.
    pub fn evidence_digests(&self) -> Vec<Digest> {
        let set: BTreeSet<Digest> = self
            .lines
            .iter()
            .chain(&self.extra_lines)
            .filter_map(|l| match &l.outcome {
                LineOutcome::Satisfied { statements } => Some(statements.iter().cloned()),
                _ => None,
            })
            .flatten()
            .collect();
        set.into_iter().collect()
    }

    /// A multi-line, human-readable account of the decision.
    pub fn explain(&self) -> String {
        self.account(|_| true)
    }

    /// The part of [`Self::explain`] that says what is missing: neither lines that are satisfied
    /// nor those that do not apply.
    pub fn explain_missing(&self) -> String {
        self.account(|outcome| matches!(outcome, LineOutcome::Unsatisfied { .. }))
    }

    fn account(&self, tells: impl Fn(&LineOutcome) -> bool) -> String {
        let mut out = String::from(if self.satisfied {
            "satisfied\n"
        } else {
            "not satisfied\n"
        });
        if let Some(why) = &self.blocked {
            out.push_str(&format!("  blocked: {why}\n"));
        }
        let policy = self.lines.iter().enumerate().map(|(i, l)| ("", i, l));
        let extra = self.extra_lines.iter().enumerate();
        let all = policy.chain(extra.map(|(i, l)| ("extra ", i, l)));
        for (kind, i, l) in all.filter(|(_, _, l)| tells(&l.outcome)) {
            out.push_str(&format!("  [{kind}{i}] {:?}: ", l.line.phase));
            match &l.outcome {
                LineOutcome::Satisfied { statements } => {
                    let s: Vec<_> = statements.iter().map(Digest::as_str).collect();
                    out.push_str(&format!("satisfied by {}\n", s.join(", ")));
                }
                LineOutcome::NotApplicable => out.push_str("not applicable\n"),
                LineOutcome::Unsatisfied { failures } => {
                    out.push_str("not satisfied\n");
                    for f in failures {
                        out.push_str(&format!("      {f}\n"));
                    }
                }
            }
        }
        out
    }
}

impl std::fmt::Display for LineFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let consumer = match self {
            Self::NoEvidence { consumer }
            | Self::Rejected { consumer, .. }
            | Self::SignerThreshold { consumer, .. } => consumer.as_ref(),
            Self::NoConsumers | Self::NoGreenLine => None,
        };
        if let Some(c) = consumer {
            write!(f, "consumer {} at {}: ", c.realm, c.commit)?;
        }
        match self {
            Self::NoEvidence { .. } => f.write_str("no evidence for this phase"),
            Self::Rejected {
                statement, reasons, ..
            } => {
                let r: Vec<_> = reasons.iter().map(Reason::to_string).collect();
                write!(f, "{statement}: {}", r.join("; "))
            }
            Self::SignerThreshold {
                required, present, ..
            } => write!(f, "{present} of {required} required signers"),
            Self::NoConsumers => f.write_str("no consumer to verify against"),
            Self::NoGreenLine => f.write_str("no green line answers this control line"),
        }
    }
}

/// Decides whether the evidence satisfies the policy for this context.
///
/// Pure and independent of the order of `evidence`. Fails closed: a policy that is
/// invalid, for another space or realm, or without any applicable line is not satisfied.
///
/// A line is satisfied by statements that each fit it on their own and that together
/// carry signatures by `signers.threshold` distinct identities (trust-policy subjects) in
/// accepted roles. Statements by different runners are combined only if they executed the
/// same kit and the same tests.
///
/// Each `control` line expecting `FAILED` must also be answered by a `green` line expecting
/// `PASSED` on the candidate: with the same kit, the same test tree and the same setting of
/// the provider's old path (or no fixture in either run), every test that failed in the
/// control run passed in the green run. A failure to do so is reported on the control line.
/// If there is no such green line at all, the control line cannot be satisfied
/// ([`LineFailure::NoGreenLine`]); [`Policy::validate`] refuses a policy like that.
///
/// Work for a ticket is judged by the tests that come with it. For the roles `test` and `code`
/// the tests of `control` and `green` lines must be those of the candidate, and those of
/// `regression` lines the ones that were there before, at the base. A `test` patch has no
/// `green` line, as nothing makes its tests pass yet: a `control` that expects `FAILED` stands
/// by itself, provided that a test failed and not only a pseudo-test of the runner's
/// ([`Reason::NoTestFailed`]).
///
/// A `provider-verify` line must be satisfied once per consumer in the context. A failing
/// statement does not cancel a fitting one.
pub fn evaluate(
    policy: &Policy,
    context: &EvaluationContext,
    evidence: &[VerifiedStatement],
) -> Evaluation {
    evaluate_with(policy, &[], context, evidence)
}

/// Like [`evaluate`], with extra lines that must be satisfied as well: those a contract
/// owner's `change` adds for the provider's own patches (section 11.4).
///
/// Extra lines are held to the policy's signer, non-vacuity and independence rules and to
/// the same bindings as its own lines, and an invalid one blocks the evaluation. They can
/// only add demands. [`Evaluation::lines`] is what [`evaluate`] reports for the policy
/// alone, and a policy without any applicable line stays unsatisfied. In particular an
/// extra `green` line does not answer a control line of the policy. An extra `control`
/// line may be answered by a `green` line of either; if it is one of the policy's, the
/// answering green statements are listed with the control line.
pub fn evaluate_with(
    policy: &Policy,
    extra_lines: &[RequireLine],
    context: &EvaluationContext,
    evidence: &[VerifiedStatement],
) -> Evaluation {
    let (digest, digest_error) = match extra_lines_digest(extra_lines) {
        Ok(digest) => (digest, None),
        Err(e) => (None, Some(e)),
    };
    let blocked = |why: String| Evaluation {
        satisfied: false,
        blocked: Some(why),
        lines: Vec::new(),
        extra_lines: Vec::new(),
        extra_lines_digest: digest.clone(),
    };
    if let Some(e) = digest_error {
        return blocked(e.to_string());
    }
    if let Err(e) = policy.validate() {
        return blocked(e.to_string());
    }
    if policy.audience.space_id != context.space_id {
        return blocked(format!(
            "policy is for space {:?}, this is space {:?}",
            policy.audience.space_id, context.space_id
        ));
    }
    if policy.realm != context.realm {
        return blocked(format!(
            "policy is for realm {:?}, patch is for {:?}",
            policy.realm, context.realm
        ));
    }
    if context.patch_author.is_empty() {
        // Otherwise nobody would count as the patch's author, and any kit as independent.
        return blocked("the patch author is unknown".into());
    }
    for (i, line) in extra_lines.iter().enumerate() {
        if let Some(why) = line.defect() {
            return blocked(format!("invalid extra line {i}: {why}"));
        }
    }
    let judge = |lines: &[RequireLine], answering: &[LineResult]| {
        let mut results: Vec<LineResult> = lines
            .iter()
            .map(|line| LineResult {
                line: line.clone(),
                outcome: evaluate_line(policy, line, context, evidence),
            })
            .collect();
        if context.role != TaskRole::Test {
            pair_controls_with_greens(policy, context, evidence, &mut results, answering);
        }
        results
    };
    let lines = judge(&policy.require, &[]);
    let extra = judge(extra_lines, &lines);
    let applies = |l: &LineResult| l.outcome != LineOutcome::NotApplicable;
    let blocked = (!lines.iter().any(applies)).then_some("no require line applies to this work");
    let satisfied = blocked.is_none()
        && lines
            .iter()
            .chain(&extra)
            .all(|l| !matches!(l.outcome, LineOutcome::Unsatisfied { .. }));
    Evaluation {
        satisfied,
        blocked: blocked.map(Into::into),
        lines,
        extra_lines: extra,
        extra_lines_digest: digest,
    }
}

fn evaluate_line(
    policy: &Policy,
    line: &RequireLine,
    context: &EvaluationContext,
    evidence: &[VerifiedStatement],
) -> LineOutcome {
    if !line.applies(context.role) {
        return LineOutcome::NotApplicable;
    }
    let targets: Vec<Option<&ConsumerRef>> = if line.phase == Phase::ProviderVerify {
        context.consumers.iter().map(Some).collect()
    } else {
        vec![None]
    };
    if targets.is_empty() {
        return LineOutcome::Unsatisfied {
            failures: vec![LineFailure::NoConsumers],
        };
    }
    let mut statements = BTreeSet::new();
    let mut failures = Vec::new();
    for consumer in targets {
        match evaluate_target(policy, line, context, consumer, evidence) {
            Ok(found) => statements.extend(found),
            Err(why) => failures.extend(why),
        }
    }
    if failures.is_empty() {
        LineOutcome::Satisfied {
            statements: statements.into_iter().collect(),
        }
    } else {
        LineOutcome::Unsatisfied { failures }
    }
}

/// A statement that fits a line on its own, with the accepted identities that signed it.
struct Fit<'a> {
    digest: &'a Digest,
    run: &'a TestExecution,
    identities: BTreeSet<&'a str>,
}

impl Fit<'_> {
    /// What was executed: kit manifest and test tree.
    fn tests(&self) -> (&Digest, &Digest) {
        (&self.run.kit.manifest_digest, &self.run.tests.tree_digest)
    }

    /// How the provider's old path was set, if there was a fixture.
    fn old_path(&self) -> Option<OnOff> {
        self.run.fixture.as_ref().map(|f| f.old_path)
    }

    /// Whether the same tests were executed under the same conditions.
    fn comparable(&self, other: &Fit) -> bool {
        self.tests() == other.tests() && self.old_path() == other.old_path()
    }

    /// Tests that failed here and did not pass in `green`.
    fn failing_not_passed_by(&self, green: &Fit) -> Vec<String> {
        let passed = ids(&green.run.passed_tests);
        let mut failed = ids(&self.run.failed_tests);
        // This only says why others failed, which are there themselves. A run that has nothing
        // else shows nothing.
        if failed.len() > 1 {
            failed.remove(TestExecution::TESTS_USE_WHAT_IS_GONE);
        }
        failed.difference(&passed).map(|t| t.to_string()).collect()
    }
}

fn ids(tests: &[String]) -> BTreeSet<&str> {
    tests.iter().map(String::as_str).collect()
}

/// Sorts the evidence of the line's phase into statements that fit, ordered by digest so
/// that the outcome does not depend on input order, and rejections.
fn fits<'a>(
    policy: &Policy,
    line: &RequireLine,
    context: &EvaluationContext,
    consumer: Option<&ConsumerRef>,
    evidence: &'a [VerifiedStatement],
) -> (Vec<Fit<'a>>, Vec<LineFailure>) {
    let mut fitting: BTreeMap<&Digest, Fit> = BTreeMap::new();
    let mut failures = Vec::new();
    for statement in evidence {
        let Some(run) = statement.get::<TestExecution>() else {
            continue;
        };
        if run.phase != line.phase {
            continue;
        }
        let reasons = mismatches(policy, line, context, consumer, statement, run);
        if reasons.is_empty() {
            let identities = statement
                .signers()
                .iter()
                .filter(|s| policy.signers.roles.contains(&s.role))
                .map(|s| s.subject.as_str());
            fitting
                .entry(statement.digest())
                .or_insert_with(|| Fit {
                    digest: statement.digest(),
                    run,
                    identities: BTreeSet::new(),
                })
                .identities
                .extend(identities);
        } else {
            failures.push(LineFailure::Rejected {
                consumer: consumer.cloned(),
                statement: statement.digest().clone(),
                reasons,
            });
        }
    }
    (fitting.into_values().collect(), failures)
}

/// Picks statements that together carry `required` distinct identities, or returns how
/// many identities there are.
fn reach_threshold<'a, 'b: 'a>(
    fits: impl Iterator<Item = &'a Fit<'b>>,
    required: u32,
) -> Result<Vec<Digest>, u32> {
    let mut identities: BTreeSet<&str> = BTreeSet::new();
    let mut used = Vec::new();
    for fit in fits {
        let before = identities.len();
        identities.extend(&fit.identities);
        if identities.len() > before {
            used.push(fit.digest.clone());
        }
        if identities.len() as u64 >= u64::from(required) {
            return Ok(used);
        }
    }
    Err(identities.len() as u32)
}

fn evaluate_target(
    policy: &Policy,
    line: &RequireLine,
    context: &EvaluationContext,
    consumer: Option<&ConsumerRef>,
    evidence: &[VerifiedStatement],
) -> Result<Vec<Digest>, Vec<LineFailure>> {
    let (fitting, mut failures) = fits(policy, line, context, consumer, evidence);
    let required = policy.signers.threshold;
    let mut present = 0;
    let executed: BTreeSet<_> = fitting.iter().map(Fit::tests).collect();
    for tests in executed {
        let same = fitting.iter().filter(|f| f.tests() == tests);
        match reach_threshold(same, required) {
            Ok(used) => return Ok(used),
            Err(n) => present = present.max(n),
        }
    }
    if !fitting.is_empty() {
        failures.push(LineFailure::SignerThreshold {
            consumer: consumer.cloned(),
            required,
            present,
        });
    }
    if failures.is_empty() {
        failures.push(LineFailure::NoEvidence {
            consumer: consumer.cloned(),
        });
    }
    Err(failures)
}

/// Ties each control line to a green line: the tests seen to fail on the base must be
/// the ones seen to pass on the candidate, with the old path set the same way. Without this
/// the two could be about unrelated tests or differ in more than the patch, and nothing
/// would show that the patch made a difference.
///
/// Not for role `test`, whose tests nothing can pass yet.
///
/// Without any green line that could answer it, a control line cannot be satisfied. Pairs
/// are formed only once all green lines are satisfied, so that missing green evidence is
/// reported there and not a second time here. An unanswered control line becomes
/// unsatisfied; otherwise both lines name the statements that form the pair.
///
/// Green lines among `answering` count too but are not changed; if one of them provides
/// the answer, the control line names both sides of the pair.
fn pair_controls_with_greens(
    policy: &Policy,
    context: &EvaluationContext,
    evidence: &[VerifiedStatement],
    lines: &mut [LineResult],
    answering: &[LineResult],
) {
    let applies = |l: &LineResult| l.outcome != LineOutcome::NotApplicable;
    let is_satisfied = |l: &LineResult| matches!(l.outcome, LineOutcome::Satisfied { .. });
    let is_green = |l: &&LineResult| applies(l) && l.line.is_green();
    let is_control = |l: &LineResult| applies(l) && l.line.is_control();
    let green_lines: Vec<RequireLine> = lines
        .iter()
        .chain(answering)
        .filter(is_green)
        .map(|l| l.line.clone())
        .collect();
    let unanswerable =
        |l: &LineResult| is_control(l) && !green_lines.iter().any(|g| g.may_answer(&l.line));
    for l in lines.iter_mut().filter(|l| unanswerable(l)) {
        let mut failures = match &mut l.outcome {
            LineOutcome::Unsatisfied { failures } => std::mem::take(failures),
            _ => Vec::new(),
        };
        failures.push(LineFailure::NoGreenLine);
        l.outcome = LineOutcome::Unsatisfied { failures };
    }
    let mut green_lines = lines.iter().chain(answering).filter(is_green);
    if !green_lines.all(is_satisfied) {
        return;
    }
    let greens: Vec<(usize, Vec<Fit>)> = lines
        .iter()
        .chain(answering)
        .enumerate()
        .filter(|(_, l)| is_green(l))
        .map(|(i, l)| (i, fits(policy, &l.line, context, None, evidence).0))
        .collect();
    let own = lines.len();
    let mut answers: BTreeMap<usize, BTreeSet<Digest>> = BTreeMap::new();
    for l in lines
        .iter_mut()
        .filter(|l| is_control(l) && is_satisfied(l))
    {
        let (controls, _) = fits(policy, &l.line, context, None, evidence);
        l.outcome = match find_pair(&controls, &greens, policy.signers.threshold) {
            Ok((mut statements, green_line, green)) => {
                if green_line < own {
                    answers.entry(green_line).or_default().extend(green);
                } else {
                    statements.extend(green);
                }
                LineOutcome::Satisfied { statements }
            }
            Err(failures) => LineOutcome::Unsatisfied { failures },
        };
    }
    for (i, statements) in answers {
        lines[i].outcome = LineOutcome::Satisfied {
            statements: statements.into_iter().collect(),
        };
    }
}

/// Finds control and green statements about the same tests under the same conditions, each
/// side reaching the threshold, such that every test failing in the former passed in the latter. Returns
/// the control statements, the index of the green line and the green statements.
///
/// The search takes the tests one green run passed as the yardstick for both sides. With
/// a threshold above one it can miss a pair only if green runs of one kit passed
/// different sets of tests, and then it errs on the side of refusing.
fn find_pair(
    controls: &[Fit],
    greens: &[(usize, Vec<Fit>)],
    required: u32,
) -> Result<(Vec<Digest>, usize, Vec<Digest>), Vec<LineFailure>> {
    let mut present = 0;
    for (line, fitting) in greens {
        for yardstick in fitting {
            let passed = ids(&yardstick.run.passed_tests);
            let same_tests = |f: &&Fit| f.comparable(yardstick);
            let control = reach_threshold(
                controls
                    .iter()
                    .filter(same_tests)
                    .filter(|c| c.failing_not_passed_by(yardstick).is_empty()),
                required,
            );
            let green = reach_threshold(
                fitting
                    .iter()
                    .filter(same_tests)
                    .filter(|g| ids(&g.run.passed_tests).is_superset(&passed)),
                required,
            );
            match (control, green) {
                (Ok(control), Ok(green)) => return Ok((control, *line, green)),
                (control, green) => {
                    let reached = |side: Result<_, u32>| side.map_or_else(|n| n, |_| required);
                    present = present.max(reached(control).min(reached(green)));
                }
            }
        }
    }

    let mut failures = Vec::new();
    for control in controls {
        let mut reasons = Vec::new();
        for green in greens.iter().flat_map(|(_, fitting)| fitting) {
            let missing = control.failing_not_passed_by(green);
            if control.tests() != green.tests() {
                reasons.push(Reason::GreenRanOtherTests {
                    green: green.digest.clone(),
                });
            } else if control.old_path() != green.old_path() {
                reasons.push(Reason::GreenOldPath {
                    green: green.digest.clone(),
                });
            } else if !missing.is_empty() {
                reasons.push(Reason::FailingTestsNotPassed {
                    green: green.digest.clone(),
                    tests: missing,
                });
            }
        }
        if !reasons.is_empty() {
            failures.push(LineFailure::Rejected {
                consumer: None,
                statement: control.digest.clone(),
                reasons,
            });
        }
    }
    // Some runs do belong together, but too few.
    if present > 0 {
        failures.push(LineFailure::SignerThreshold {
            consumer: None,
            required,
            present,
        });
    }
    Err(failures)
}

/// Every reason why a statement of the right phase does not fit the line.
fn mismatches(
    policy: &Policy,
    line: &RequireLine,
    context: &EvaluationContext,
    consumer: Option<&ConsumerRef>,
    statement: &VerifiedStatement,
    run: &TestExecution,
) -> Vec<Reason> {
    let mut why = Vec::new();

    if !statement
        .signers()
        .iter()
        .any(|s| policy.signers.roles.contains(&s.role))
    {
        why.push(Reason::SignerRole);
    }
    if run.audience.space_id != context.space_id {
        why.push(Reason::Audience {
            expected: context.space_id.clone(),
            actual: run.audience.space_id.clone(),
        });
    }
    if run.lineage != context.lineage {
        why.push(Reason::LineageTarget {
            contract: run.lineage.contract.clone(),
            target: run.lineage.target.clone(),
        });
    }
    if let Some(expected) = &context.obligation {
        match &run.discharges {
            None => why.push(Reason::ObligationMissing {
                expected: expected.clone(),
            }),
            Some(d) if &d.obligation != expected => why.push(Reason::Obligation {
                actual: d.obligation.clone(),
            }),
            Some(_) => {}
        }
    }

    // What was tested, and against what.
    let selected = match line.subject {
        SubjectSelector::Base => &context.base,
        SubjectSelector::Candidate => &context.candidate,
    };
    let (want_realm, want_commit) = match consumer {
        Some(c) => (&c.realm, &c.commit),
        None => (&context.realm, selected),
    };
    // The verifier guarantees exactly one commit subject.
    let (realm, commit) = statement
        .subject()
        .first()
        .and_then(|s| s.as_commit())
        .unwrap_or_default();
    if realm != want_realm {
        why.push(Reason::SubjectRealm {
            expected: want_realm.clone(),
            actual: realm.into(),
        });
    }
    if commit != want_commit {
        why.push(Reason::SubjectCommit {
            expected: want_commit.clone(),
            actual: commit.into(),
        });
    }
    // `pre-existing` means the tests of the base commit or, in provider-verify, those of
    // the consumer's merged commit. What that commit was based on does not matter there. For
    // tickets it also means the new tests, which are in the candidate.
    let pre_existing = run.kit.oracle == OracleClass::PreExisting;
    // Never missing where it is looked at: the verifier insists on it.
    let actual = run.tests.source_commit.as_deref().unwrap_or_default();
    if let Some(c) = consumer {
        if pre_existing && actual != c.commit {
            why.push(Reason::TestsNotFromConsumer {
                expected: c.commit.clone(),
                actual: actual.into(),
            });
        }
    } else {
        if run.base.commit != context.base {
            why.push(Reason::BaseCommit {
                expected: context.base.clone(),
                actual: run.base.commit.clone(),
            });
        }
        let are_new =
            context.role.brings_tests() && matches!(line.phase, Phase::Control | Phase::Green);
        if pre_existing && are_new && actual != context.candidate {
            why.push(Reason::TestsNotFromCandidate {
                expected: context.candidate.clone(),
                actual: actual.into(),
            });
        }
        if pre_existing && !are_new && actual != context.base {
            why.push(Reason::TestsNotFromBase {
                expected: context.base.clone(),
                actual: actual.into(),
            });
        }
    }
    let want_fixture = if consumer.is_some() {
        Some(FixtureRef {
            realm: context.realm.clone(),
            commit: selected.clone(),
        })
    } else {
        context.fixture.clone()
    };
    match &run.fixture {
        None => {
            if consumer.is_some() || line.fixture_old_path.is_some() {
                why.push(Reason::FixtureMissing);
            }
        }
        // Anybody who may ask for runs can ask for one with a fixture.
        Some(_) if context.role.is_for_ticket() => why.push(Reason::FixtureUnexpected),
        Some(fixture) => {
            if let Some(expected) = line.fixture_old_path {
                if fixture.old_path != expected {
                    why.push(Reason::FixtureOldPath {
                        expected,
                        actual: fixture.old_path,
                    });
                }
            }
            let actual = FixtureRef {
                realm: fixture.realm.clone(),
                commit: fixture.commit.clone(),
            };
            match want_fixture {
                None if line.fixture_old_path.is_some() => why.push(Reason::FixtureUnpinned),
                Some(expected) if expected != actual => {
                    why.push(Reason::FixtureCommit { expected, actual });
                }
                _ => {}
            }
        }
    }

    // Who wrote the tests.
    if !line.oracle.contains(&run.kit.oracle) {
        why.push(Reason::OracleNotAccepted {
            actual: run.kit.oracle,
        });
    }
    if let Some(expected) = &line.kit {
        if run.kit.manifest_digest != *expected {
            why.push(Reason::KitNotPinned {
                expected: expected.clone(),
                actual: run.kit.manifest_digest.clone(),
            });
        }
    }
    if policy
        .independence
        .exclude_oracles
        .contains(&run.kit.oracle)
    {
        why.push(Reason::OracleExcluded {
            actual: run.kit.oracle,
        });
    }
    if policy.independence.kit_author_ne_patch_author && run.kit.author == context.patch_author {
        why.push(Reason::KitAuthorIsPatchAuthor {
            author: run.kit.author.clone(),
        });
    }

    // What came out.
    if run.result != line.expect {
        why.push(Reason::Result {
            expected: line.expect,
            actual: run.result,
        });
    }
    if run.runs.n < line.min_runs {
        why.push(Reason::TooFewRuns {
            required: line.min_runs,
            actual: run.runs.n,
        });
    }
    let consistent = match run.result {
        TestResult::Passed => run.runs.passed == run.runs.n && run.failed_tests.is_empty(),
        // A failure that names no test is a broken setup, and one that does not recur is
        // a flake; neither shows that the tests discriminate.
        TestResult::Failed => run.runs.passed == 0 && !run.failed_tests.is_empty(),
    };
    if !consistent {
        why.push(Reason::InconsistentResult { result: run.result });
    }
    let has_failed = !run.failed_tests.is_empty();
    let is_for_new_tests = context.role == TaskRole::Test && line.is_control();
    if is_for_new_tests && has_failed && !run.has_failed_test() {
        why.push(Reason::NoTestFailed {
            failed: run.failed_tests.clone(),
        });
    }
    let counts = &run.non_vacuity;
    let entries = run.passed_tests.len() + run.failed_tests.len();
    let listed = ids(&run.passed_tests)
        .union(&ids(&run.failed_tests))
        .count();
    if listed != entries || listed as u64 != u64::from(counts.executed) {
        why.push(Reason::TestIdsDisagree {
            listed,
            entries,
            executed: counts.executed,
        });
    }
    if counts.executed == 0 {
        why.push(Reason::NothingExecuted);
    }
    if counts.skipped > policy.non_vacuity.max_skipped {
        why.push(Reason::TooManySkipped {
            allowed: policy.non_vacuity.max_skipped,
            actual: counts.skipped,
        });
    }
    if policy.non_vacuity.require_declared_equals_executed && counts.declared != counts.executed {
        why.push(Reason::DeclaredNotExecuted {
            declared: counts.declared,
            executed: counts.executed,
        });
    }
    why
}

/// Digest of an evidence bundle: of the canonical JSON array of the statement digests,
/// sorted and without duplicates.
pub fn bundle_digest(statements: &[Digest]) -> Digest {
    let set: BTreeSet<&str> = statements.iter().map(Digest::as_str).collect();
    // Digests are plain ASCII, so quoting them is already their canonical JSON.
    let items: Vec<String> = set.iter().map(|d| format!("\"{d}\"")).collect();
    Digest::of_bytes(format!("[{}]", items.join(",")))
}

/// Digest over the canonical JSON array of extra require lines, in the order given, or
/// `None` if there are none.
pub fn extra_lines_digest(lines: &[RequireLine]) -> Result<Option<Digest>, TrustError> {
    if lines.is_empty() {
        return Ok(None);
    }
    Digest::of_json(lines).map(Some)
}

/// The verdict that follows from an evaluation, ready for [`crate::sign_statement`].
/// Names the extra lines the evaluation was made with, if any, by their digest.
pub fn verdict_statement(
    policy: &Policy,
    context: &EvaluationContext,
    evaluation: &Evaluation,
) -> Result<Statement<Verdict>, TrustError> {
    Statement::new(Verdict {
        audience: Audience::new(&context.space_id),
        realm: context.realm.clone(),
        obligation: context.obligation.clone(),
        candidate: context.candidate.clone(),
        policy_digest: policy.digest()?,
        extra_lines_digest: evaluation.extra_lines_digest.clone(),
        bundle_digest: bundle_digest(&evaluation.evidence_digests()),
        satisfied: evaluation.satisfied,
    })
}

/// The record of a completed merge, ready for [`crate::sign_statement`].
/// `observed_ref` names the ref whose tip was seen to be the candidate.
pub fn merge_record_statement(
    context: &EvaluationContext,
    observed_ref: &str,
) -> Result<Statement<MergeRecord>, TrustError> {
    Statement::new(MergeRecord {
        audience: Audience::new(&context.space_id),
        realm: context.realm.clone(),
        base: context.base.clone(),
        candidate: context.candidate.clone(),
        observed_ref: observed_ref.into(),
        role: context.role,
        lineage: context.lineage.clone(),
    })
}
