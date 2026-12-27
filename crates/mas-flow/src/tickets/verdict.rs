//! What follows from a report (rule 3). Nothing here touches the space.

use std::collections::BTreeSet;

use mas_trust::TaskRole;
use mas_vocab::kinds::{
    FollowUp, FollowUpState, Found, Job, JobResult, JobState, Report, ReportOutcome, Wants,
};
use mas_vocab::{job_number, FIRST_ROUND};

use super::board::Desk;
use super::text::{cut, is_same_title, title};
use crate::rules::FlowConfig;

/// Most room for the description of a job or a follow-up, and for why a job has failed.
pub(super) const MAX_DESCRIPTION: usize = 64 << 10;
const MAX_WHY: usize = 16 << 10;
/// How often a job can go back to have its tests written anew because they ask for the wrong
/// thing.
const MAX_RETURNS: usize = 2;
/// How often the tests of a job are written, if only because those before were of no use for the
/// code, before a person has to look at it.
const MAX_TESTS: usize = 10;
/// Introduces what is left out of the follow-ups in the result of a job.
const UNFILED: &str =
    "\n\nFound as well, but beyond the limit of follow-ups, so there is no ticket \
                       for it:\n";

/// What becomes of a job by a report.
pub(super) struct Verdict {
    /// The job as it is from now on.
    pub job: Job,
    /// The task that it needs, unless what it needs is under way already.
    pub next: Option<Next>,
    /// Jobs that come with it.
    pub new_jobs: Vec<Job>,
    pub follow_ups: Vec<FollowUp>,
}

/// Another task for the job's role.
pub(super) struct Next {
    pub round: u32,
    /// Why there is one, for the brief.
    pub why: String,
}

/// Where the job itself goes.
enum Turn {
    /// The merge actor has the word.
    Patched,
    Done,
    /// It goes on after these jobs.
    Waits(Vec<String>),
    /// The round has led to nothing.
    Again(String),
    /// Back to the tests, in this round and for this reason.
    TestsAnew(u32, String),
    Fails(String),
}

/// The job, given up until a person has looked at it.
pub(super) fn failed(job: &Job, why: &str) -> Job {
    Job {
        state: JobState::Failed,
        why: Some(cut(why, MAX_WHY)),
        ..job.clone()
    }
}

/// Why a job is not to have its tests written once more because the last are of no use for the
/// code, if it was often enough. `why` says what was wrong with them.
pub(super) fn had_enough_tests(desk: &Desk<'_>, job: &Job, why: &str) -> Option<String> {
    let times = desk.times_tested(job);
    (times >= MAX_TESTS).then(|| {
        format!(
            "Tests for it were accepted {times} times, and in the end were of no use for the \
             code each time. The last time: {why}"
        )
    })
}

pub(super) fn judge(desk: &Desk<'_>, limits: &FlowConfig, job: &Job, report: &Report) -> Verdict {
    let found = Findings::sort(desk, limits, job, report);
    let result = match report.outcome {
        // These are not the words of an agent: none has begun.
        ReportOutcome::TestsDoNotApply => job.result.clone(),
        _ => Some(JobResult {
            summary: with_unfiled(job, &report.summary, &found.unfiled),
            commit: None,
        }),
    };
    let job = &Job {
        result,
        ..job.clone()
    };
    let turn = match found.impossible.is_empty() {
        true => turn(desk, job, report, &found),
        false => Turn::Fails(found.why_impossible(limits)),
    };
    let turn = match turn {
        Turn::Again(why) if report.round >= limits.max_rounds => {
            // Whoever is to help needs the agent's own words, above all if it has a question.
            let said = match report.summary.trim() {
                "" => String::new(),
                summary => format!(" What the agent said: {summary}"),
            };
            Turn::Fails(format!(
                "Round {}, its last, has led to nothing. {why}{said}",
                report.round
            ))
        }
        turn => turn,
    };
    let mut next = None;
    let job = match turn {
        Turn::Patched => job.clone(),
        Turn::Done => job.with_state(JobState::Done),
        Turn::Waits(needs) => Job {
            state: JobState::Waiting,
            needs,
            ..job.clone()
        },
        Turn::Again(why) => {
            let round = report.round.saturating_add(1);
            next = Some(Next { round, why });
            job.clone()
        }
        Turn::TestsAnew(round, why) => {
            next = Some(Next { round, why });
            Job {
                role: TaskRole::Test,
                ..job.clone()
            }
        }
        Turn::Fails(why) => failed(job, &why),
    };
    Verdict {
        job,
        next,
        new_jobs: found.new_jobs,
        follow_ups: found.follow_ups,
    }
}

