//! Work on tickets: tests that fail, and then the code that makes them pass (section 14.6).
//!
//! The branch may move on while such a patch waits, as several jobs share a repository. So a
//! patch is built on the head of the branch, whatever it was made for, and judged there. In
//! the comments `H` is that head, `T` has the tests on top, and `C` the code on top of those.

use std::time::Duration;

use mas_core::{Claimed, Space, Step, Timestamp};
use mas_trust::{
    forbidden_paths, Digest, Evaluation, EvaluationContext, Lineage, Phase, Policy,
    SubjectSelector, TaskRole,
};
use mas_vocab::kinds::{
    Job, JobState, Patch, Task, Tests, Ticket, TicketState, VerifyRequest, Wants,
};
use mas_vocab::{
    job_counts, keeps_tests, takes_tickets_for, tests_in_force, ticket_in_force, BlobError,
    BlobStore, Candidate, CommitId, GitError, Kind, KitSelector, TestBehindLink, TestFiles,
    TicketWork, Typed,
};

use crate::config::{reason, Halt, Outcome, Refusal};
use crate::plan::{add, applicable, Line, Plan, Requests};
use crate::rules::Rules;
use crate::settle::out_undeduped;
use crate::{MergeActor, MergeError};

/// What a patch amounts to.
pub(crate) struct Built {
    /// The head of the branch that it was built for.
    pub base: CommitId,
    pub candidate: Candidate,
    /// For code, the tests between the two.
    pub tests: Option<InForce>,
}

/// The tests in force for a job.
pub(crate) struct InForce {
    /// Put on top of the head of the branch.
    pub candidate: Candidate,
    /// As they were offered.
    pub patch: Typed<Patch>,
}

/// Whether git has refused a diff for what it is.
pub(crate) fn is_unfit(e: &GitError) -> bool {
    matches!(
        e,
        GitError::DoesNotApply(_) | GitError::EmptyDiff | GitError::Unsupported { .. }
    )
}

/// Whether a diff cannot be had any more, however often one asks.
fn is_gone(e: &BlobError) -> bool {
    matches!(e, BlobError::NotFound(_) | BlobError::Corrupt(_))
}

/// The tests in force are of no use for the code. The job begins anew with tests, and the code
/// is not to blame.
fn tests_are_out(why: impl std::fmt::Display) -> Halt {
    Halt::reject(reason::TESTS_DO_NOT_APPLY, why)
}

/// Turns a patch down that is no attempt at anything the ticket wants done. No job is to suffer
/// for it.
fn not_asked_for(why: impl std::fmt::Display) -> Halt {
    Halt::Reject(Refusal {
        is_free: true,
        ..Refusal::new(reason::NOT_ASKED_FOR, why)
    })
}

