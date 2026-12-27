//! The rules of section 14.4.

use mas_core::{MetaKey, OutOpts, Space, SpaceError, Step, Template};
use mas_trust::TaskRole;
use mas_vocab::kinds::{
    reason, ContextDoc, FollowUpState, IssueState, Job, JobResult, JobState, MergeRecord, Problem,
    Rejection, Report, ReportOutcome, Task, Ticket, TicketState, Wants,
};
use mas_vocab::{
    answered_task, newest_policy, one_line, roles, scan_kind, takes_tickets, task_counts,
    ticket_counts, written_by_merge_actor, written_by_owner, Kind, Returned, StepExt, Typed,
    VocabError, FIRST_ROUND, JOB_FAILED, TESTS_FAIL_WITHOUT_PATCH,
};

use super::board::{open_job, Board, Desk};
use super::briefs::{document, said, Scene};
use super::text::{cut, quote, title};
use super::verdict::{failed, had_enough_tests, judge, MAX_DESCRIPTION};
use crate::rules::{note, out_problem, Rules, Tick};
use crate::world::{after, last_out, taken_by, times_out, World};

/// How often a task that vanished is put out in all, before a person has to look at it. Whoever
/// takes it may do so again and again, and each time an agent has worked for nothing.
const MAX_LOST: usize = 10;
/// Most room for the words of the agent in why a job has failed whose patch was turned down. What
/// the merge actor says comes after them.
const MAX_SAID: usize = 4 << 10;
/// Why tests that had been accepted are of no use, if it is not for how they fit the branch.
const NONE_COUNT: &str = "None that count are left: the key of the merge actor that had accepted \
                          them is not trusted any more.";
/// Why nothing is done for a ticket: whoever wrote it may not do so any more. The id of its first
/// job follows.
const DOES_NOT_COUNT: &str = "ticket-does-not-count#";
/// What `mas problem close --note` puts between the text of a problem and the note.
const CLOSED: &str = "\n\nClosed: ";

impl<S: Space> Rules<S> {
    /// One pass over all tickets. Each gets one step further at most: what comes after a step
    /// goes by what the step has written, which only the next pass reads.
    pub(crate) async fn tend_tickets(
        &self,
        world: &World,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let board = Board::read(&self.space, world, None).await?;
        tick.unreadable.extend(board.unreadable.iter().cloned());
        self.sweep(world, &board, tick).await?;
        for job in board.orphans(&world.verifier) {
            let done = self.put_back(world, &board, job, tick).await;
            note(tick, format!("putting back ticket {}", job.ticket), done)?;
        }
        for desk in board.desks(world) {
            match desk.ticket.state {
                TicketState::Open => self.go_on(&desk, tick).await?,
                TicketState::Withdrawn => {
                    let done = self.withdraw(&desk, tick).await;
                    note(tick, format!("withdrawing ticket {}", desk.id()), done)?;
                }
                TicketState::Done => {}
            }
            let end = match desk.ticket.state {
                TicketState::Open => continue,
                TicketState::Withdrawn => "the ticket was withdrawn.",
                TicketState::Done => "the ticket is done.",
            };
            let same = Step::new().read(desk.ticket.this());
            let done = self.close_problems(world, desk.id(), &same, end, tick);
            let done = done.await;
            note(tick, format!("closing problems of {}", desk.id()), done)?;
        }
        Ok(())
    }

    /// Takes away reports and tasks from which nothing can follow any more: they are for no job
    /// that is open. Reports that nobody can read would keep their ticket from being done.
    async fn sweep(&self, world: &World, board: &Board, tick: &mut Tick) -> Result<(), VocabError> {
        let space = &world.space;
        let garbled = board.unreadable.iter().filter(|u| u.kind == Report::KIND);
        for report in garbled {
            let step = Step::new().take(Template::new(space, Report::KIND).id(report.id));
            if self.step(&step).await?.is_some() {
                tick.discarded.push(format!("tuple {}", report.id));
            }
        }
        for r in &board.reports {
            if board.is_open(&r.ticket, &r.job, &r.realm) {
                continue;
            }
            let no_job = open_job(space, &r.ticket, &r.job, &r.realm);
            let step = Step::new().absent(no_job).take(r.this());
            if self.step(&step).await?.is_some() {
                tick.discarded.push(r.task.clone());
            }
        }
        let tasks = world.tasks.iter().filter(|t| t.role.is_for_ticket());
        for t in tasks.filter(|t| !t.envelope.dead && t.envelope.lease.is_none()) {
            // Of one by an owner, no report would count.
            let mut step = Step::new().take(t.this());
            if task_counts(&world.verifier, t) {
                if board.is_open(&t.contract, &t.target, &t.realm) {
                    continue;
                }
                step = step.absent(open_job(space, &t.contract, &t.target, &t.realm));
            }
            if self.step(&step).await?.is_some() {
                tick.withdrawn.push(t.key());
            }
        }
        Ok(())
    }

