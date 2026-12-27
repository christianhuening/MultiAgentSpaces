//! What the space says about tickets, besides what [`World`] has read of it already, and the
//! questions the rules and the status ask of it.

use std::collections::{BTreeMap, BTreeSet};

use mas_core::{Constraint, MetaKey, Space, Step, Template};
use mas_trust::{TaskRole, Verifier};
use mas_vocab::kinds::{
    FollowUp, FollowUpState, Job, JobState, MergeRecord, Patch, Report, Task, Tests, Ticket,
    TicketState, Wants,
};
use mas_vocab::{
    follow_up_counts, job_counts, job_number, split_run, task_counts, tests_in_force,
    ticket_counts, ticket_in_force, written_by_merge_actor, Kind, TemplateOf, Typed, VocabError,
};

use crate::world::{after, Scanner, Unreadable, World};

/// The tuples about tickets, or about one.
///
/// To be read after the [`World`], and the reports come last. So whatever an agent or a merge
/// actor has finished is either seen or has put out something newer than the last tuple seen
/// here, which [`Desk::quiet`] looks for.
pub(crate) struct Board {
    /// Those that count.
    tickets: Vec<Typed<Ticket>>,
    /// The others. Nobody goes by them, but they can hold the key of one that does.
    foreign: Vec<Typed<Ticket>>,
    last_ticket: u64,
    jobs: Vec<Typed<Job>>,
    last_job: u64,
    follow_ups: Vec<Typed<FollowUp>>,
    last_follow_up: u64,
    /// By the merge actors of the realms they are about.
    tests: Vec<Typed<Tests>>,
    /// Theirs as well, but with keys that have been revoked since.
    former_tests: Vec<Typed<Tests>>,
    last_tests: u64,
    /// Whoever wrote them.
    pub reports: Vec<Typed<Report>>,
    last_report: u64,
    pub unreadable: Vec<Unreadable>,
}

impl Board {
    pub async fn read(
        space: &(impl Space + ?Sized),
        world: &World,
        ticket: Option<&str>,
    ) -> Result<Board, VocabError> {
        let which = || ticket.map_or(Constraint::Exists, Constraint::from);
        let name = &world.space;
        let mut scan = Scanner {
            space,
            rev: None,
            unreadable: Vec::new(),
            malformed: Vec::new(),
        };
        let tickets = Ticket::template_in(name).ticket(which());
        let tickets = scan.all(tickets).await?;
        let last_ticket = scan.last(&tickets);
        let counts = |t: &Typed<Ticket>| ticket_counts(&world.verifier, t);
        let (tickets, foreign) = tickets.into_iter().partition(counts);
        let mut jobs = scan.all(Job::template_in(name).ticket(which())).await?;
        let last_job = scan.last(&jobs);
        jobs.retain(job_counts);
        jobs.sort_by_key(|j| job_number(&j.job));
        let follow_ups = FollowUp::template_in(name).ticket(which());
        let mut follow_ups = scan.all(follow_ups).await?;
        let last_follow_up = scan.last(&follow_ups);
        follow_ups.retain(follow_up_counts);
        follow_ups.sort_by_key(|f| f.number);
        let mut tests = scan.all(Tests::template_in(name).ticket(which())).await?;
        let last_tests = scan.last(&tests);
        let ever = world.verifier.without_revocations();
        tests.retain(|t| written_by_merge_actor(&ever, &t.envelope, &t.realm));
        let count =
            |t: &Typed<Tests>| written_by_merge_actor(&world.verifier, &t.envelope, &t.realm);
        let (tests, former_tests) = tests.into_iter().partition(count);
        let reports = scan.all(Report::template_in(name).ticket(which())).await?;
        let last_report = scan.last(&reports);
        Ok(Board {
            tickets,
            foreign,
            last_ticket,
            jobs,
            last_job,
            follow_ups,
            last_follow_up,
            tests,
            former_tests,
            last_tests,
            reports,
            last_report,
            unreadable: scan.unreadable,
        })
    }

    /// The jobs of a ticket by their numbers.
    pub fn jobs<'a>(&'a self, ticket: &'a str) -> impl Iterator<Item = &'a Typed<Job>> {
        self.jobs.iter().filter(move |j| j.ticket == ticket)
    }

    /// The runs of a ticket that have jobs, by their numbers, with their ids.
    pub fn runs(&self, base: &str) -> BTreeMap<u32, &str> {
        let ids = self.jobs.iter().map(|j| j.ticket.as_str());
        let runs = ids.map(|id| (split_run(id), id));
        let runs = runs.filter(|((of, _), _)| *of == base);
        runs.map(|((_, run), id)| (run, id)).collect()
    }

    /// The ticket with this id, see [`ticket_in_force`].
    pub fn ticket(&self, verifier: &Verifier, id: &str) -> Option<&Typed<Ticket>> {
        ticket_in_force(verifier, &self.tickets, &self.jobs, id)
    }