fn turn(desk: &Desk<'_>, job: &Job, report: &Report, found: &Findings) -> Turn {
    let last_tests = desk.round_of_tests(job);
    match report.outcome {
        ReportOutcome::Blocked => blocked(desk, job, report, found),
        ReportOutcome::TestsWrong => {
            // Tests that were only written anew because those before were of no use have the round
            // of those.
            let rounds = desk.rounds_of_tests(job);
            if rounds.len() > MAX_RETURNS {
                return Turn::Fails(format!(
                    "The tests were written {} times, and still the agent that was to write the \
                     code says that they ask for the wrong thing: {}",
                    rounds.len(),
                    report.summary
                ));
            }
            let round = last_tests.map_or(FIRST_ROUND, |round| round.saturating_add(1));
            let why = "The agent that was to write the code says that the tests ask for the wrong \
                       thing. So they have to be written anew.";
            Turn::TestsAnew(round, why.into())
        }
        ReportOutcome::TestsDoNotApply => {
            if let Some(why) = had_enough_tests(desk, job, &report.summary) {
                return Turn::Fails(why);
            }
            // As they did what they were to do when they were accepted, this uses no round.
            Turn::TestsAnew(last_tests.unwrap_or(FIRST_ROUND), report.summary.clone())
        }
        ReportOutcome::Done if report.offers => Turn::Patched,
        ReportOutcome::Done => match report.role {
            TaskRole::Answer if report.summary.trim().is_empty() => {
                Turn::Again("The agent said that it was done, but gave no answer.".into())
            }
            TaskRole::Answer => Turn::Done,
            _ if others_did_it(desk, job) => Turn::Done,
            _ => Turn::Again("The agent said that it was done, but changed nothing.".into()),
        },
    }
}

/// Whether the jobs that this one has waited for can have done its work: something was merged for
/// one of them. Its tests failed when they were accepted, whichever role it has now, so if there
/// are any, that has to be since then.
fn others_did_it(desk: &Desk<'_>, job: &Job) -> bool {
    let since = desk.tests_in_force(job).map_or(0, |t| t.id());
    let needed = job.needs.iter().filter_map(|n| desk.job(n));
    let mut merges = needed.filter_map(|j| desk.merge(j));
    merges.any(|m| m.id() > since)
}

fn blocked(desk: &Desk<'_>, job: &Job, report: &Report, all: &Findings) -> Turn {
    let found = &all.needed;
    let says = report.summary.trim();
    if report.needs.is_empty() && report.found.is_empty() && !says.is_empty() {
        // It has a question. Other rounds would ask the same again, and somebody pays for each.
        return Turn::Fails(format!(
            "The agent cannot go on, and no other work would help it. What it says: {says}"
        ));
    }
    let named = report.needs.iter().chain(found);
    // It cannot be in its own way.
    let mut named: Vec<_> = named.filter(|n| **n != job.job).cloned().collect();
    named.retain(|n| desk.job(n).is_some() || found.contains(n));
    let waits_for = desk.undone(&named);
    if waits_for.is_empty() && !all.not_asked_for.is_empty() {
        return Turn::Fails(format!(
            "The agent cannot go on, and holds a change of code necessary, which this ticket does \
             not ask for, as it wants an answer:\n{}\n\nThat takes a ticket of its own. What the \
             agent said: {says}",
            all.not_asked_for.join("\n")
        ));
    }
    if waits_for.is_empty() {
        return Turn::Again(
            "The agent could not go on, and of the jobs that are still to be done for the ticket it \
             named none to wait for."
                .into(),
        );
    }
    if let Some(circle) = circle(desk, &job.job, &waits_for) {
        return Turn::Fails(format!(
            "Jobs of this ticket would wait for each other in a circle, so none of them could go \
             on: {}. What job {} said it needs: {}",
            circle.join(" waits for "),
            job.job,
            report.summary
        ));
    }
    let needs = job.needs.iter().cloned().chain(waits_for);
    let needs: BTreeSet<_> = needs.filter_map(|n| job_number(&n)).collect();
    Turn::Waits(needs.into_iter().map(|n| n.to_string()).collect())
}