    /// Puts a ticket back that somebody took although it is not theirs, or put one of their own
    /// realm in the place of. If there never was one that counts, nobody is to work on it any more.
    /// `job` is its first.
    async fn put_back(
        &self,
        world: &World,
        board: &Board,
        job: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let (space, ticket) = (&world.space, &job.ticket);
        let was_dropped = board.jobs(ticket).any(|j| j.state == JobState::Dropped);
        if was_dropped && board.is_over(ticket) {
            return Ok(());
        }
        let same = Ticket::template_in(space).ticket(ticket).realm(&job.realm);
        let counts = |t: &Typed<Ticket>| ticket_counts(&world.verifier, t);
        let Some(last) = last_out(&self.space, &same, 0, counts).await? else {
            return self.disown(world, board, job, tick).await;
        };
        if last.state != TicketState::Open && board.is_over(ticket) {
            // Nothing is left to do for it.
            return Ok(());
        }
        let step = Step::new().absent(board.newer_ticket(space, ticket));
        let others = board.in_the_place_of(ticket);
        let step = others.fold(step, |step, t| step.take(t.this()));
        if self
            .step(&step.out_kind(space, &last.item)?)
            .await?
            .is_some()
        {
            tick.restored.push(ticket.clone());
        }
        Ok(())
    }

    /// Ends the work on a ticket that does not count any more, and tells people, once.
    async fn disown(
        &self,
        world: &World,
        board: &Board,
        first: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let (space, ticket) = (&world.space, &first.ticket);
        let mut step = Step::new()
            .absent(board.newer_ticket(space, ticket))
            .absent(board.newer_job(space, ticket));
        let end = "the ticket does not count any more.";
        self.close_problems(world, ticket, &step, end, tick).await?;
        let mut dropped = Vec::new();
        let left = board.jobs(ticket).filter(|j| j.state != JobState::Done);
        for job in left {
            let new = job.with_state(JobState::Dropped);
            step = step.replace(job, &new)?;
            dropped.push((new.key(), new.state));
        }
        for follow_up in board.follow_ups(ticket) {
            if follow_up.state == FollowUpState::Wanted {
                step = step.take(follow_up.this());
            }
        }
        if dropped.is_empty() {
            return Ok(());
        }
        let problem = Problem {
            key: Problem::key_for(ticket, &format!("{DOES_NOT_COUNT}{}", first.id())),
            state: IssueState::Open,
            text: format!(
                "Nobody works on the ticket {ticket} any more: the key of whoever wrote it is not \
                 trusted any more, or not for realm {0:?}. What was merged for it stays. If the \
                 rest is still wanted, an owner of realm {0:?} writes it once more, with mas \
                 ticket new and under another id. Then close this problem.",
                first.realm
            ),
        };
        let step = out_problem(step, space, &problem)?;
        if self.step(&step).await?.is_some() {
            tick.jobs.extend(dropped);
            tick.problems.push(problem.key);
        }
        Ok(())
    }

    /// Brings an open ticket one step further, by the first of its jobs for which there is
    /// something to do.
    async fn go_on(&self, desk: &Desk<'_>, tick: &mut Tick) -> Result<(), VocabError> {
        if desk.jobs.is_empty() {
            let done = self.start(desk, tick).await;
            return note(tick, format!("starting ticket {}", desk.id()), done);
        }
        for job in &desk.jobs {
            match self.work_on(desk, job, tick).await {
                Ok(false) => {}
                Ok(true) => return Ok(()),
                Err(e) => note(tick, format!("job {}", job.key()), Err(e))?,
            }
        }
        let done = self.finish(desk, tick).await;
        note(tick, format!("finishing ticket {}", desk.id()), done)
    }

    /// Whether anything about the job has changed, or somebody else was faster.
    async fn work_on(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        if job.state == JobState::Failed {
            return self.stuck(desk, job, tick).await;
        }
        if job.state == JobState::Waiting && desk.undone(&job.needs).is_empty() {
            return self.resume(desk, job, tick).await;
        }
        if job.state != JobState::Open {
            return Ok(false);
        }
        // What was found with the work must not get lost if the work has been merged.
        if let Some(report) = desk.report(job) {
            return self.take_report(desk, job, report, tick).await;
        }
        if let Some(merge) = desk.merge(job) {
            let step = desk.unchanged().read(merge.this());
            return self.turn(step, job, &merged(job, merge), tick).await;
        }
        if let Err(why) = is_declared(desk.world, &job.realm) {
            return self.give_up(desk, job, &why, tick).await;
        }
        if desk.is_busy(job) {
            return self.wait(desk, job, tick).await;
        }
        self.next_task(desk, job, tick).await
    }

