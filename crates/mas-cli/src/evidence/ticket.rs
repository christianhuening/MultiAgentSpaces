//! What only a bundle for a ticket has: the ticket and its jobs, which are the hub's word, and the
//! tests that were written before the code of a job (section 14.6 of the specification).

use std::collections::{BTreeMap, BTreeSet};

use mas_trust::{
    EvaluationContext, Lineage, Phase, TaskRole, TestExecution, TestResult, VerifiedStatement,
    Verifier,
};
use mas_vocab::kinds::{
    Evidence, Job, JobState, MergeIntent, MergeRecord, Patch, Tests, TicketState, Wants,
};
use mas_vocab::{
    job_counts, job_number, tests_in_force, ticket_in_force, written_by_merge_actor, CommitId,
    Typed,
};
use serde::Serialize;

use super::verify::{check_author, sort, Contents, Merge, Named, Run};
use super::Bundle;

/// Most characters shown of a text that somebody else wrote.
const MAX_SHOWN: usize = 300;
/// Most tests named for a merge, and most jobs named that a bundle lacks.
const MAX_NAMED: usize = 10;

/// The tests for a job, which were written and tried before its code.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobTests {
    /// Person whose key signed the patch with them.
    pub author: String,
    /// The head of the branch when they were accepted.
    pub base: String,
    /// That with these tests on top.
    pub commit: String,
    /// The runs by which they were accepted. Empty if the key of the merge actor that did so has
    /// been revoked for that time. What the merge itself rests on does not depend on them.
    pub runs: Vec<Run>,
    /// Those that failed without the code and pass with it, by the evidence for the merge.
    pub made_to_pass: Vec<String>,
}

/// What the hub says of a ticket. No signature covers any of it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TicketView {
    /// What it is about, in one line.
    pub title: String,
    /// Where it stands.
    pub state: TicketState,
    /// The jobs in the bundle, by their numbers.
    pub jobs: Vec<JobView>,
}

/// What the hub says of a job, and what the bundle shows of that.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobView {
    /// Its number within the ticket.
    pub job: String,
    /// Realm to work in.
    pub realm: String,
    /// What it is about, in one line.
    pub title: String,
    /// What it is to lead to.
    pub wants: Wants,
    /// Where it stands.
    pub state: JobState,
    /// What the bundle shows of it.
    pub shown: Shown,
    /// The jobs that it waits for, if it does.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waits_for: Vec<String>,
}

/// What a bundle shows of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Shown {
    /// A merge whose evidence holds.
    Merge,
    /// Nothing, as nothing was merged: it is done by the work of another job, or by an answer.
    NoMerge,
    /// Nothing, although the job is done and something was merged for it. The bundle does not
    /// verify.
    MissingMerge,
    /// Nothing, as it is not done.
    NotDone,
}

/// Whether a bundle is about a ticket. A contract that has the name of one is a contract.
pub(super) fn is_about_one(contents: &Contents) -> bool {
    let mut roles = contents.records.iter().map(|(r, _)| r.role);
    match contents.records.is_empty() {
        true => !contents.tickets.is_empty() || !contents.jobs.is_empty(),
        false => roles.any(TaskRole::is_for_ticket),
    }
}

/// What a tuple with evidence says beside the statement and contradicts it with. The signature does
/// not cover these fields, see [`mas_vocab::SignedKind::UNBOUND`]. `role` is that of the patch.
pub(super) fn check_labels(
    evidence: &Typed<Evidence>,
    statement: &VerifiedStatement,
    role: TaskRole,
) -> Result<(), String> {
    let request = &evidence.request;
    let says: &TestExecution = statement.get().ok_or("is about no test run")?;
    if request.role != role {
        return Err(format!(
            "is said to be for role {:?}, not {role:?}",
            request.role
        ));
    }
    if says.tests.source_commit.as_deref() != Some(request.tests_from.as_str()) {
        return Err(format!(
            "is said to have the tests of {}, but it is signed for those of {}",
            request.tests_from,
            says.tests.source_commit.as_deref().unwrap_or("no commit")
        ));
    }
    if says.policy.as_ref().map(|p| &p.digest) != request.policy.as_ref() {
        return Err(
            "is said to have been asked for by another policy than it is signed for".into(),
        );
    }
    Ok(())
}