    /// Every ticket with what there is for it.
    pub fn desks<'a>(&'a self, world: &'a World) -> Vec<Desk<'a>> {
        let ids: BTreeSet<_> = self.tickets.iter().map(|t| t.ticket.as_str()).collect();
        let tickets = ids
            .into_iter()
            .filter_map(|id| self.ticket(&world.verifier, id));
        let desks = tickets.map(|ticket| Desk {
            world,
            board: self,
            ticket,
            jobs: self.jobs(&ticket.ticket).collect(),
        });
        desks.collect()
    }

    /// The first job of every ticket that has jobs and is gone.
    pub fn orphans(&self, verifier: &Verifier) -> Vec<&Typed<Job>> {
        let firsts = self.jobs.iter().filter(|j| job_number(&j.job) == Some(1));
        firsts
            .filter(|j| self.ticket(verifier, &j.ticket).is_none())
            .collect()
    }

    /// Whether nothing is left to do for any job of a ticket.
    pub fn is_over(&self, ticket: &str) -> bool {
        let ended = |j: &Typed<Job>| [JobState::Done, JobState::Dropped].contains(&j.state);
        self.jobs(ticket).all(ended)
    }

    pub fn follow_ups<'a>(&'a self, ticket: &'a str) -> impl Iterator<Item = &'a Typed<FollowUp>> {
        let all = self.follow_ups.iter();
        all.filter(move |f| f.ticket == ticket)
    }

    /// What stands in the place of a ticket that is gone.
    pub fn in_the_place_of<'a>(
        &'a self,
        ticket: &'a str,
    ) -> impl Iterator<Item = &'a Typed<Ticket>> {
        let all = self.tickets.iter().chain(&self.foreign);
        all.filter(move |t| t.ticket == ticket)
    }

    pub fn newer_ticket(&self, space: &str, ticket: &str) -> Template {
        newer(Ticket::template_in(space).ticket(ticket), self.last_ticket)
    }

    pub fn newer_job(&self, space: &str, ticket: &str) -> Template {
        newer(Job::template_in(space).ticket(ticket), self.last_job)
    }

    /// Whether somebody is to work on a job, given by what a task or report says of it.
    pub fn is_open(&self, ticket: &str, job: &str, realm: &str) -> bool {
        let mut jobs = self.jobs(ticket);
        jobs.any(|j| (&*j.job, &*j.realm, j.state) == (job, realm, JobState::Open))
    }
}

/// Matches the job if somebody is to work on it. Once it does not, tasks and reports for it are
/// of no use, and they are never needed again: a job that is opened again gets a new task.
pub(super) fn open_job(space: &str, ticket: &str, job: &str, realm: &str) -> Template {
    let of_ticket = Job::template_in(space).ticket(ticket);
    of_ticket.job(job).realm(realm).state(JobState::Open).into()
}

/// One ticket and what belongs to it.
pub(crate) struct Desk<'a> {
    pub world: &'a World,
    pub board: &'a Board,
    pub ticket: &'a Typed<Ticket>,
    /// By their numbers.
    pub jobs: Vec<&'a Typed<Job>>,
}