    /// Nothing is to be done for a job for which something is under way, unless nothing can come
    /// of it: the merge actor turns no patch down for what is wrong with the policy.
    async fn wait(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        if desk.patch(job).is_none() {
            return Ok(false);
        }
        let policy = self.policy(desk.world, &job.realm).await?;
        let Some(Err(why)) = policy.map(|p| takes_tickets(&p)) else {
            return Ok(false);
        };
        let new = failed(job, &unfit(&job.realm, &why));
        self.turn(desk.unchanged(), job, &new, tick).await
    }

    /// Rule 1.
    async fn start(&self, desk: &Desk<'_>, tick: &mut Tick) -> Result<(), VocabError> {
        let ticket = desk.ticket;
        let mut realms = desk.world.realms.iter();
        let Some(realm) = realms.find(|r| r.realm == ticket.realm) else {
            return Ok(());
        };
        if ticket.wants == Wants::Code && self.policy(desk.world, &realm.realm).await?.is_none() {
            // Its owner has not finished setting it up.
            return Ok(());
        }
        let job = Job {
            ticket: ticket.ticket.clone(),
            job: FIRST_JOB.into(),
            realm: ticket.realm.clone(),
            state: JobState::Open,
            wants: ticket.wants,
            role: ticket.wants.first_role(),
            depth: 0,
            title: title(&ticket.title, Report::MAX_TITLE_CHARS),
            description: cut(&ticket.body, MAX_DESCRIPTION),
            found_by: None,
            needs: Vec::new(),
            result: None,
            why: None,
        };
        let job = self.admitted(desk.world, job).await?;
        let step = desk.unchanged().read(realm.this());
        let scene = Scene {
            desk,
            jobs: vec![&job],
        };
        let (step, task) = self.out_new(step, &scene, &job)?;
        if self.step(&step).await?.is_some() {
            tick.jobs.push((job.key(), job.state));
            tick.ticket_tasks.extend(task);
        }
        Ok(())
    }

    /// What the owner of a realm accepts.
    async fn policy(
        &self,
        world: &World,
        realm: &str,
    ) -> Result<Option<mas_trust::Policy>, VocabError> {
        newest_policy(&self.space, &world.space, &world.verifier, realm).await
    }

    /// The job, or a failed one if its realm takes no work of this kind: then no agent has to
    /// find that out.
    async fn admitted(&self, world: &World, job: Job) -> Result<Job, VocabError> {
        if job.state != JobState::Open {
            return Ok(job);
        }
        if let Err(why) = is_declared(world, &job.realm) {
            return Ok(failed(&job, &why));
        }
        if job.wants == Wants::Answer {
            return Ok(job);
        }
        let why = match self.policy(world, &job.realm).await? {
            None => format!(
                "Nothing can be merged in realm {:?}: there is no policy that an owner of it has \
                 signed. An owner has to publish one.",
                job.realm
            ),
            Some(policy) => match takes_tickets(&policy) {
                Ok(()) => return Ok(job),
                Err(why) => unfit(&job.realm, &why),
            },
        };
        Ok(failed(&job, &why))
    }

    /// Adds a job to a step that was not there before, with its first task if it is open.
    /// Returns the key of that, too.
    fn out_new(
        &self,
        step: Step,
        scene: &Scene<'_>,
        job: &Job,
    ) -> Result<(Step, Option<String>), VocabError> {
        let step = step.out_kind(&self.config.space, job)?;
        if job.state != JobState::Open {
            return Ok((step, None));
        }
        let task = scene.task(job, FIRST_ROUND, &[], Vec::new());
        Ok((self.out_task(step, &task)?, Some(task.key())))
    }

    /// Adds a task to a step, without its dedup key: what somebody else had put up under that
    /// would be taken for the task, and the job would have none.
    fn out_task(&self, step: Step, task: &Task) -> Result<Step, VocabError> {
        Ok(step.out_with(task.to_tuple(&self.config.space)?, OutOpts::new()))
    }

    /// Replaces a job as part of a step.
    async fn turn(
        &self,
        step: Step,
        job: &Typed<Job>,
        new: &Job,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        if self.step(&step.replace(job, new)?).await?.is_some() {
            tick.jobs.push((new.key(), new.state));
        }
        Ok(true)
    }

