//! Where tickets stand, for people: what the command line and the bridge show.

use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use mas_core::{Constraint, EventKind, Space, Timestamp};
use mas_trust::{TaskRole, Verifier};
use mas_vocab::kinds::{
    FollowUp, FollowUpState, IssueState, Job, JobState, Patch, Problem, Rejection, Task, Ticket,
    TicketState, VerifyRequest, Wants,
};
use mas_vocab::{
    newest_policy, one_line, roles, scan_kind, ticket_counts, written_by_merge_actor, CommitId,
    Field, Kind, Returned, Typed, VocabError,
};
use serde::Serialize;

use super::board::{Board, Desk};
use super::text::{is_same_title, title};
use crate::world::World;

/// Events read at a time.
const EVENTS: usize = 100;
/// How much of a reason or a summary `Display` prints. All of it is in the fields.
const SHOWN: usize = 400;

/// The tickets of a space. `Display` prints them for operators, and [`Tickets::at`] says besides
/// how long things have been as they are.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tickets {
    /// Revision of the first read. Whatever is watched from here on misses nothing.
    pub rev: u64,
    /// By their ids. Only those that count, see [`mas_vocab::ticket_counts`].
    pub tickets: Vec<TicketStatus>,
    /// Whether a bridge to GitHub has written anything here, which then opens issues for the
    /// follow-ups. Without that there may be one all the same.
    pub has_bridge: bool,
}

/// A ticket with its jobs. Titles, texts and reasons are as people and agents have written them:
/// what shows them has to make them safe for where it does.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TicketStatus {
    /// Its id.
    pub ticket: String,
    /// How people call it, if that is not the id.
    pub shown: Option<String>,
    /// Where people read it.
    pub url: Option<String>,
    /// Realm it is about.
    pub realm: String,
    /// Where it stands.
    pub state: TicketState,
    /// What it is to lead to.
    pub wants: Wants,
    /// What it is about, in one line.
    pub title: String,
    /// Which act of approval has started it, and whose.
    pub approval: Option<String>,
    /// See `approval`.
    pub approved_by: Option<String>,
    /// Whether its realm is known. If not, nothing happens until an owner declares it.
    pub realm_is_known: bool,
    /// Whether it wants code and has not been started, as there is no policy that an owner of its
    /// realm has signed. Nothing happens until one publishes it.
    pub waits_for_policy: bool,
    /// Its jobs by their numbers. There are none until the rules have seen the ticket.
    pub jobs: Vec<JobStatus>,
    /// Work that was found with it and that it does not need, by its numbers.
    pub follow_ups: Vec<FollowUpStatus>,
}

/// A job of a ticket.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobStatus {
    /// Its number within the ticket.
    pub job: String,
    /// Realm to work in.
    pub realm: String,
    /// Where it stands.
    pub state: JobState,
    /// What it is to lead to.
    pub wants: Wants,
    /// Role of its present task, or of its last.
    pub role: TaskRole,
    /// What it is about, in one line.
    pub title: String,
    /// The job whose agent found that it is needed.
    pub found_by: Option<String>,
    /// The jobs that it still waits for, if it is `waiting`.
    pub waits_for: Vec<String>,
    /// What is under way for it. `None` if the job is not open, or the rules are about to go on.
    pub activity: Option<Activity>,
    /// Who has to do something before an open job gets on. `None` while somebody is at it.
    pub awaits: Option<Awaits>,
    /// What went wrong last with the work that is under way: why a task was given back or a patch
    /// turned down.
    pub last_failure: Option<String>,
    /// What the last agent said about it. If it is `done`, this is its result.
    pub summary: Option<String>,
    /// The commit that was merged.
    pub commit: Option<CommitId>,
    /// Why it has failed, if it has.
    pub why: Option<String>,
    /// Key of the open problem about that. A failed job gets another attempt when an owner of its
    /// realm or of the ticket's closes it, for example by `mas problem retry`.
    pub problem: Option<String>,
}