/// Whether an intent is about just the merge that a record is about, and is not later. The patch is
/// not signed with the record, so a copy of a genuine one can name another.
pub(super) fn announces(intent: &Typed<MergeIntent>, record: &Typed<MergeRecord>) -> bool {
    let (i, r) = (intent, record);
    i.envelope.rev <= r.envelope.rev
        && (&i.realm, &i.contract, &i.target, i.role) == (&r.realm, &r.contract, &r.target, r.role)
        && (&i.base, &i.candidate, i.patch) == (&r.base, &r.candidate, r.patch)
}

/// Whether a merge record is one that a merge actor makes for a ticket: for code, and announced
/// before the branch was moved.
pub(super) fn check_record(
    verifier: &Verifier,
    contents: &Contents,
    record: &Typed<MergeRecord>,
) -> Result<(), String> {
    // Tests alone go nowhere, and the policy asks less of them.
    if record.role != TaskRole::Code {
        return Err(format!(
            "nothing is merged for a patch of role {:?}",
            record.role
        ));
    }
    // Whatever has become of its key.
    let ever = verifier.without_revocations();
    let announced = contents
        .intents
        .iter()
        .any(|i| written_by_merge_actor(&ever, &i.envelope, &record.realm) && announces(i, record));
    match announced {
        true => Ok(()),
        false => Err("the bundle does not have the merge intent that announced it".into()),
    }
}

/// The tests that were in force for a merge decided on at revision `decided`: who wrote them, that
/// the realm accepts work of theirs, and that they failed without the code. `named` is what the
/// merge itself rests on.
pub(super) fn check_tests(
    bundle: &Bundle,
    verifier: &Verifier,
    contents: &Contents,
    record: &Typed<MergeRecord>,
    decided: u64,
    named: &Named,
) -> Result<JobTests, String> {
    let (realm, ticket, job) = (&record.realm, &record.contract, &record.target);
    let before = || contents.tests.iter().filter(|t| t.envelope.rev < decided);
    let trusted = tests_in_force(verifier, before(), realm, ticket, job);
    // The key of the actor that accepted them can have been revoked after the merge.
    let ever = verifier.without_revocations();
    let tests = trusted.or_else(|| tests_in_force(&ever, before(), realm, ticket, job));
    let tests = tests.ok_or("the bundle does not have the tests that its code was written for")?;
    let runs = accepted_by(bundle, contents, tests, trusted.is_some());
    let hindered = hindered(named);
    if !hindered.is_empty() {
        return Err(format!(
            "tests that were there before pass with its code, but not next to its own tests: {}",
            hindered.join(", ")
        ));
    }
    Ok(JobTests {
        author: tests.author.clone(),
        base: tests.base.to_string(),
        commit: tests.commit.to_string(),
        runs: runs.map_err(|why| format!("the tests that its code was written for: {why}"))?,
        made_to_pass: made_to_pass(named),
    })
}