    /// Rule 3.
    async fn take_report(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        report: &Typed<Report>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let verifier = &desk.world.verifier;
        let Some(task) = answered_task(&self.space, verifier, report).await? else {
            // If the task is gone nevertheless, the next pass puts it out again.
            if self.step(&Step::new().take(report.this())).await?.is_some() {
                tick.discarded.push(report.task.clone());
            }
            return Ok(true);
        };
        let verdict = judge(desk, &self.config, job, report);
        if verdict.next.is_some() && desk.task(job).is_none() && desk.patch(job).is_some() {
            // One that nobody asked for. The next round goes out once it is decided on.
            return Ok(false);
        }
        let mut new_jobs = Vec::new();
        for new in verdict.new_jobs {
            new_jobs.push(self.admitted(desk.world, new).await?);
        }
        let new = &verdict.job;
        let scene = scene(desk, new, &new_jobs);

        let mut step = desk.unchanged().take(report.this()).replace(job, new)?;
        let mut tasks = Vec::new();
        // A merge actor that was quick may have put out the next round itself. And if there are no
        // tests for the code, the next pass has some written; if the realm is gone, it says so.
        let is_ready = !desk.is_busy(job)
            && !desk.lacks_tests(new)
            && is_declared(desk.world, &job.realm).is_ok();
        if let Some(next) = verdict.next.filter(|_| is_ready) {
            let mut news = vec![match report.outcome {
                ReportOutcome::TestsDoNotApply => why_new_tests(&next.why),
                _ => said(report.round, &next.why, &report.summary),
            }];
            let same_role = new.role == job.role;
            if !same_role {
                news.extend(self.last_tests(desk, job).await);
            }
            let former = if same_role { &*task.brief.context } else { &[] };
            let next = scene.task(new, next.round, former, news);
            step = self.out_task(desk.quiet(step, job), &next)?;
            tasks.push(next.key());
        }
        for new in &new_jobs {
            let (with, task) = self.out_new(step, &scene, new)?;
            step = with;
            tasks.extend(task);
        }
        if !verdict.follow_ups.is_empty() {
            step = step.absent(desk.newer_follow_up());
        }
        for follow_up in &verdict.follow_ups {
            step = step.out_kind(&self.config.space, follow_up)?;
        }
        if self.step(&step).await?.is_some() {
            let changed = std::iter::once(new).chain(&new_jobs);
            tick.jobs.extend(changed.map(|j| (j.key(), j.state)));
            tick.ticket_tasks.extend(tasks);
            let follow_ups = verdict.follow_ups.iter();
            tick.follow_ups.extend(follow_ups.map(|f| f.key()));
        }
        Ok(true)
    }

    /// The tests in force as a document, for whoever is to write others. They are not on the
    /// branch.
    async fn last_tests(&self, desk: &Desk<'_>, job: &Job) -> Option<ContextDoc> {
        let tests = desk.tests_in_force(job)?;
        let diff = match &self.blobs {
            Some(blobs) => blobs.get(&tests.diff).await.ok(),
            None => None,
        };
        let diff = match diff {
            Some(diff) => String::from_utf8_lossy(&diff).into_owned(),
            None => format!("(not at hand; it touches {})", tests.touched.join(", ")),
        };
        let agent = "the agent that wrote the tests before";
        Some(document(
            "last tests",
            format!(
                "The tests that there were for this job. The workspace does not contain them.\n\n{}",
                quote(agent, &diff)
            ),
        ))
    }

    /// Rule 4.
    async fn resume(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let last = self.last_task(desk, job, Some(job.role)).await?;
        let round = last.as_ref().map_or(FIRST_ROUND, |t| t.round);
        let said = said(
            round,
            "An agent could not go on before other jobs were done. They are now: see their results.",
            job.result.as_ref().map_or("", |r| &r.summary),
        );
        let attempt = Attempt {
            job: job.with_state(JobState::Open),
            round,
            former: last,
            news: vec![said],
        };
        self.open(desk, job, attempt, tick).await
    }

    /// The last task for a job that counts, of one role or of any, whatever has become of it.
    async fn last_task(
        &self,
        desk: &Desk<'_>,
        job: &Job,
        role: Option<TaskRole>,
    ) -> Result<Option<Typed<Task>>, VocabError> {
        let tasks = Task::template_in(&desk.world.space).realm(&job.realm);
        let tasks = tasks.contract(&job.ticket).target(&job.job);
        let tasks = match role {
            Some(role) => tasks.role(role),
            None => tasks,
        };
        let counts =
            |t: &Typed<Task>| t.role.is_for_ticket() && task_counts(&desk.world.verifier, t);
        // The ticket was there before its tasks, unless it had to be put back.
        let since = desk.ticket.envelope.rev;
        let last = last_out(&self.space, &tasks, since, counts).await?;
        match last {
            Some(last) => Ok(Some(last)),
            None => last_out(&self.space, &tasks, 0, counts).await,
        }
    }