/// What is under way for a job.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    /// Nobody has taken its task yet, or somebody has given it back.
    Unclaimed {
        /// Key of the task.
        task: String,
        /// Which attempt.
        round: u32,
        /// Since when, by the hub's clock.
        since: Timestamp,
    },
    /// An agent works on it.
    Working {
        /// Key of the task.
        task: String,
        /// Which attempt.
        round: u32,
        /// Name of the principal that has the task.
        by: String,
        /// Since when, by the hub's clock.
        since: Timestamp,
    },
    /// A patch is to be tested and merged.
    Judged {
        /// Id of the patch.
        patch: u64,
        /// Which attempt.
        round: u32,
        /// Person whose agent wrote it.
        author: String,
        /// The merge actor that has it, if one has.
        by: Option<String>,
        /// Since when that is so, by the hub's clock.
        since: Timestamp,
    },
}

/// Who has to do something before a job gets on. Which processes run is not in the space: a worker,
/// a runner or a merge actor shows itself there only by what it holds.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Awaits {
    /// The flow rules: to put out a task, or to say what follows from a report.
    Flow,
    /// A worker: to take the task.
    Worker,
    /// The merge actor of the realm: to take the patch, or to say that it is merged.
    MergeActor,
    /// A runner: to take one of the test runs that the merge actor has asked for.
    Runner,
    /// A person: to see to the open problem with this key, that the merge actor has raised.
    Person(String),
}

/// Work that a ticket does without.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FollowUpStatus {
    /// Its number within the ticket.
    pub number: u32,
    /// Realm it is for.
    pub realm: String,
    /// Whether the bridge has opened an issue for it.
    pub state: FollowUpState,
    /// What it is about, in one line.
    pub title: String,
    /// All that the agent has said about it.
    pub body: String,
    /// Where the issue is.
    pub url: Option<String>,
    /// The ticket that somebody has made of it: a newer one for the same realm with the same
    /// title.
    pub taken_up: Option<String>,
}

/// All tickets of the named space, or the one with this id if it is there. Only reads. Signatures
/// are checked by `verifier`, or by the newest trust policy in the space if its root signed a
/// newer one.
pub async fn tickets(
    space: &(impl Space + ?Sized),
    verifier: &Verifier,
    space_name: &str,
    ticket: Option<&str>,
) -> Result<Tickets, VocabError> {
    let verifier = Mutex::new(verifier.clone());
    let world = World::read(space, space_name, ticket, &verifier).await?;
    let board = Board::read(space, &world, ticket).await?;
    // All of them, as another one may have taken up what was found with this.
    let all = scan_kind(space, &Ticket::template_in(space_name), usize::MAX).await?;
    let mut all = all.items;
    all.retain(|t| ticket_counts(&world.verifier, t));
    let mut tickets = Vec::new();
    for desk in board.desks(&world) {
        tickets.push(ticket_status(space, &desk, &all).await?);
    }
    let follow_ups = tickets.iter().flat_map(|t: &TicketStatus| &t.follow_ups);
    let is_filed = follow_ups
        .into_iter()
        .any(|f| f.state == FollowUpState::Filed);
    Ok(Tickets {
        rev: world.rev,
        has_bridge: is_filed || all.iter().any(|t| t.approval.is_some()),
        tickets,
    })
}

async fn ticket_status(
    space: &(impl Space + ?Sized),
    desk: &Desk<'_>,
    all: &[Typed<Ticket>],
) -> Result<TicketStatus, VocabError> {
    let ticket = &desk.ticket.item;
    let mut jobs = Vec::new();
    for job in &desk.jobs {
        jobs.push(job_status(space, desk, job).await?);
    }
    let follow_ups = desk.follow_ups().map(|f| FollowUpStatus {
        number: f.number,
        realm: f.realm.clone(),
        state: f.state,
        title: f.title.clone(),
        body: f.body.clone(),
        url: f.url.clone(),
        taken_up: taken_up(f, all).map(|t| t.ticket.clone()),
    });
    let realm_is_known = desk.world.realm(&ticket.realm).is_some();
    let is_new = ticket.state == TicketState::Open && jobs.is_empty();
    let waits_for_policy = is_new && realm_is_known && ticket.wants == Wants::Code && {
        let (name, verifier) = (&desk.world.space, &desk.world.verifier);
        let policy = newest_policy(space, name, verifier, &ticket.realm).await?;
        policy.is_none()
    };
    Ok(TicketStatus {
        ticket: ticket.ticket.clone(),
        shown: ticket.shown.clone(),
        url: ticket.url.clone(),
        realm: ticket.realm.clone(),
        state: ticket.state,
        wants: ticket.wants,
        title: ticket.title.clone(),
        approval: ticket.approval.clone(),
        approved_by: ticket.approved_by.clone(),
        realm_is_known,
        waits_for_policy,
        jobs,
        follow_ups: follow_ups.collect(),
    })
}