/// The runs by which tests were accepted. None if the verdict was signed with a key that is not
/// trusted any more; who wrote them has to be shown all the same.
fn accepted_by(
    bundle: &Bundle,
    contents: &Contents,
    tests: &Typed<Tests>,
    is_trusted: bool,
) -> Result<Vec<Run>, String> {
    let role = TaskRole::Test;
    let is_theirs = |p: &Typed<Patch>| {
        p.id() == tests.patch
            && p.role == role
            && (&p.realm, &p.contract, &p.target) == (&tests.realm, &tests.ticket, &tests.job)
            && (&p.diff, &p.author) == (&tests.diff, &tests.author)
            && p.envelope.rev < tests.envelope.rev
    };
    let mut patches = contents.patches.iter().map(|(patch, _)| patch);
    let patch = patches.find(|p| is_theirs(p));
    let patch = patch.ok_or("the bundle does not have their signed patch")?;
    let until = tests.envelope.rev;
    if !is_trusted {
        let policy = contents.policy_at(&tests.realm, until);
        let policy = policy.ok_or("the bundle has no policy of the realm from that time")?;
        check_author(policy, patch, &[])?;
        return Ok(Vec::new());
    }
    let decision = contents.decision(&tests.realm, &tests.commit, role, until)?;
    check_author(decision.policy, patch, &[])?;
    decision.check_named()?;
    let mut named = contents.named(&decision, role, None)?;
    let context = context(bundle, tests, role, &tests.base, &tests.commit);
    decision.check(&[], &[context], &named)?;
    sort(&mut named.runs);
    Ok(named.runs)
}

/// As the merge actor has it for a patch with tests.
fn context(
    bundle: &Bundle,
    tests: &Tests,
    role: TaskRole,
    base: &CommitId,
    candidate: &CommitId,
) -> EvaluationContext {
    EvaluationContext {
        space_id: bundle.space_id.clone(),
        realm: tests.realm.clone(),
        role,
        base: base.to_string(),
        candidate: candidate.to_string(),
        patch_author: tests.author.clone(),
        obligation: None,
        lineage: Lineage {
            contract: tests.ticket.clone(),
            target: tests.job.clone(),
        },
        fixture: None,
        consumers: Vec::new(),
    }
}

/// Tests from before that pass by themselves and not together with the new ones, which may have
/// switched them off. The merge actor merges nothing like that. The runs differ in nothing else.
fn hindered(named: &Named) -> Vec<String> {
    let passed = |phase: Phase| -> BTreeSet<&String> {
        let runs = named.statements.iter();
        let runs = runs.filter_map(|s| s.get::<TestExecution>());
        let runs = runs.filter(|r| r.phase == phase);
        runs.flat_map(|r| &r.passed_tests).collect()
    };
    let (before, now) = (passed(Phase::Regression), passed(Phase::Green));
    let gone = before.difference(&now);
    let gone = gone.filter(|t| !t.starts_with(TestExecution::PSEUDO));
    gone.take(MAX_NAMED).map(|t| t.to_string()).collect()
}

/// What failed in the control runs. The policy is satisfied, so it passed in the green ones.
fn made_to_pass(named: &Named) -> Vec<String> {
    let runs = named.statements.iter();
    let runs = runs.filter_map(|s| s.get::<TestExecution>());
    let controls = runs.filter(|r| (r.phase, r.result) == (Phase::Control, TestResult::Failed));
    let failed = controls.flat_map(|r| &r.failed_tests);
    let tests = failed.filter(|t| !t.starts_with(TestExecution::PSEUDO));
    let tests: BTreeSet<&String> = tests.collect();
    tests.into_iter().cloned().collect()
}

/// The ticket and its jobs as the hub has them, beside the merges that were shown, and all that does
/// not go together.
pub(super) fn view(
    bundle: &Bundle,
    verifier: &Verifier,
    contents: &Contents,
    merges: &[Merge],
) -> (Option<TicketView>, Vec<String>) {
    let mut failures = foreign(bundle);
    let mut jobs = BTreeMap::<u32, &Typed<Job>>::new();
    for job in &contents.jobs {
        // It is well-formed, so it has a number.
        let Some(number) = job_number(&job.job).filter(|_| job.ticket == bundle.contract) else {
            continue;
        };
        if !job_counts(job) {
            failures.push(format!(
                "job tuple {}: only the flow rules write jobs, and it is by {}",
                job.id(),
                job.envelope.author
            ));
        } else if jobs.insert(number, job).is_some() {
            failures.push(format!("there are two jobs {number}"));
        }
    }
    failures.extend(gaps(&jobs, contents));
    let views: Vec<JobView> = jobs
        .values()
        .map(|job| view_job(job, contents, merges, &mut failures))
        .collect();
    let ticket = ticket_in_force(
        verifier,
        &contents.tickets,
        &contents.jobs,
        &bundle.contract,
    );
    if ticket.is_none() {
        failures.push("the bundle does not have the ticket".into());
    }
    let ticket = ticket.map(|ticket| TicketView {
        title: ticket.title.clone(),
        state: ticket.state,
        jobs: views,
    });
    (ticket, failures)
}