    /// Replaces a job by one that is open and puts out the task for its role, or for its tests if
    /// it has none. If its realm takes no such work, the job has failed instead.
    async fn open(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        mut attempt: Attempt,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        if desk.lacks_tests(&attempt.job) {
            attempt = self.tests_anew(desk, attempt.job, NONE_COUNT).await;
        }
        let new = self.admitted(desk.world, attempt.job).await?;
        if new.state != JobState::Open {
            return self.turn(desk.unchanged(), job, &new, tick).await;
        }
        let former = attempt.former.as_ref();
        let former = former.map_or(&[][..], |t| &t.brief.context);
        let task = scene(desk, &new, &[]).task(&new, attempt.round, former, attempt.news);
        let step = desk.quiet(desk.unchanged(), job).replace(job, &new)?;
        if self.step(&self.out_task(step, &task)?).await?.is_some() {
            tick.jobs.push((new.key(), new.state));
            tick.ticket_tasks.push(task.key());
        }
        Ok(true)
    }

    /// Rule 2, and what is left of the others for a job that is open although nothing is under
    /// way for it.
    async fn next_task(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let Some(last) = self.last_task(desk, job, None).await? else {
            let first = Attempt::new(job.item.clone(), FIRST_ROUND);
            return self.open(desk, job, first, tick).await;
        };
        if desk.tests_in_force(job).is_some_and(|t| t.id() > last.id()) {
            return self.write_code(desk, job, tick).await;
        }
        let rejection = self.last_rejection(desk, job, &last).await?;
        // Whoever wrote that the ticket was withdrawn went by one that did not count.
        let rejection = rejection.filter(|r| r.reason != reason::TICKET_WITHDRAWN);
        if let Some(rejection) = rejection {
            return self.turned_down(desk, job, &rejection, tick).await;
        }
        let mut dead = desk.world.tasks.iter().filter(|t| t.envelope.dead);
        if dead.any(|t| t.id() == last.id()) {
            let why = self.why_given_up(desk, &last).await?;
            return self.give_up(desk, job, &why, tick).await;
        }
        if desk.lacks_tests(job) {
            let code = Attempt::new(job.item.clone(), last.round);
            return self.open(desk, job, code, tick).await;
        }
        if last.role != job.role {
            // The job went to another role while a task was out for this one, and nothing came of
            // that.
            let former = self.last_task(desk, job, Some(job.role)).await?;
            let round = former.as_ref().map_or(0, |t| t.round).saturating_add(1);
            let summary = job.result.as_ref().map_or("", |r| &r.summary);
            let attempt = Attempt {
                job: job.item.clone(),
                round,
                former,
                news: vec![said(last.round, "Nothing has come of it.", summary)],
            };
            return self.open(desk, job, attempt, tick).await;
        }
        self.put_out_again(desk, job, &last, tick).await
    }

    /// Puts out a task again that somebody took, or consumed without a report that counts.
    async fn put_out_again(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        last: &Typed<Task>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let key = last.key();
        // Those since the job last changed.
        let own =
            |t: &Typed<Task>| t.id() > job.id() && t.envelope.role == roles::FLOW && t.key() == key;
        let tasks = Task::template_in(&desk.world.space).realm(&job.realm);
        let tasks = tasks.contract(&job.ticket).target(&job.job);
        let since = job.envelope.rev.saturating_sub(1);
        if times_out(&self.space, &tasks, since, own).await? >= MAX_LOST {
            let by = taken_by(&self.space, last).await?;
            let why = format!(
                "The task {key} was taken out of the space {MAX_LOST} times without a report that \
                 counts, the last time by {}. Reports count if they come from an owner of realm \
                 {:?} or from somebody whose patches its policy accepts (patch_from).",
                by.as_deref().unwrap_or("nobody knows whom"),
                job.realm
            );
            return self.give_up(desk, job, &why, tick).await;
        }
        let step = desk.quiet(desk.unchanged(), job).read(job.this());
        if self.step(&self.out_task(step, last)?).await?.is_some() {
            tick.restored.push(key);
        }
        Ok(true)
    }

    /// Goes from the tests of a job to its code.
    async fn write_code(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let code = Job {
            role: TaskRole::Code,
            ..job.item.clone()
        };
        let former = self.last_task(desk, job, Some(TaskRole::Code)).await?;
        let round = match &former {
            None => FIRST_ROUND,
            // That it came to nothing was the fault of the tests there were.
            Some(last) if self.had_useless_tests(desk, job, last).await? => last.round,
            Some(last) => last.round.saturating_add(1),
        };
        let attempt = Attempt {
            former,
            ..Attempt::new(code, round)
        };
        self.open(desk, job, attempt, tick).await
    }