impl<'a> Desk<'a> {
    pub fn id(&self) -> &'a str {
        &self.ticket.ticket
    }

    pub fn job(&self, number: &str) -> Option<&'a Typed<Job>> {
        self.jobs.iter().copied().find(|j| j.job == number)
    }

    /// Those of these jobs that are not done.
    pub fn undone(&self, jobs: &[String]) -> Vec<String> {
        let is_done = |n: &String| self.job(n).is_some_and(|j| j.state == JobState::Done);
        jobs.iter().filter(|n| !is_done(n)).cloned().collect()
    }

    /// How often tests for a job have been accepted, whatever has become of the key by which they
    /// were.
    pub fn times_tested(&self, job: &Job) -> usize {
        self.ever_tested(job).count()
    }

    /// The round of the last of them.
    pub fn round_of_tests(&self, job: &Job) -> Option<u32> {
        let last = self.ever_tested(job).max_by_key(|t| t.id());
        last.map(|t| t.round)
    }

    /// The rounds of all of them.
    pub fn rounds_of_tests(&self, job: &Job) -> BTreeSet<u32> {
        self.ever_tested(job).map(|t| t.round).collect()
    }

    fn ever_tested<'b>(&'b self, job: &'b Job) -> impl Iterator<Item = &'a Typed<Tests>> + 'b {
        let all = self.board.tests.iter().chain(&self.board.former_tests);
        all.filter(|t| (&t.ticket, &t.job, &t.realm) == (&job.ticket, &job.job, &job.realm))
    }

    /// Whether the code of a job is to be written although no tests for it are in force: the key
    /// of the merge actor that had accepted them is not trusted any more.
    pub fn lacks_tests(&self, job: &Job) -> bool {
        job.role == TaskRole::Code && self.tests_in_force(job).is_none()
    }

    /// The tests that the code of a job has to pass, see [`mas_vocab::tests_in_force`].
    pub fn tests_in_force(&self, job: &Job) -> Option<&'a Typed<Tests>> {
        let (verifier, tests) = (&self.world.verifier, &self.board.tests);
        tests_in_force(verifier, tests, &job.realm, &job.ticket, &job.job)
    }

    pub fn follow_ups(&self) -> impl Iterator<Item = &'a Typed<FollowUp>> {
        self.board.follow_ups(self.id())
    }

    /// What was found on the way in earlier runs of the ticket and is filed, or is going to be.
    pub fn found_earlier(&self) -> impl Iterator<Item = &'a Typed<FollowUp>> {
        let (base, run) = split_run(self.id());
        let runs = self.board.runs(base).into_iter();
        let runs = runs.filter(move |(earlier, _)| *earlier < run);
        let (board, verifier) = (self.board, &self.world.verifier);
        runs.flat_map(move |(_, id)| {
            // Nobody files anything for a ticket that is withdrawn.
            let ticket = board.ticket(verifier, id);
            let goes_on = ticket.is_some_and(|t| t.state != TicketState::Withdrawn);
            let all = board.follow_ups(id);
            all.filter(move |f| goes_on || f.state == FollowUpState::Filed)
        })
    }

    /// The first report on a job that nobody has looked at yet.
    pub fn report(&self, job: &Job) -> Option<&'a Typed<Report>> {
        let reports = &self.board.reports;
        reports
            .iter()
            .find(|r| (&r.ticket, &r.job, &r.realm) == (&job.ticket, &job.job, &job.realm))
    }

    /// The task that somebody works on or can take.
    pub fn task(&self, job: &Job) -> Option<&'a Typed<Task>> {
        self.world.tasks.iter().find(|t| {
            (&t.contract, &t.target, &t.realm) == (&job.ticket, &job.job, &job.realm)
                && t.role.is_for_ticket()
                && !t.envelope.dead
                && task_counts(&self.world.verifier, t)
        })
    }

    /// The patch that the merge actor has yet to decide on. One that the space has given up can
    /// be neither taken nor consumed, and stays; that it was accepted as tests, the tests say. For
    /// a question nothing is merged, so that none matters.
    pub fn patch(&self, job: &Job) -> Option<&'a Typed<Patch>> {
        if job.wants == Wants::Answer {
            return None;
        }
        let is_accepted = |p: &Typed<Patch>| {
            let mut tests = self.board.tests.iter().chain(&self.board.former_tests);
            p.envelope.dead && tests.any(|t| t.patch == p.id())
        };
        self.world.patches.iter().find(|p| {
            (&p.contract, &p.target, &p.realm) == (&job.ticket, &job.job, &job.realm)
                && p.role.is_for_ticket()
                && !is_accepted(p)
        })
    }

    /// The merge of the job's code.
    pub fn merge(&self, job: &Job) -> Option<&'a Typed<MergeRecord>> {
        let merges = &self.world.merges;
        merges.newest(&job.realm, TaskRole::Code, &job.ticket, &job.job)
    }

    /// Whether something is under way for the job already: somebody has its task or can take it,
    /// or a merge actor has yet to say what becomes of a patch.
    pub fn is_busy(&self, job: &Job) -> bool {
        let (realm, code) = (&job.realm, TaskRole::Code);
        self.task(job).is_some()
            || self.patch(job).is_some()
            || self.world.is_in_doubt(realm, code, &job.ticket, &job.job)
    }

    /// The guards of every step that changes a job: the ticket is as it was read, and so are its
    /// jobs. A job changes by a new tuple, so there is a newer one if not.
    pub fn unchanged(&self) -> Step {
        let step = Step::new().read(self.ticket.this());
        step.absent(self.newer_job())
    }

    pub fn newer_job(&self) -> Template {
        self.board.newer_job(&self.world.space, self.id())
    }

    pub fn newer_follow_up(&self) -> Template {
        let all = FollowUp::template_in(&self.world.space).ticket(self.id());
        newer(all, self.board.last_follow_up)
    }

    /// Adds the guards of a step that puts out a task: nothing has happened about the job that
    /// was not seen here. Otherwise it could get a second task, or one for work that is done.
    pub fn quiet(&self, step: Step, job: &Job) -> Step {
        let (world, board) = (self.world, self.board);
        let (space, ticket, number) = (&world.space, &job.ticket, &job.job);
        let tasks = Task::template_in(space).contract(ticket).target(number);
        let patches = Patch::template_in(space).contract(ticket).target(number);
        let merges = MergeRecord::template_in(space).contract(ticket);
        let tests = Tests::template_in(space).ticket(ticket).job(number);
        let reports = Report::template_in(space).ticket(ticket).job(number);
        step.absent(newer(tasks, world.last_task))
            .absent(newer(patches, world.last_patch))
            .absent(newer(merges.target(number), world.last_merge))
            .absent(newer(tests, board.last_tests))
            .absent(newer(reports, board.last_report))
    }
}

fn newer<T>(those: TemplateOf<T>, id: u64) -> Template {
    those.meta(MetaKey::Id, after(id)).into()
}