/// Tuples about other work.
fn foreign(bundle: &Bundle) -> Vec<String> {
    let mut failures = Vec::new();
    for stored in &bundle.tuples {
        let tuple = &stored.tuple;
        let names = ["ticket", "contract"].iter();
        let mut names = names.filter_map(|field| tuple.get_str(field));
        if names.any(|name| name != bundle.contract) {
            failures.push(format!(
                "{} tuple {}: it is not about this ticket",
                tuple.kind,
                stored.id()
            ));
        }
    }
    failures
}

/// The jobs that there have to be, but that the bundle does not have. The flow rules number them one
/// by one and take none away, so the last can only be missed if something else names it. Every merge
/// actor can write tests for any job, so those of a realm that has no job here say nothing.
fn gaps(jobs: &BTreeMap<u32, &Typed<Job>>, contents: &Contents) -> Option<String> {
    let last = jobs.keys().next_back().copied();
    let before_last = 1..=last.unwrap_or(1);
    let of_jobs = jobs
        .values()
        .flat_map(|j| j.needs.iter().chain(&j.found_by));
    let of_records = contents.records.iter().map(|(r, _)| &r.target);
    let realms: BTreeSet<&String> = jobs.values().map(|j| &j.realm).collect();
    let tests = contents.tests.iter().filter(|t| realms.contains(&t.realm));
    let of_tests = tests.map(|t| &t.job);
    let named = of_jobs.chain(of_records).chain(of_tests);
    let named = named.filter_map(|job| job_number(job));
    let is_missing = |n: &u32| !jobs.contains_key(n);
    // There can be billions in a bundle that somebody made up.
    let mut missing: BTreeSet<u32> = before_last.filter(is_missing).take(MAX_NAMED).collect();
    missing.extend(named.filter(is_missing).take(MAX_NAMED));
    if missing.is_empty() {
        return None;
    }
    let missing: Vec<String> = missing.iter().map(u32::to_string).collect();
    Some(format!(
        "jobs of the ticket are missing in the bundle: {}",
        missing.join(", ")
    ))
}

fn view_job(
    job: &Typed<Job>,
    contents: &Contents,
    merges: &[Merge],
    failures: &mut Vec<String>,
) -> JobView {
    let merged = merges.iter().filter(|m| m.target == job.job);
    let (here, elsewhere): (Vec<_>, Vec<_>) = merged.partition(|m| m.realm == job.realm);
    for merge in elsewhere {
        failures.push(format!(
            "job {} is in realm {}, but the merge of {} for it is in realm {}",
            job.job, job.realm, merge.candidate, merge.realm
        ));
    }
    let commit = job.result.as_ref().and_then(|r| r.commit.as_ref());
    let commit = commit.filter(|_| job.state == JobState::Done);
    let is_shown = commit.map(|c| here.iter().any(|m| m.candidate == c.as_str()));
    let shown = match (job.state, is_shown) {
        (_, Some(false)) => Shown::MissingMerge,
        _ if !here.is_empty() => Shown::Merge,
        (JobState::Done, _) => Shown::NoMerge,
        _ => Shown::NotDone,
    };
    if let Some(commit) = commit.filter(|_| shown == Shown::MissingMerge) {
        // Otherwise there is a line already that says what is wrong with it.
        let mut records = contents.records.iter();
        if !records.any(|(r, _)| (&r.realm, &r.candidate) == (&job.realm, commit)) {
            failures.push(format!(
                "job {} is done with {commit}, but the bundle has no valid record of that merge",
                job.job
            ));
        }
    }
    JobView {
        job: job.job.clone(),
        realm: job.realm.clone(),
        title: job.title.clone(),
        wants: job.wants,
        state: job.state,
        shown,
        waits_for: match job.state {
            JobState::Waiting => job.needs.clone(),
            _ => Vec::new(),
        },
    }
}