    /// Whether nothing came of the code of a task because the tests did not apply to the branch any
    /// more, by what the merge actor said or the worker.
    async fn had_useless_tests(
        &self,
        desk: &Desk<'_>,
        job: &Job,
        task: &Typed<Task>,
    ) -> Result<bool, VocabError> {
        let rejection = self.last_rejection(desk, job, task).await?;
        if let Some(rejection) = rejection {
            return Ok(rejection.reason == reason::TESTS_DO_NOT_APPLY);
        }
        let reports = Report::template_in(&desk.world.space).ticket(&job.ticket);
        let reports = reports.job(&job.job).realm(&job.realm).task(task.key());
        let any = |_: &Typed<Report>| true;
        let last = last_out(&self.space, &reports, task.envelope.rev, any).await?;
        let Some(last) = last.filter(|r| r.outcome == ReportOutcome::TestsDoNotApply) else {
            return Ok(false);
        };
        let answered = answered_task(&self.space, &desk.world.verifier, &last);
        Ok(answered.await?.is_some())
    }

    /// Ends the work on a job for which nothing is under way, until a person has looked at it.
    async fn give_up(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        why: &str,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let step = desk.quiet(desk.unchanged(), job);
        self.turn(step, job, &failed(job, why), tick).await
    }

    async fn why_given_up(
        &self,
        desk: &Desk<'_>,
        task: &Typed<Task>,
    ) -> Result<String, VocabError> {
        let mut returned = Returned::default();
        let (space, since) = (&desk.world.space, task.envelope.rev);
        returned
            .read::<Task>(&self.space, space, desk.id(), since)
            .await?;
        let last = returned.of(task.id()).map_or_else(String::new, |g| {
            format!(" The last was by {}: {}", g.by, g.reason)
        });
        Ok(format!(
            "The space has given up the task {}: every attempt at it failed or was never \
             finished.{last}",
            task.key()
        ))
    }

    /// What the merge actor said when it turned the patch for this task down, or the last of them.
    async fn last_rejection(
        &self,
        desk: &Desk<'_>,
        job: &Job,
        task: &Typed<Task>,
    ) -> Result<Option<Typed<Rejection>>, VocabError> {
        let all = Rejection::template_in(&desk.world.space).realm(&job.realm);
        let all = all.task(task.key()).meta(MetaKey::Id, after(task.id()));
        let mut all = scan_kind(&self.space, &all, usize::MAX).await?.items;
        all.retain(|r| written_by_merge_actor(&desk.world.verifier, &r.envelope, &r.realm));
        Ok(all.pop())
    }

    /// Goes on after a patch that was turned down without another round: the tests have to be
    /// written anew, or people have to look at it.
    async fn turned_down(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        rejection: &Rejection,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let (reason, detail) = (&rejection.reason, &rejection.detail);
        if *reason == reason::TESTS_DO_NOT_APPLY && job.wants == Wants::Code {
            let attempt = self.tests_anew(desk, job.item.clone(), detail).await;
            return self.open(desk, job, attempt, tick).await;
        }
        // This goes into the next brief, too.
        let detail = match reason::OF_STRANGERS.contains(&reason.as_str()) {
            true => "It did not come from somebody whose work the realm accepts for this task.",
            false => detail,
        };
        // The agent may have said itself what it lacks.
        let said = match job.result.as_ref().map(|r| r.summary.trim()) {
            None | Some("") => String::new(),
            Some(said) => format!("What the agent said: {}\n\n", cut(said, MAX_SAID)),
        };
        let why = format!(
            "The merge actor has turned the last patch down ({reason}), and there is no other \
             round.\n\n{said}{detail}"
        );
        self.give_up(desk, job, &why, tick).await
    }

    /// The attempt at tests in the place of those that are of no use for the code. As they did what
    /// they were to do when they were accepted, this uses no round. But it does not go on for ever:
    /// at last, the job has failed.
    async fn tests_anew(&self, desk: &Desk<'_>, job: Job, why: &str) -> Attempt {
        let round = desk.round_of_tests(&job).unwrap_or(FIRST_ROUND);
        if let Some(why) = had_enough_tests(desk, &job, why) {
            return Attempt::new(failed(&job, &why), round);
        }
        let mut news = vec![why_new_tests(why)];
        news.extend(self.last_tests(desk, &job).await);
        let role = TaskRole::Test;
        Attempt {
            news,
            ..Attempt::new(Job { role, ..job }, round)
        }
    }