/// The first ticket that somebody has made of a follow-up by hand.
fn taken_up<'a>(found: &Typed<FollowUp>, all: &'a [Typed<Ticket>]) -> Option<&'a Typed<Ticket>> {
    let newer = all.iter().filter(|t| t.id() > found.id());
    let mut others = newer.filter(|t| t.ticket != found.ticket && t.realm == found.realm);
    others.find(|t| is_same_title(&t.title, &found.title))
}

async fn job_status(
    space: &(impl Space + ?Sized),
    desk: &Desk<'_>,
    job: &Typed<Job>,
) -> Result<JobStatus, VocabError> {
    let is_open = job.state == JobState::Open;
    let (task, patch) = match is_open {
        true => (desk.task(job), desk.patch(job)),
        false => (None, None),
    };
    let mut activity = None;
    if let Some(patch) = patch {
        activity = Some(Activity::Judged {
            patch: patch.id(),
            round: patch.round,
            author: patch.author.clone(),
            by: patch.envelope.lease.as_ref().map(|l| l.holder.clone()),
            since: last_turn(space, patch).await?,
        });
    }
    if let Some(task) = task {
        let (task_key, round) = (task.key(), task.round);
        let since = last_turn(space, task).await?;
        activity = Some(match &task.envelope.lease {
            Some(lease) => Activity::Working {
                task: task_key,
                round,
                by: lease.holder.clone(),
                since,
            },
            None => Activity::Unclaimed {
                task: task_key,
                round,
                since,
            },
        });
    }
    let awaits = match (&activity, patch) {
        _ if !is_open => None,
        (Some(Activity::Unclaimed { .. }), _) => Some(Awaits::Worker),
        (Some(Activity::Working { .. }), _) => None,
        (_, Some(patch)) => about_patch(space, desk, patch).await?,
        // It has pushed something and not recorded it yet.
        (_, None) if desk.is_busy(job) => Some(Awaits::MergeActor),
        (_, None) => Some(Awaits::Flow),
    };
    let waits_for = match job.state {
        JobState::Waiting => desk.undone(&job.needs),
        _ => Vec::new(),
    };
    let problem = Problem::job_failed(job);
    let is_known =
        desk.world.problems.iter().any(|p| {
            p.key == problem && p.state == IssueState::Open && p.envelope.role == roles::FLOW
        });
    let result = job.result.as_ref();
    Ok(JobStatus {
        job: job.job.clone(),
        realm: job.realm.clone(),
        state: job.state,
        wants: job.wants,
        role: job.role,
        title: job.title.clone(),
        found_by: job.found_by.clone(),
        waits_for,
        activity,
        awaits,
        last_failure: match is_open {
            true => last_failure(space, desk, job, task, patch).await?,
            false => None,
        },
        summary: result.map(|r| r.summary.clone()),
        commit: result.and_then(|r| r.commit.clone()),
        why: job.why.clone(),
        problem: is_known.then_some(problem),
    })
}

/// Since when a task or patch is free, or else has its present holder. The lease only says until
/// when.
async fn last_turn<T: Kind>(
    space: &(impl Space + ?Sized),
    tuple: &Typed<T>,
) -> Result<Timestamp, VocabError> {
    let mut last = tuple.envelope.created_at;
    let (this, mut since) = (tuple.this(), tuple.envelope.rev);
    loop {
        let batch = space.events(&this, since, EVENTS, Duration::ZERO).await?;
        if batch.events.is_empty() {
            return Ok(last);
        }
        since = batch.next_rev;
        let mut turns = batch.events.iter();
        if let Some(turn) = turns.rfind(|e| e.kind != EventKind::Dead) {
            last = turn.at;
        }
    }
}