/// The beginning of a text by somebody else.
fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_SHOWN) {
        Some((at, _)) => format!("{}[...]", &text[..at]),
        None => text.to_owned(),
    }
}

impl TicketView {
    /// How many jobs are not done, as a sentence without its full stop. Empty if all are.
    pub(super) fn undone(&self) -> String {
        let all = self.jobs.len();
        match self.jobs.iter().filter(|j| !j.is_done()).count() {
            0 => String::new(),
            _ if all == 1 => "NOT DONE: its only job".into(),
            n => format!("NOT DONE: {n} of its {all} jobs"),
        }
    }

    /// What others wrote stands at the end of a line, so that nothing it says looks like what this
    /// program says of the job.
    pub(super) fn describe(&self, id: &str, lines: &mut Vec<String>) {
        let says = "What the hub says of the ticket. No signature covers it, and that no job is \
                    missing is not shown.";
        lines.push(says.into());
        lines.push(format!(
            "  Ticket {id}, {}: {}",
            self.state,
            cut(&self.title)
        ));
        lines.extend(self.jobs.iter().map(JobView::describe));
    }
}

impl JobView {
    fn is_done(&self) -> bool {
        self.state == JobState::Done
    }

    fn describe(&self) -> String {
        let says = match (self.shown, self.wants) {
            (Shown::Merge, _) if self.is_done() => "done, with the merge below".into(),
            (Shown::Merge, _) => format!("{}, though there is the merge below", self.state),
            (Shown::NoMerge, Wants::Answer) => {
                "done WITHOUT A MERGE: it is a question, and the answer is not proven".into()
            }
            (Shown::NoMerge, Wants::Code) => {
                "done WITHOUT A MERGE of its own, so nothing is shown for it".into()
            }
            (Shown::MissingMerge, _) => "done, but its merge is NOT SHOWN".into(),
            (Shown::NotDone, _) if self.waits_for.is_empty() => {
                format!("NOT DONE, {}", self.state)
            }
            (Shown::NotDone, _) => {
                format!("NOT DONE, {} for {}", self.state, self.waits_for.join(", "))
            }
        };
        format!(
            "  Job {} in realm {}, {says}: {}",
            self.job,
            self.realm,
            cut(&self.title)
        )
    }
}

impl JobTests {
    /// Lines of the report, below the runs that the merge rests on.
    pub(super) fn describe(&self, lines: &mut Vec<String>) {
        if !self.made_to_pass.is_empty() {
            let mut names: Vec<&str> = self.made_to_pass.iter().map(String::as_str).collect();
            let more = names.len().saturating_sub(MAX_NAMED);
            names.truncate(MAX_NAMED);
            let more = match more {
                0 => String::new(),
                n => format!(" and {n} more"),
            };
            lines.push(format!(
                "    failed without the change and pass with it: {}{more}",
                cut(&names.join(", "))
            ));
        }
        lines.push(format!(
            "    the tests for it: {} on {}, patch signed by {}{}",
            self.commit,
            self.base,
            self.author,
            match self.runs.is_empty() {
                true =>
                    ". The key they were accepted with has been revoked, so that counts no more",
                false => ", accepted as they failed there:",
            }
        ));
        let runs = self.runs.iter().map(|run| run.describe(TaskRole::Test));
        lines.extend(runs.map(|line| format!("  {line}")));
    }
}