    /// Rule 6: tells people about a failed job, and tries once more when one of them says so.
    async fn stuck(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let space = &desk.world.space;
        let problem = about(job);
        let same = Problem::template_in(space).key(&problem.key);
        let known = scan_kind(&self.space, &same, usize::MAX).await?.items;
        let by_owner = |p: &&Typed<Problem>| {
            let of = |realm| written_by_owner(&desk.world.verifier, &p.envelope, realm);
            of(&job.realm) || of(&desk.ticket.realm)
        };
        let mut closed = known.iter().filter(|p| p.state == IssueState::Closed);
        if let Some(closed) = closed.find(by_owner) {
            return self.try_again(desk, job, closed, tick).await;
        }
        let own = same.state(IssueState::Open);
        let own = own.meta(MetaKey::Role, roles::FLOW);
        let is_own =
            |p: &Typed<Problem>| p.state == IssueState::Open && p.envelope.role == roles::FLOW;
        if known.iter().any(is_own) {
            return Ok(false);
        }
        let step = Step::new().read(job.this()).absent(own.into());
        if self
            .step(&out_problem(step, space, &problem)?)
            .await?
            .is_some()
        {
            tick.problems.push(problem.key);
        }
        Ok(false)
    }

    /// Gives a failed job one more attempt, whichever limit it has reached.
    async fn try_again(
        &self,
        desk: &Desk<'_>,
        job: &Typed<Job>,
        closed: &Problem,
        tick: &mut Tick,
    ) -> Result<bool, VocabError> {
        let mut new = Job {
            state: JobState::Open,
            why: None,
            ..job.item.clone()
        };
        if desk.merge(job).is_some() || desk.is_busy(job) {
            // A patch may have been under way when it failed.
            let step = desk.unchanged();
            return self.turn(step, job, &new, tick).await;
        }
        let mut news = Vec::new();
        let last = self.last_task(desk, job, None).await?;
        let since = last.as_ref().map_or(0, |t| t.id());
        let tests = desk.tests_in_force(job);
        if tests.is_some_and(|t| t.id() > since) {
            new.role = TaskRole::Code;
        } else if new.role == TaskRole::Code {
            // Another attempt at the code would come to nothing for the same reason. However often
            // that was so, a person has said that it is worth another one.
            let useless = match &last {
                Some(last) => self.had_useless_tests(desk, job, last).await?,
                None => false,
            };
            if useless || tests.is_none() {
                new.role = TaskRole::Test;
                let why = "The document \"why the job had failed\" says why.";
                news.push(why_new_tests(why));
                news.extend(self.last_tests(desk, job).await);
            }
        }
        let last = self.last_task(desk, job, Some(new.role)).await?;
        // The last one: the merge actor goes by the same limit.
        let round = last.as_ref().map_or(0, |t| t.round.saturating_add(1));
        let round = round.max(self.config.max_rounds);
        if let Some(why) = &job.why {
            let who = "the rules and the agents that worked on it";
            news.push(document("why the job had failed", quote(who, why)));
        }
        // Agents have a say in the text of the problem, so what is new is told by the rest of it.
        let note = closed.text.strip_prefix(&about(job).text);
        if let Some(note) = note.and_then(|note| note.strip_prefix(CLOSED)) {
            let text = format!("Said by an owner when the job was opened again:\n\n{note}");
            news.push(document("what a person says", text));
        }
        let attempt = Attempt {
            job: new,
            round,
            former: last,
            news,
        };
        self.open(desk, job, attempt, tick).await
    }

    /// Rule 7.
    async fn finish(&self, desk: &Desk<'_>, tick: &mut Tick) -> Result<(), VocabError> {
        if desk.jobs.iter().any(|j| j.state != JobState::Done) {
            return Ok(());
        }
        let reports = Report::template_in(&desk.world.space).ticket(desk.id());
        let step = Step::new()
            .absent(desk.newer_job())
            .absent(reports.into())
            .replace(desk.ticket, &desk.ticket.with_state(TicketState::Done))?;
        if self.step(&step).await?.is_some() {
            tick.tickets.push((desk.id().to_owned(), TicketState::Done));
        }
        Ok(())
    }

    /// Rule 8. The tasks go once the jobs are no longer open, see [`Self::sweep`].
    async fn withdraw(&self, desk: &Desk<'_>, tick: &mut Tick) -> Result<(), VocabError> {
        for job in &desk.jobs {
            let new = match desk.merge(job) {
                _ if job.state == JobState::Done => continue,
                // The merge actor was faster, perhaps than an earlier pass.
                Some(merge) => merged(job, merge),
                None if job.state == JobState::Dropped => continue,
                None => job.with_state(JobState::Dropped),
            };
            let step = Step::new().read(desk.ticket.this());
            self.turn(step, job, &new, tick).await?;
        }
        for follow_up in desk.follow_ups() {
            if follow_up.state != FollowUpState::Wanted {
                continue;
            }
            let step = Step::new().read(desk.ticket.this()).take(follow_up.this());
            if self.step(&step).await?.is_some() {
                tick.withdrawn.push(follow_up.key());
            }
        }
        Ok(())
    }