/// What an undecided patch waits for.
async fn about_patch(
    space: &(impl Space + ?Sized),
    desk: &Desk<'_>,
    patch: &Typed<Patch>,
) -> Result<Option<Awaits>, VocabError> {
    // As long as it is open, the merge actor takes the patch now and then and gives it back.
    let about = format!("{}/", patch.contract);
    let mut problems = desk.world.problems.iter();
    let problem = problems.find(|p| {
        p.key.starts_with(&about)
            && written_by_merge_actor(&desk.world.verifier, &p.envelope, &patch.realm)
    });
    if let Some(problem) = problem {
        return Ok(Some(Awaits::Person(problem.key.clone())));
    }
    if patch.envelope.lease.is_none() {
        return Ok(Some(Awaits::MergeActor));
    }
    let asked = VerifyRequest::template_in(&desk.world.space).realm(&patch.realm);
    let asked = asked.contract(&patch.contract).target(&patch.target);
    let asked = scan_kind(space, &asked.role(patch.role), usize::MAX).await?;
    let mut runs = asked.items.iter().peekable();
    let nobody_runs = runs.peek().is_some() && runs.all(|r| r.envelope.lease.is_none());
    Ok(nobody_runs.then_some(Awaits::Runner))
}

/// What went wrong last with the present task or patch, or in the round before.
async fn last_failure(
    space: &(impl Space + ?Sized),
    desk: &Desk<'_>,
    job: &Typed<Job>,
    task: Option<&Typed<Task>>,
    patch: Option<&Typed<Patch>>,
) -> Result<Option<String>, VocabError> {
    let given_back = match (task, patch) {
        (Some(task), _) => given_back(space, task, desk.id()).await?,
        (None, Some(patch)) => given_back(space, patch, desk.id()).await?,
        (None, None) => None,
    };
    if given_back.is_some() {
        return Ok(given_back);
    }
    let role = job.role.to_value().unwrap_or_else(|_| "".into());
    let role = role.as_str().unwrap_or_default();
    let tasks = format!("{}/{role}/{}/{}/", job.realm, job.ticket, job.job);
    let rejections = Rejection::template_in(&desk.world.space).realm(&job.realm);
    let rejections = rejections.task(Constraint::Prefix(tasks));
    let rejections = scan_kind(space, &rejections, usize::MAX).await?.items;
    let mut rejections = rejections.into_iter().rev();
    let last =
        rejections.find(|r| written_by_merge_actor(&desk.world.verifier, &r.envelope, &r.realm));
    Ok(last.map(|r| format!("{}: {}", r.reason, r.detail)))
}

async fn given_back<T: Kind>(
    space: &(impl Space + ?Sized),
    tuple: &Typed<T>,
    ticket: &str,
) -> Result<Option<String>, VocabError> {
    let mut returned = Returned::default();
    let since = tuple.envelope.rev;
    returned
        .read::<T>(space, &tuple.space, ticket, since)
        .await?;
    Ok(returned.of(tuple.id()).map(|g| g.to_string()))
}

impl TicketStatus {
    /// How people call it.
    pub fn name(&self) -> &str {
        self.shown.as_deref().unwrap_or(&self.ticket)
    }

    /// `now` is for how long things have been as they are; without it, that is left out.
    pub(crate) fn lines(&self, now: Option<Timestamp>) -> Vec<String> {
        let mut lines = vec![format!(
            "ticket {}, realm {}, {}: {}",
            self.ticket, self.realm, self.state, self.title
        )];
        if let Some(shown) = &self.shown {
            let url = self.url.as_deref().unwrap_or("no address");
            lines.push(format!("  is {shown}, {url}"));
        }
        if !self.realm_is_known {
            let realm = &self.realm;
            lines.push(format!(
                "  nothing happens: no owner has declared a realm {realm}"
            ));
        }
        if self.waits_for_policy {
            let realm = &self.realm;
            lines.push(format!(
                "  nothing happens: no owner of realm {realm} has published a policy"
            ));
        }
        let is_new = self.state == TicketState::Open && self.jobs.is_empty();
        if is_new && self.realm_is_known && !self.waits_for_policy {
            lines.push("  no job yet, waits for the flow rules (mas run flow)".into());
        }
        for job in &self.jobs {
            job.add_lines(&self.ticket, now, &mut lines);
        }
        for f in &self.follow_ups {
            let state = match (f.state, &f.taken_up, &f.url) {
                (FollowUpState::Filed, _, Some(url)) => format!("filed {url}"),
                (FollowUpState::Filed, _, None) => "filed".into(),
                (FollowUpState::Wanted, Some(ticket), _) => format!("taken up as ticket {ticket}"),
                (FollowUpState::Wanted, None, _) => "not taken up".into(),
            };
            let (number, realm, title) = (f.number, &f.realm, &f.title);
            lines.push(format!(
                "  follow-up {number}, realm {realm}, {state}: {title}"
            ));
        }
        lines
    }