/// The way from a job over those that it would wait for back to itself.
fn circle(desk: &Desk<'_>, job: &str, waits_for: &[String]) -> Option<Vec<String>> {
    let step = |way: &[String], next: String| [way, &[next]].concat();
    let start = [job.to_owned()];
    let mut ways: Vec<_> = waits_for.iter().map(|n| step(&start, n.clone())).collect();
    let mut seen = BTreeSet::new();
    while let Some(way) = ways.pop() {
        let at = way.last()?;
        if at == job {
            return Some(way);
        }
        let waiting = desk.job(at).filter(|j| j.state == JobState::Waiting);
        if let Some(waiting) = waiting.filter(|_| seen.insert(at.clone())) {
            let next = desk.undone(&waiting.needs).into_iter();
            ways.extend(next.map(|n| step(&way, n)));
        }
    }
    None
}

/// The summary, with what could not become a follow-up of this and of earlier reports on the job.
fn with_unfiled(job: &Job, summary: &str, unfiled: &[String]) -> String {
    let before = job.result.as_ref();
    let before = before.and_then(|r| r.summary.rsplit_once(UNFILED));
    let mut lines: Vec<_> = before.map_or(Vec::new(), |(_, lines)| lines.lines().collect());
    for line in unfiled {
        if !lines.contains(&line.as_str()) {
            lines.push(line);
        }
    }
    match lines.is_empty() {
        true => summary.to_owned(),
        false => format!("{summary}{UNFILED}{}", lines.join("\n")),
    }
}

/// Other work that a report names, sorted into what is to become of it.
struct Findings {
    new_jobs: Vec<Job>,
    /// Numbers of the jobs, new or not, that are what the ticket needs.
    needed: Vec<String>,
    follow_ups: Vec<FollowUp>,
    /// What would be follow-ups, a line each.
    unfiled: Vec<String>,
    /// Work on code that an agent holds necessary for a ticket that wants an answer, a line each.
    /// Nothing is merged for one, so it is a follow-up.
    not_asked_for: Vec<String>,
    /// Work that the ticket needs and that cannot become a job, a line each.
    impossible: Vec<String>,
    /// Other work that it needs, but for which there is no job for that reason, a line each.
    besides: Vec<String>,
    /// What there is to say about both, by their titles.
    descriptions: Vec<String>,
}

impl Findings {
    fn sort(desk: &Desk<'_>, limits: &FlowConfig, job: &Job, report: &Report) -> Self {
        let mut all = Findings {
            new_jobs: Vec::new(),
            needed: Vec::new(),
            follow_ups: Vec::new(),
            unfiled: Vec::new(),
            not_asked_for: Vec::new(),
            impossible: Vec::new(),
            besides: Vec::new(),
            descriptions: Vec::new(),
        };
        // What is needed first: that it is found once more is no reason for another ticket.
        let (needed, others): (Vec<_>, Vec<_>) = report.found.iter().partition(|f| f.needed);
        for found in needed.into_iter().chain(others) {
            let known = |realm: &str| desk.world.realm(realm).is_some();
            let named = found.realm.as_deref().unwrap_or(&job.realm);
            let is_asked_for = (desk.ticket.wants, found.wants) != (Wants::Answer, Wants::Code);
            if found.needed && !is_asked_for {
                let line = line(named, found.wants, &found.title);
                all.not_asked_for.push(line);
            }
            match (found.needed && is_asked_for, known(named)) {
                (true, true) => all.need(desk, limits, job, found, named),
                (true, false) => all.cannot(named, found, "the space does not know this realm"),
                (false, true) => all.follow_up(desk, limits, named, found, None),
                (false, false) => all.follow_up(desk, limits, &job.realm, found, Some(named)),
            }
        }
        if !all.impossible.is_empty() {
            // A person has to look at all of it first, and it is nowhere else.
            for job in std::mem::take(&mut all.new_jobs) {
                all.besides.push(line(&job.realm, job.wants, &job.title));
                all.describe(&job.title, &job.description);
            }
        }
        all
    }