    /// Closes what the rules and merge actors have raised about the jobs of a ticket for which
    /// nothing is to be done any more: it asks people for help that nobody needs. `same` makes sure
    /// of that, and `end` says why it is so.
    async fn close_problems(
        &self,
        world: &World,
        ticket: &str,
        same: &Step,
        end: &str,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        // Other problems are about more than the ticket, or pass by themselves.
        let raised = [
            (roles::FLOW, JOB_FAILED),
            (roles::MERGE_ACTOR, TESTS_FAIL_WITHOUT_PATCH),
        ];
        let raised = raised.map(|(by, slug)| (by, Problem::key_for(ticket, slug)));
        let open = world.problems.iter().filter(|p| {
            let mut raised = raised.iter();
            world.is_about_a_ticket(&p.key)
                && raised.any(|(by, key)| p.envelope.role == *by && p.key.starts_with(key))
        });
        for problem in open {
            let closed = Problem {
                state: IssueState::Closed,
                text: format!("{}{CLOSED}{end}", problem.text),
                ..problem.item.clone()
            };
            let step = same.clone().take(problem.this());
            let step = out_problem(step, &world.space, &closed)?;
            match self.step(&step).await {
                Ok(Some(_)) => tick.closed.push(closed.key),
                Ok(None) => {}
                // A hub that was set up before the rules had this permission. An owner can still
                // close it, and it keeps nobody from anything.
                Err(VocabError::Space(SpaceError::Denied { .. })) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

const FIRST_JOB: &str = "1";

/// Another task for a job.
struct Attempt {
    /// The job as it is with the task.
    job: Job,
    round: u32,
    /// The last task of the same role.
    former: Option<Typed<Task>>,
    /// Why there is another one, for the brief.
    news: Vec<ContextDoc>,
}

impl Attempt {
    fn new(job: Job, round: u32) -> Self {
        Attempt {
            job,
            round,
            former: None,
            news: Vec::new(),
        }
    }
}

/// The ticket once `new` has taken the place of the job with its number.
fn scene<'a>(desk: &'a Desk<'a>, new: &'a Job, more: &'a [Job]) -> Scene<'a> {
    let there = desk.jobs.iter().map(|j| &j.item);
    let there = there.map(|j| if j.job == new.job { new } else { j });
    Scene {
        desk,
        jobs: there.chain(more).collect(),
    }
}

fn why_new_tests(why: &str) -> ContextDoc {
    let text =
        "There were tests for this job already, and they had been accepted. But they are of \
                no use for the code as things are now, so they have to be written anew. That says \
                nothing against what they ask for.";
    let who = "the merge actor, a worker or the flow rules, with names from the repository";
    document(
        "why there are new tests",
        format!("{text}\n\n{}", quote(who, why)),
    )
}

/// Or why a job has failed for which nobody is there to work.
fn is_declared(world: &World, realm: &str) -> Result<(), String> {
    if world.realm(realm).is_some() {
        return Ok(());
    }
    Err(format!(
        "No owner declares realm {realm:?} any more, so nobody can work in it. If this is still to \
         be done, whoever owns the realm has to declare it again, with mas apply."
    ))
}

/// Why a job has failed whose realm takes no work for tickets.
fn unfit(realm: &str, why: &str) -> String {
    format!(
        "The policy of realm {realm:?} takes no work on tickets: {why}. An owner of the realm has \
         to publish another one."
    )
}

/// The problem that a job has failed. It is the same whenever it is made.
fn about(job: &Typed<Job>) -> Problem {
    Problem {
        key: Problem::job_failed(job),
        state: IssueState::Open,
        text: format!(
            "Job {} of ticket {}, in realm {:?}, has failed: {}\n\n{}\n\nSee to the cause. Then close \
             this problem, as owner of the realm or of the ticket's: mas problem retry does it, and \
             the job gets one more attempt. What you say with --note goes to the agent. To give the \
             ticket up, withdraw it.",
            job.job,
            job.ticket,
            job.realm,
            one_line(&job.title),
            job.why.as_deref().unwrap_or_default()
        ),
    }
}

/// Rule 5.
fn merged(job: &Job, merge: &MergeRecord) -> Job {
    let said = job.result.as_ref();
    Job {
        state: JobState::Done,
        why: None,
        result: Some(JobResult {
            summary: said.map_or_else(String::new, |r| r.summary.clone()),
            commit: Some(merge.candidate.clone()),
        }),
        ..job.clone()
    }
}