    /// The follow-ups that nobody has made a ticket or an issue of. None if the ticket was
    /// withdrawn.
    pub fn not_taken_up(&self) -> impl Iterator<Item = &FollowUpStatus> {
        let counts = self.state != TicketState::Withdrawn;
        let all = self.follow_ups.iter().filter(move |_| counts);
        all.filter(|f| f.state == FollowUpState::Wanted && f.taken_up.is_none())
    }
}

impl JobStatus {
    /// `ticket` is the id of its ticket.
    fn add_lines(&self, ticket: &str, now: Option<Timestamp>, lines: &mut Vec<String>) {
        let mut line = format!("  job {}, realm {}, {}", self.job, self.realm, self.state);
        if !self.waits_for.is_empty() {
            line.push_str(&format!(" for job {}", self.waits_for.join(", ")));
        }
        if let Some(commit) = &self.commit {
            let commit = commit.as_str();
            line.push_str(&format!(
                ", merged as {}",
                commit.get(..10).unwrap_or(commit)
            ));
        }
        lines.push(format!("{line}: {}", self.title));
        if let Some(activity) = &self.activity {
            let age = now.map(|now| lasted(now.since(activity.since())));
            let age = age.map_or_else(String::new, |age| format!(", for {age}"));
            lines.push(format!("    {}: {activity}{age}", role(self.role)));
        }
        if let Some(awaits) = &self.awaits {
            // More to the right if it is about the line before.
            let indent = self.activity.as_ref().map_or("    ", |_| "      ");
            let who = awaits.who(ticket, &self.realm);
            lines.push(format!("{indent}waits for {who}"));
        }
        if let Some(failure) = &self.last_failure {
            lines.push(format!("    last failure: {}", brief(failure, ticket)));
        }
        if let Some(why) = &self.why {
            lines.push(format!("    why: {}", brief(why, ticket)));
        }
        if let Some(problem) = &self.problem {
            lines.push(format!("    open problem {problem}"));
            lines.push(format!(
                "    to go on, see to the cause, and then: mas problem retry {} (with --note TEXT \
                 for the next agent)",
                shell_word(problem)
            ));
        }
        if let Some(summary) = self.summary.as_ref().filter(|s| !s.trim().is_empty()) {
            lines.push(format!("    last said: {}", brief(summary, ticket)));
        }
    }
}

impl Awaits {
    /// For a sentence that begins with "waits for".
    fn who(&self, ticket: &str, realm: &str) -> String {
        match self {
            Awaits::Flow => "the flow rules (mas run flow)".into(),
            Awaits::Worker => format!(
                "a worker (mas run worker) of somebody who may work in {realm} (patch_from in its \
                 policy)"
            ),
            Awaits::MergeActor => format!("the merge actor of {realm} (mas run merge)"),
            Awaits::Runner => "a runner (mas run runner), as none has its tests".into(),
            Awaits::Person(problem) => format!(
                "a person: open problem {problem}, see mas problem list --ticket {}",
                shell_word(ticket)
            ),
        }
    }
}

/// A text in one line. If it is too long for that, it says where all of it is.
fn brief(text: &str, ticket: &str) -> String {
    let all = title(text, usize::MAX);
    if all.chars().count() <= SHOWN {
        return all;
    }
    let ticket = shell_word(ticket);
    format!(
        "{} (all of it: mas ticket show {ticket} --json)",
        title(&all, SHOWN)
    )
}