/// Whether code is wanted for a job from this realm. If it is over, only once a person has it opened
/// again.
pub(crate) fn wants_code(job: &Job, realm: &str) -> bool {
    let goes_on = [JobState::Open, JobState::Waiting].contains(&job.state);
    goes_on && job.wants == Wants::Code && job.realm == realm
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// The ticket with this id that counts, whatever state it is in.
    pub(crate) async fn ticket(
        &self,
        rules: &Rules,
        id: &str,
    ) -> Result<Option<Typed<Ticket>>, MergeError> {
        let space = &self.config.space;
        let tickets = self.all(&Ticket::template_in(space).ticket(id)).await?;
        let jobs = self.all(&Job::template_in(space).ticket(id)).await?;
        let found = ticket_in_force(&rules.verifier, &tickets, &jobs, id);
        Ok(found.cloned())
    }

    /// The ticket a patch is for, as long as anybody wants work on it.
    async fn open_ticket(&self, rules: &Rules, id: &str) -> Result<Typed<Ticket>, Halt> {
        let Some(ticket) = self.ticket(rules, id).await? else {
            let dropped = Job::template_in(&self.config.space).ticket(id);
            let dropped = self.all(&dropped.state(JobState::Dropped)).await?;
            if dropped.iter().any(job_counts) {
                // The flow rules have found none to put back.
                let why =
                    format!("ticket {id} does not count any more, so nothing is merged for it");
                return Err(Halt::reject(reason::TICKET_WITHDRAWN, why));
            }
            return Err(Halt::Defer(format!("there is no ticket {id} that counts")));
        };
        if ticket.state != TicketState::Open {
            let why = format!(
                "ticket {id} is {}, so nothing is merged for it",
                ticket.state
            );
            return Err(Halt::reject(reason::TICKET_WITHDRAWN, why));
        }
        Ok(ticket)
    }

    /// A job of a ticket, as the flow rules have written it.
    pub(crate) async fn job(
        &self,
        ticket: &str,
        job: &str,
    ) -> Result<Option<Typed<Job>>, MergeError> {
        let template = Job::template_in(&self.config.space).ticket(ticket).job(job);
        let jobs = self.all(&template).await?.into_iter();
        Ok(jobs.filter(job_counts).max_by_key(Typed::id))
    }

    /// The job a patch is for, as long as anybody wants code for it from this realm.
    async fn open_job(&self, patch: &Patch) -> Result<Typed<Job>, Halt> {
        let (own, ticket, number) = (&self.config.realm, &patch.contract, &patch.target);
        match self.job(ticket, number).await? {
            Some(job) if wants_code(&job, own) => Ok(job),
            Some(job) => Err(not_asked_for(format!(
                "job {number} of {ticket}, which is {}, wants no code from realm {own}",
                job.state
            ))),
            None => Err(not_asked_for(format!("{ticket} has no job {number}"))),
        }
    }

    /// Turns a patch down unless the step that offered it consumed the task for that work.
    /// Whoever the realm accepts patches from could otherwise have anything merged in the name of
    /// any ticket, or exchange the tests for code that somebody else writes.
    async fn has_task(&self, rules: &Rules, patch: &Typed<Patch>) -> Result<(), Halt> {
        let task = self.consumed_task(rules, &patch.envelope).await?;
        let is_for_it = |task: &Task| {
            (&task.contract, &task.target, task.role, task.round)
                == (&patch.contract, &patch.target, patch.role, patch.round)
        };
        if task.as_ref().is_some_and(is_for_it) {
            return Ok(());
        }
        Err(not_asked_for(format!(
            "whoever offered the patch did not hold the task for round {} of role {:?} for job {} \
             of {}",
            patch.round, patch.role, patch.target, patch.contract
        )))
    }

    /// Puts a patch for a ticket on top of the branch as it is now.
    pub(crate) async fn build_for_ticket(
        &self,
        rules: &Rules,
        patch: &Typed<Patch>,
    ) -> Result<Built, Halt> {
        let (ticket, job) = (&patch.contract, &patch.target);
        self.has_task(rules, patch).await?;
        self.open_ticket(rules, ticket).await?;
        if patch.role == TaskRole::Answer {
            let why = "nothing is merged for an answer";
            return Err(Halt::reject(reason::NOT_IN_POLICY, why));
        }
        // Before what can be wrong with the patch itself: that costs the job a round.
        self.admit_author(rules, patch, &[]).await?;
        self.lines_for(rules, patch.role)?;
        self.open_job(patch).await?;
        let head = self.head(rules).await?;
        let tests = match patch.role {
            TaskRole::Code => Some(self.tests_on(rules, ticket, job, &head).await?),
            _ => None,
        };
        let beneath = tests.as_ref();
        let beneath = beneath.map_or(&head, |tests| &tests.candidate.commit);
        let diff = match self.diff(&patch.diff).await {
            Err(e) if is_gone(&e) => return Err(Halt::reject(reason::DOES_NOT_APPLY, e)),
            diff => diff?,
        };
        let work = TicketWork {
            ticket,
            job,
            role: patch.role,
        };
        let at = patch.envelope.created_at;
        let candidate = match self.build_on(rules, beneath, &diff, at, work).await {
            Ok(candidate) => candidate,
            // Made for another commit, on which it was all right.
            Err(e @ GitError::DoesNotApply(_)) if patch.base != *beneath => {
                let or_tests = match patch.role {
                    TaskRole::Code => ", or the tests of its job are others,",
                    _ => "",
                };
                let detail = format!(
                    "the branch has moved on{or_tests} since the patch was made for {}. On \
                     {beneath}, where it belongs now, it does not apply any more: {e}",
                    patch.base
                );
                return Err(Halt::Reject(Refusal {
                    is_free: true,
                    ..Refusal::new(reason::DOES_NOT_APPLY, detail)
                }));
            }
            Err(e) if is_unfit(&e) => return Err(Halt::reject(reason::DOES_NOT_APPLY, e)),
            Err(e) => return Err(e.into()),
        };
        Ok(Built {
            base: head,
            candidate,
            tests,
        })
    }

    async fn build_on(
        &self,
        rules: &Rules,
        base: &CommitId,
        diff: &[u8],
        at: Timestamp,
        work: TicketWork<'_>,
    ) -> Result<Candidate, GitError> {
        let (url, realm) = (&rules.realm.repo_url, &rules.realm.realm);
        let built = self.git.build_for_ticket(url, realm, base, diff, at, work);
        self.bounded(built).await
    }

    /// Holds the tests in force against the rules as they are now. Their author can have lost his
    /// standing since they were accepted, and they reach the branch only with the code.
    pub(crate) async fn admit_tests(
        &self,
        rules: &Rules,
        tests: &Typed<Patch>,
    ) -> Result<(), Halt> {
        let out = |why: String| {
            let (job, author) = (&tests.target, &tests.author);
            tests_are_out(format!(
                "the tests of job {job}, by {author}, do not count any more: {why}"
            ))
        };
        let signed = tests.verify(&rules.verifier);
        signed.map_err(|e| out(e.to_string()))?;
        match self.admit_author(rules, tests, &[]).await {
            Err(Halt::Reject(why)) => Err(out(why.detail)),
            other => other,
        }
    }

    /// `T`: the tests in force for a job on top of `head`, published.
    pub(crate) async fn tests_on(
        &self,
        rules: &Rules,
        ticket: &str,
        job: &str,
        head: &CommitId,
    ) -> Result<InForce, Halt> {
        let template = Tests::template_in(&self.config.space)
            .ticket(ticket)
            .job(job);
        let all = self.all(&template).await?;
        let own = &self.config.realm;
        let Some(tests) = tests_in_force(&rules.verifier, &all, own, ticket, job) else {
            let why = format!("there are no tests for job {job} of {ticket} that count");
            return Err(tests_are_out(why));
        };
        let offered = self.former_patch(tests.patch).await?;
        let Some(Ok(patch)) = offered.map(Typed::<Patch>::try_from) else {
            let why = format!("the patch with the tests of job {job} is nowhere to be found");
            return Err(tests_are_out(why));
        };
        self.admit_tests(rules, &patch).await?;
        let diff = match self.diff(&patch.diff).await {
            Err(e) if is_gone(&e) => return Err(tests_are_out(e)),
            diff => diff?,
        };
        // As when they were accepted: then it is the same commit if the branch is, too.
        let at = patch.envelope.created_at;
        let work = TicketWork {
            ticket,
            job,
            role: TaskRole::Test,
        };
        let built = self.build_on(rules, head, &diff, at, work).await;
        let candidate = built.map_err(|e| match is_unfit(&e) {
            true if tests.base == *head => tests_are_out(format!(
                "the tests of job {job} do not apply to {head}, the head of the branch: {e}"
            )),
            true => tests_are_out(format!(
                "the branch has moved on from {}, for which the tests of job {job} were \
                 accepted, and is at {head} now, where they do not apply any more: {e}",
                tests.base
            )),
            false => e.into(),
        })?;
        // Git and the runner have to find it.
        self.bounded(self.git.publish(&candidate)).await?;
        Ok(InForce { candidate, patch })
    }

    /// Holds what a patch for a ticket touches against the policy, and tests and code apart:
    /// whoever writes the code has no say in the tests, whatever the policy forbids.
    pub(crate) fn admit_paths_for_ticket(
        &self,
        rules: &Rules,
        role: TaskRole,
        built: &Built,
        tests: Option<&TestFiles>,
    ) -> Result<(), Halt> {
        let Some(tests) = tests else {
            let why = "no runner can tell the tests of the realm from its code";
            return Err(Halt::Defer(why.into()));
        };
        let touched = &built.candidate.touched;
        let list = |paths: &[String]| paths.join(", ");
        let stays = keeps_tests(&rules.policy);
        let beyond_tests = Policy {
            forbid_paths: tests.other_globs(&rules.policy.forbid_paths),
            ..rules.policy.clone()
        };
        if role == TaskRole::Test {
            let forbidden = forbidden_paths(&beyond_tests, touched)?;
            if !forbidden.is_empty() {
                let why = format!("the policy forbids touching {}", list(&forbidden));
                return Err(Halt::reject(reason::FORBIDDEN_PATH, why));
            }
            let others: Vec<_> = touched
                .iter()
                .filter(|p| !tests.is_test(p))
                .cloned()
                .collect();
            if !others.is_empty() {
                let why = format!(
                    "a patch with tests may touch nothing but tests, and not {}",
                    list(&others)
                );
                return Err(Halt::reject(reason::FORBIDDEN_PATH, why));
            }
            let existing = &built.candidate.existing;
            if stays && !existing.is_empty() {
                let why = format!(
                    "the tests that are there stay as they are, so a patch with tests may only add \
                     files, and not change or take away {}",
                    list(existing)
                );
                return Err(Halt::reject(reason::FORBIDDEN_PATH, why));
            }
            return Ok(());
        }
        // They were admitted once, but the policy may be another one by now.
        if let Some(InForce { candidate, .. }) = &built.tests {
            let mut forbidden = forbidden_paths(&beyond_tests, &candidate.touched)?;
            if stays {
                forbidden.extend(candidate.existing.iter().cloned());
            }
            if !forbidden.is_empty() {
                let why = format!(
                    "the tests of this job touch {}, which the policy forbids by now",
                    list(&forbidden)
                );
                return Err(tests_are_out(why));
            }
        }
        let mut forbidden = forbidden_paths(&rules.policy, touched)?;
        for path in touched.iter().filter(|path| tests.is_test(path)) {
            if !forbidden.contains(path) {
                forbidden.push(path.clone());
            }
        }
        let behind = built.candidate.tests_behind_links(tests);
        let behind = behind.map_err(|e| Halt::reject(reason::DOES_NOT_APPLY, e))?;
        for TestBehindLink { test, file } in behind {
            forbidden.push(format!("{test}, where a symbolic link leads to {file}"));
        }
        if !forbidden.is_empty() {
            let why = format!(
                "a patch with code may touch neither tests nor what the policy forbids, and \
                 not {}",
                list(&forbidden)
            );
            return Err(Halt::reject(reason::FORBIDDEN_PATH, why));
        }
        Ok(())
    }

    /// The lines of the policy about patches of a ticket role. Judging one by a line that no request
    /// can answer would turn down every patch, whatever its author does. So then patches wait, and
    /// the flow rules tell people.
    fn lines_for<'a>(&self, rules: &'a Rules, role: TaskRole) -> Result<Vec<Line<'a>>, Halt> {
        let lines = applicable("line", &rules.policy.require, role);
        if lines.is_empty() {
            let own = &self.config.realm;
            let why = format!("the policy of realm {own} has no line for {role:?} patches");
            return Err(Halt::reject(reason::NOT_IN_POLICY, why));
        }
        takes_tickets_for(&rules.policy, role).map_err(Halt::Defer)?;
        Ok(lines)
    }

    /// The requests for a patch for a ticket: the new tests at `H`, where they have to fail,
    /// and for code all tests at `C`, those of `T` and those there were.
    pub(crate) async fn plan_for_ticket(
        &self,
        rules: &Rules,
        patch: &Patch,
        (base, candidate): (&CommitId, &CommitId),
        landed: bool,
    ) -> Result<Plan, Halt> {
        let (own, role) = (&self.config.realm, patch.role);
        let mut rests_on = Vec::new();
        // What was merged stays, whatever becomes of the ticket.
        if !landed {
            rests_on.push(self.open_ticket(rules, &patch.contract).await?.this());
        }
        let lines = self.lines_for(rules, role)?;
        if !landed {
            rests_on.push(self.open_job(patch).await?.this());
        }
        let mut requests = Requests::default();
        for Line { line, .. } in &lines {
            let subject = match line.subject {
                SubjectSelector::Base => base,
                SubjectSelector::Candidate => candidate,
            };
            let tests_from = match line.phase {
                Phase::Regression => base,
                _ => candidate,
            };
            let request = VerifyRequest {
                realm: own.clone(),
                subject: subject.clone(),
                phase: line.phase,
                kit: KitSelector::PreExisting,
                tests_from: tests_from.clone(),
                base: base.clone(),
                fixture: None,
                contract: patch.contract.clone(),
                target: patch.target.clone(),
                role,
                obligation: None,
                runs: line.min_runs.max(1),
                policy: Some(rules.policy_digest.clone()),
            };
            add(&mut requests, request, line.expect);
        }
        let (requests, expects) = requests;
        Ok(Plan {
            requests,
            expects,
            last_dependency: None,
            context: EvaluationContext {
                space_id: self.config.space_id.clone(),
                realm: own.clone(),
                role,
                base: base.to_string(),
                candidate: candidate.to_string(),
                patch_author: patch.author.clone(),
                obligation: None,
                lineage: Lineage {
                    contract: patch.contract.clone(),
                    target: patch.target.clone(),
                },
                fixture: None,
                consumers: Vec::new(),
            },
            extra: Vec::new(),
            base: base.clone(),
            rests_on,
        })
    }

    /// Puts the tests of a patch into force, which is all that becomes of it: nothing goes to
    /// the branch before there is the code. One step, so a crash loses nothing. `None` if what
    /// the decision rests on has changed, so that all has to be looked at again.
    pub(crate) async fn accept_tests(
        &self,
        rules: &Rules,
        held: Option<&Claimed>,
        patch: &Typed<Patch>,
        plan: &Plan,
        evaluation: &Evaluation,
        candidate: &Candidate,
    ) -> Result<Option<Outcome>, Halt> {
        let Some(claimed) = held else {
            return Err(Halt::Defer("the patch is not held".into()));
        };
        let commit = candidate.commit.clone();
        let tests = Tests {
            ticket: patch.contract.clone(),
            job: patch.target.clone(),
            realm: patch.realm.clone(),
            round: patch.round,
            base: plan.base.clone(),
            commit: commit.clone(),
            diff: patch.diff.clone(),
            patch: patch.id(),
            author: patch.author.clone(),
            touched: candidate.touched.clone(),
        };
        let step = plan.rest_on_ticket(Step::new().guard(claimed.consume()));
        let verdict = self.verdict(rules, plan, evaluation, &commit)?;
        let step = self.out_verdict(step, rules, &verdict).await?;
        let step = out_undeduped(step, &self.config.space, &tests)?;
        let done = self.space.step(&step, Duration::ZERO).await?;
        Ok(done.map(|_| Outcome::TestsAccepted { commit }))
    }

    /// A blob with a diff, as long as it is what its digest says.
    pub(crate) async fn diff(&self, digest: &Digest) -> Result<Vec<u8>, BlobError> {
        let diff = self.blobs().get(digest).await?;
        match Digest::of_bytes(&diff) == *digest {
            true => Ok(diff),
            false => Err(BlobError::Corrupt(digest.clone())),
        }
    }
}