    fn need(
        &mut self,
        desk: &Desk<'_>,
        limits: &FlowConfig,
        job: &Job,
        found: &Found,
        realm: &str,
    ) {
        let same = |j: &Job| {
            (&*j.realm, j.wants) == (realm, found.wants) && is_same_title(&j.title, &found.title)
        };
        let mut all = desk.jobs.iter().map(|j| &j.item).chain(&self.new_jobs);
        if let Some(there) = all.find(|j| same(j)) {
            self.needed.push(there.job.clone());
            return;
        }
        let so_far = desk.jobs.len() + self.new_jobs.len();
        let depth = job.depth.saturating_add(1);
        if so_far >= limits.max_jobs {
            let why = format!("a ticket can have {} jobs", limits.max_jobs);
            return self.cannot(realm, found, &why);
        }
        if depth > limits.max_depth {
            let why = format!(
                "{} jobs one by one have led here already, which is the limit",
                limits.max_depth
            );
            return self.cannot(realm, found, &why);
        }
        let last = desk.jobs.iter().filter_map(|j| job_number(&j.job)).max();
        let last = last.unwrap_or(0) as usize + self.new_jobs.len();
        let number = (last + 1).to_string();
        self.needed.push(number.clone());
        self.new_jobs.push(Job {
            ticket: job.ticket.clone(),
            job: number,
            realm: realm.to_owned(),
            state: JobState::Open,
            wants: found.wants,
            role: found.wants.first_role(),
            depth,
            title: title(&found.title, Report::MAX_TITLE_CHARS),
            description: cut(&found.description, MAX_DESCRIPTION),
            found_by: Some(job.job.clone()),
            needs: Vec::new(),
            result: None,
            why: None,
        });
    }

    /// Work that the ticket does without. `meant` is the realm it is for if nobody knows it.
    fn follow_up(
        &mut self,
        desk: &Desk<'_>,
        limits: &FlowConfig,
        realm: &str,
        found: &Found,
        meant: Option<&str>,
    ) {
        let same = |r: &str, t: &str| r == realm && is_same_title(t, &found.title);
        let there = desk.follow_ups().chain(desk.found_earlier());
        let mut there = there.map(|f| &f.item).chain(&self.follow_ups);
        let mut jobs = desk.jobs.iter().map(|j| &j.item).chain(&self.new_jobs);
        // What the ticket does anyway needs no other one.
        if there.any(|f| same(&f.realm, &f.title)) || jobs.any(|j| same(&j.realm, &j.title)) {
            return;
        }
        let so_far = desk.follow_ups().count() + self.follow_ups.len();
        if so_far >= limits.max_follow_ups {
            let realm = meant.unwrap_or(realm);
            return self.unfiled.push(line(realm, found.wants, &found.title));
        }
        let last = desk.follow_ups().map(|f| f.number).max().unwrap_or(0);
        let new = u32::try_from(self.follow_ups.len()).unwrap_or(u32::MAX);
        let mut body = cut(&found.description, MAX_DESCRIPTION);
        if let Some(meant) = meant {
            body.push_str(&format!(
                "\n\n(This was found for realm {meant:?}, which the space does not know.)"
            ));
        }
        self.follow_ups.push(FollowUp {
            ticket: desk.id().to_owned(),
            realm: realm.to_owned(),
            number: last.saturating_add(new).saturating_add(1),
            state: FollowUpState::Wanted,
            title: title(&found.title, Report::MAX_TITLE_CHARS),
            body: body.trim_start().to_owned(),
            url: None,
        });
    }

    fn cannot(&mut self, realm: &str, found: &Found, why: &str) {
        let line = line(realm, found.wants, &found.title);
        self.impossible.push(format!("{line} ({why})"));
        self.describe(&found.title, &found.description);
    }

    fn describe(&mut self, what: &str, description: &str) {
        let what = title(what, Report::MAX_TITLE_CHARS);
        self.descriptions
            .push(format!("{what}: {}", description.trim()));
    }

    /// The descriptions come last, as there may be no room for all of them.
    fn why_impossible(&self, limits: &FlowConfig) -> String {
        let besides = match self.besides.is_empty() {
            true => String::new(),
            false => format!("\nIt needs this as well:\n{}", self.besides.join("\n")),
        };
        format!(
            "The agent found work that the ticket needs and that cannot become a job of it (at \
             most {} jobs, {} levels):\n{}{besides}\n\nWhat it said about that:\n{}",
            limits.max_jobs,
            limits.max_depth,
            self.impossible.join("\n"),
            self.descriptions.join("\n")
        )
    }
}

/// One piece of work in one line, for people.
fn line(realm: &str, wants: Wants, what: &str) -> String {
    let question = match wants {
        Wants::Code => "",
        Wants::Answer => ", a question",
    };
    let title = title(what, Report::MAX_TITLE_CHARS);
    format!("- realm {realm:?}{question}: {title}")
}