/// Somebody else's text as one word of a command that people copy into their shell.
pub fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._/:#+@-".contains(c);
    match !text.is_empty() && !text.starts_with('#') && text.chars().all(plain) {
        true => text.to_owned(),
        false => format!("'{}'", text.replace('\'', "'\\''")),
    }
}

/// The word for a role, as it stands in tuples.
fn role(role: TaskRole) -> String {
    role.to_value().map_or_else(|e| e, |v| v.to_string())
}

impl fmt::Display for Activity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Activity::Unclaimed { round, .. } => {
                write!(f, "round {round}, nobody has the task")
            }
            Activity::Working { round, by, .. } => write!(f, "round {round}, {by} works on it"),
            Activity::Judged {
                patch,
                round,
                author,
                by,
                ..
            } => match by {
                Some(by) => write!(f, "round {round}, {by} judges patch #{patch} by {author}"),
                None => write!(
                    f,
                    "round {round}, no merge actor has patch #{patch} by {author}"
                ),
            },
        }
    }
}

impl Activity {
    /// Since when it has been so, by the hub's clock.
    pub fn since(&self) -> Timestamp {
        match self {
            Activity::Unclaimed { since, .. }
            | Activity::Working { since, .. }
            | Activity::Judged { since, .. } => *since,
        }
    }
}

/// How long something has taken, in the words of people.
pub(crate) fn lasted(time: Duration) -> String {
    let minutes = time.as_secs() / 60;
    match (minutes / (24 * 60), minutes / 60, minutes % 60) {
        (0, 0, 0) => "less than a minute".into(),
        (0, 0, minutes) => format!("{minutes} min"),
        (0, hours, minutes) => format!("{hours} h {minutes} min"),
        (1, hours, _) => format!("1 day {} h", hours % 24),
        (days, ..) => format!("{days} days"),
    }
}

/// Lines for people. Anybody can choose most of the names and texts in them, people outside of the
/// space as well as agents, so none may break its line.
pub(crate) struct Lines(pub Vec<String>);

impl fmt::Display for Lines {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for line in &self.0 {
            writeln!(f, "{}", one_line(line))?;
        }
        Ok(())
    }
}

impl Tickets {
    /// The same as `Display`, and for how long each task has been free or somebody has had it, and
    /// the same for each patch and its merge actor. `now` is by the hub's clock, or one that is
    /// close.
    pub fn at(&self, now: Timestamp) -> impl fmt::Display {
        self.lines(Some(now))
    }

    /// What agents found that these tickets do without and that nobody has taken up, each with its
    /// ticket. See [`TicketStatus::not_taken_up`].
    pub fn not_taken_up(&self) -> impl Iterator<Item = (&TicketStatus, &FollowUpStatus)> {
        let all = self.tickets.iter();
        all.flat_map(|t| t.not_taken_up().map(move |f| (t, f)))
    }

    fn lines(&self, now: Option<Timestamp>) -> Lines {
        Lines(self.tickets.iter().flat_map(|t| t.lines(now)).collect())
    }
}

impl fmt::Display for Tickets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.lines(None).fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_told_as_people_do() {
        let minutes = |n: u64| lasted(Duration::from_secs(n * 60 + 59));
        assert_eq!(minutes(0), "less than a minute");
        assert_eq!(minutes(1), "1 min");
        assert_eq!(minutes(59), "59 min");
        assert_eq!(minutes(60), "1 h 0 min");
        assert_eq!(minutes(23 * 60 + 5), "23 h 5 min");
        assert_eq!(minutes(24 * 60 + 61), "1 day 1 h");
        assert_eq!(minutes(48 * 60 + 90), "2 days");
    }

    #[test]
    fn a_name_cannot_add_anything_to_a_command() {
        assert_eq!(
            shell_word("acme.shop.1+2/failed:1#7"),
            "acme.shop.1+2/failed:1#7"
        );
        for nasty in ["a; b/failed:1#7", "$(a)/x", "a b", "`a`", "~a", "#a", ""] {
            assert_eq!(shell_word(nasty), format!("'{nasty}'"));
        }
        assert_eq!(shell_word("a'; b"), "'a'\\''; b'");
    }
}
