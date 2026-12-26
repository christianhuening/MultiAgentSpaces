//! More moves of an owner: withdrawing a delegation, and getting on after a problem.

use std::collections::BTreeSet;
use std::time::Duration;

use mas_core::{Commit, Constraint, EventKind, MetaKey, Space, Step, Stored, Template};
use mas_trust::{Role, TaskRole, TrustPolicy, TrustedKey, Verifier};
use mas_vocab::kinds::{
    ContextDoc, Delegation, IssueState, Job, JobState, Obligation, ObligationState, Problem,
    Question, Realm, Task, Ticket,
};
use mas_vocab::{
    in_charge, is_passing, job_counts, realm_by_owner, roles, scan_kind, scan_pages, ticket_counts,
    Kind, StepExt, Typed, EXHAUSTED, JOB_FAILED,
};
use serde::Serialize;

use crate::participant::Participant;
use crate::setup::Identity;
use crate::{Error, Result};

const NOW: Duration = Duration::ZERO;
/// Tuples read in one go.
const PAGE: usize = 1_000;
/// How the slug of a problem begins that says that a task's runs are used up. That its rounds are
/// is [`EXHAUSTED`].
const GIVEN_UP: &str = "given-up:";

/// The keys of owners in a trust policy that are not revoked.
fn owners(trust: &TrustPolicy) -> impl Iterator<Item = &TrustedKey> {
    let owners = trust.keys.iter().filter(|k| k.role == Role::Owner);
    owners.filter(|k| !trust.revoked.iter().any(|r| r.key_id == k.key_id))
}

/// Fails unless the trust policy in the space lets the caller's key speak for the realm. What
/// somebody else signs or writes would count for nothing.
pub(crate) async fn speaks_for(p: &Participant, realm: &str) -> Result<Verifier> {
    let verifier = p.require_verifier().await?;
    if let (Some(person), true) = (&p.profile.person, p.profile.key.is_some()) {
        let id = p.key()?.key_id();
        let has = |k: &TrustedKey| k.realms.iter().any(|r| r == realm);
        let counts = |k: &TrustedKey| k.key_id == id && k.subject == *person && has(k);
        if owners(verifier.trust_policy()).any(counts) {
            return Ok(verifier);
        }
    }
    Err(may_not_speak(p, verifier.trust_policy(), realm).await?)
}

/// Why the caller does not speak for a realm, and what to do.
async fn may_not_speak(p: &Participant, trust: &TrustPolicy, realm: &str) -> Result<Error> {
    let (principal, person) = (&p.profile.principal, p.profile.person.as_deref());
    let has = |k: &&TrustedKey| k.realms.iter().any(|r| r == realm);
    if !trust.keys.iter().any(|k| has(&k)) {
        let own = owners(trust).filter(|k| Some(k.subject.as_str()) == person);
        let own: BTreeSet<&str> = own.flat_map(|k| &k.realms).map(String::as_str).collect();
        let all = owners(trust).flat_map(|k| &k.realms).map(String::as_str);
        let (what, realms) = match own.is_empty() {
            true => ("There are", all.collect()),
            false => ("Yours", own),
        };
        let realms: Vec<_> = realms.into_iter().collect();
        return Ok(Error::new(format!(
            "there is no realm {realm}. {what}: {}. If it is new in the manifest, mas reissue and \
             then mas apply make it known",
            realms.join(", ")
        )));
    }
    let Some(owner) = owners(trust).find(has).map(|k| k.subject.as_str()) else {
        return Ok(Error::new(format!(
            "by trust policy version {} no key counts any more for the owner of realm {realm}. mas \
             reissue makes a new one",
            trust.version
        )));
    };
    let is_owner = p.confirm().await?.principal.role == roles::OWNER;
    let profile = Identity::Owner(owner.to_owned()).profile_file();
    Ok(Error::new(if person != Some(owner) || !is_owner {
        format!(
            "realm {realm} belongs to {owner}, and this takes the profile of the owner, not that \
             of {principal}. mas init has put it at {}",
            profile.display()
        )
    } else {
        format!(
            "trust policy version {} does not accept the key of {principal} for realm {realm}. It \
             may have been replaced or revoked: use the profile and the key that mas reissue has \
             made last",
            trust.version
        )
    }))
}

/// A realm of the caller, who is accepted as its owner.
pub(crate) struct OwnRealm {
    pub(crate) verifier: Verifier,
    pub(crate) realm: Typed<Realm>,
}

impl OwnRealm {
    /// Fails unless the caller [`speaks_for`] the realm and the realm is there.
    pub(crate) async fn enter(p: &Participant, realm: &str) -> Result<Self> {
        let verifier = speaks_for(p, realm).await?;
        let template = Realm::template_in(&p.profile.space).realm(realm);
        let found = scan_pages(p.space(), &template, PAGE).await?.items;
        let found = realm_by_owner(&verifier, &found, realm).cloned();
        let realm = found.ok_or_else(|| {
            Error::new(format!(
                "realm {realm} is not in the space; publish it with mas apply"
            ))
        })?;
        Ok(OwnRealm { verifier, realm })
    }
}

/// Takes back the permission for `grantee` to offer patches to `realm` for a contract.
/// Patches that are not merged yet are refused from then on. `false` if there is none.
pub async fn undelegate(
    p: &Participant,
    realm: &str,
    grantee: &str,
    contract: &str,
) -> Result<bool> {
    OwnRealm::enter(p, realm).await?;
    let template = Delegation::template_in(&p.profile.space)
        .realm(realm)
        .grantee(grantee)
        .contract(contract);
    let found = scan_pages(p.space(), &template, PAGE).await?.items;
    let mut taken = false;
    for old in &found {
        let step = Step::new().take(old.this());
        taken |= p.space().step(&step, NOW).await?.is_some();
    }
    Ok(taken)
}

/// Problems that hold something up, or with `all` the closed ones too. `contract` can be a ticket
/// as well.
pub async fn problems(
    p: &Participant,
    contract: Option<&str>,
    all: bool,
) -> Result<Vec<Typed<Problem>>> {
    let mut template = Problem::template_in(&p.profile.space);
    if let Some(contract) = contract {
        template = template.key(Constraint::Prefix(format!("{contract}/")));
    }
    if !all {
        template = template.state(IssueState::Open);
    }
    Ok(scan_pages(p.space(), &template, PAGE).await?.items)
}

/// An open problem or question that cannot be read. Such a tuple holds the removal of old
/// behaviour up like any other, and names nothing by which it could be settled but its id.
#[derive(Debug, Clone, PartialEq)]
pub struct Unreadable {
    /// The tuple.
    pub stored: Stored,
    /// Why it cannot be read.
    pub error: String,
}

/// All open problems and questions that cannot be read.
pub async fn unreadable(p: &Participant) -> Result<Vec<Unreadable>> {
    let name = &p.profile.space;
    let problems = Problem::template_in(name).state(IssueState::Open);
    let questions = Question::template_in(name).state(IssueState::Open);
    let mut found = scan_pages(p.space(), &problems, PAGE).await?.malformed;
    found.extend(scan_pages(p.space(), &questions, PAGE).await?.malformed);
    let found = found.into_iter().map(|m| Unreadable {
        stored: m.stored,
        error: m.error.to_string(),
    });
    Ok(found.collect())
}

fn tuple_id(problem: &str) -> Option<u64> {
    problem.trim_start_matches('#').parse().ok()
}

/// The problem with this key or tuple id. An open one goes before a closed one, which only
/// counts with `also_closed`.
async fn find_problem(p: &Participant, problem: &str, also_closed: bool) -> Result<Typed<Problem>> {
    let mut all = problems(p, None, also_closed).await?;
    all.sort_by_key(|o| o.state != IssueState::Open);
    let id = tuple_id(problem);
    let found = all
        .into_iter()
        .find(|o| o.key == problem || Some(o.id()) == id);
    found.ok_or_else(|| {
        let which = if also_closed { "" } else { "open " };
        Error::new(format!(
            "there is no {which}problem {problem}. \"mas problem list\" shows them"
        ))
    })
}

/// Closes the problem. Whoever put them there and whatever state they are in, all tuples with
/// its key go: another open one would hold things up as before, and one that has the dedup key
/// would swallow the closed one.
async fn close(p: &Participant, problem: &Typed<Problem>, note: Option<&str>) -> Result<Step> {
    let space = &p.profile.space;
    let same = Problem::template_in(space).key(problem.key.as_str());
    let same = p.space().scan(&same.into(), PAGE).await?.tuples;
    let step = same.iter().fold(Step::new(), |step, t| {
        step.take(Template::new(space, Problem::KIND).id(t.id()))
    });
    Ok(step.out_kind(space, &closed(problem, note))?)
}

fn closed(problem: &Problem, note: Option<&str>) -> Problem {
    let mut text = problem.text.clone();
    if let Some(note) = note {
        text.push_str("\n\nClosed: ");
        text.push_str(note);
    }
    Problem {
        state: IssueState::Closed,
        text,
        ..problem.clone()
    }
}

/// A job of a ticket that goes on with one more attempt, because an owner has closed the problem
/// that says why it failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Resumed {
    /// Id of the ticket.
    pub ticket: String,
    /// Number of the job.
    pub job: String,
}

/// What [`close_problem`] did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Closed {
    /// The commit that closed it.
    #[serde(flatten)]
    pub commit: Commit,
    /// Key of the problem, unless it could not be read.
    pub key: Option<String>,
    /// The job that goes on by that.
    pub resumed: Option<Resumed>,
}

/// Closes a problem, given by its key or the id of its tuple. One that cannot be read, or
/// such a question, is taken out of the space. Takes an owner, and if the problem is that a job of a
/// ticket has failed, one of the job's realm or the ticket's: if anybody else closes it, the job does
/// not go on.
pub async fn close_problem(p: &Participant, problem: &str, note: Option<&str>) -> Result<Closed> {
    let id = tuple_id(problem);
    let unreadable = unreadable(p).await?;
    if let Some(u) = unreadable.iter().find(|u| Some(u.stored.id()) == id) {
        let tuple = Template::new(&p.profile.space, &u.stored.tuple.kind).id(u.stored.id());
        let commit = p.space().step(&Step::new().take(tuple), NOW).await?;
        return Ok(Closed {
            commit: commit.ok_or_else(closed_meanwhile)?,
            key: None,
            resumed: None,
        });
    }
    let open = find_problem(p, problem, false).await?;
    close_found(p, &open, note).await
}

fn closed_meanwhile() -> Error {
    Error::new("somebody else has closed the problem meanwhile")
}

async fn close_found(p: &Participant, open: &Typed<Problem>, note: Option<&str>) -> Result<Closed> {
    let resumed = failed_job(p, open).await?;
    // The rules find the note by the text that they have written themselves. Somebody else can have
    // raised a problem of the same name.
    let mut told = open.clone();
    if resumed.is_some() {
        let same = Problem::template_in(&p.profile.space)
            .key(open.key.as_str())
            .state(IssueState::Open);
        let mut same = scan_pages(p.space(), &same, PAGE).await?.items;
        same.retain(|o| o.envelope.role == roles::FLOW);
        told = same.pop().unwrap_or(told);
    }
    let step = close(p, &told, note).await?;
    let commit = p.space().step(&step, NOW).await?;
    Ok(Closed {
        commit: commit.ok_or_else(closed_meanwhile)?,
        key: Some(told.item.key),
        resumed,
    })
}

/// The job that waits for this problem to be closed by an owner of its realm or of its ticket's.
/// `None` if the problem is about something else, or if the job has gone on already. Fails if the
/// caller is no such owner.
async fn failed_job(p: &Participant, problem: &Problem) -> Result<Option<Resumed>> {
    let Some((ticket, slug)) = problem.key.split_once('/') else {
        return Ok(None);
    };
    let number = slug.strip_prefix(JOB_FAILED);
    let Some((number, _)) = number.and_then(|rest| rest.split_once('#')) else {
        return Ok(None);
    };
    let name = &p.profile.space;
    let jobs = Job::template_in(name).ticket(ticket).job(number);
    let mut jobs = scan_pages(p.space(), &jobs, PAGE).await?.items;
    jobs.retain(|job| {
        job_counts(job) && job.state == JobState::Failed && Problem::job_failed(job) == problem.key
    });
    let Some(job) = jobs.pop() else {
        return Ok(None);
    };
    let of_job = speaks_for(p, &job.realm).await;
    if of_job.is_err() {
        let verifier = p.require_verifier().await?;
        let tickets = Ticket::template_in(name).ticket(ticket);
        let mut tickets = scan_pages(p.space(), &tickets, PAGE).await?.items;
        tickets.retain(|t| ticket_counts(&verifier, t) && t.realm != job.realm);
        match tickets.pop() {
            Some(ticket) if speaks_for(p, &ticket.realm).await.is_ok() => {}
            Some(ticket) => {
                let of = |realm: &str| {
                    let has = |k: &&TrustedKey| k.realms.iter().any(|r| r == realm);
                    let owner = owners(verifier.trust_policy()).find(has);
                    let owner = owner.map_or("nobody", |k| k.subject.as_str());
                    format!("{realm} ({owner})")
                };
                return Err(Error::new(format!(
                    "job {} of ticket {} goes on only if the owner of realm {} or {} closes the \
                     problem, and this is the profile of {}",
                    job.job,
                    ticket.ticket,
                    of(&job.realm),
                    of(&ticket.realm),
                    p.profile.principal
                )));
            }
            None => drop(of_job?),
        }
    }
    Ok(Some(Resumed {
        ticket: job.item.ticket,
        job: job.item.job,
    }))
}

/// The ids of all tickets that count.
pub async fn ticket_ids(p: &Participant) -> Result<BTreeSet<String>> {
    let verifier = p.require_verifier().await?;
    let tickets = Ticket::template_in(&p.profile.space);
    let tickets = scan_pages(p.space(), &tickets, PAGE).await?.items;
    let tickets = tickets.into_iter().filter(|t| ticket_counts(&verifier, t));
    Ok(tickets.map(|t| t.item.ticket).collect())
}

/// Whether a problem says that a job of a ticket has failed.
pub fn is_about_a_failed_job(problem: &Problem) -> bool {
    problem.slug().is_some_and(|s| s.starts_with(JOB_FAILED))
}

/// Whether a problem says that a task was given up, so that closing it leaves work undone.
pub fn is_about_a_worn_out_task(problem: &str) -> bool {
    let slug = problem.split_once('/').map_or("", |(_, slug)| slug);
    slug.starts_with(GIVEN_UP) || slug.starts_with(EXHAUSTED)
}

/// Whether a problem is that patches have failed a test kit which the change pins. If the kit is
/// what is wrong, nothing helps.
pub fn is_about_a_pinned_kit(problem: &Problem) -> bool {
    is_about_a_worn_out_task(&problem.key) && problem.text.contains(mas_merge::PINNED_BY_THE_CHANGE)
}

/// What [`retry`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Retried {
    /// The task that is out again.
    Task(Box<Task>),
    /// The job that goes on. The rules put its task out.
    Job(Resumed),
}

/// Has the work go on that a problem says has come to an end: a job of a ticket that has failed, by
/// [`close_problem`], or a task for a contract change that was worn out.
pub async fn retry(p: &Participant, problem: &str, note: Option<&str>) -> Result<Retried> {
    let open = find_problem(p, problem, true).await?;
    if !is_about_a_failed_job(&open) {
        let task = retry_task(p, open, note).await?;
        return Ok(Retried::Task(Box::new(task)));
    }
    let gone_on = || {
        let (ticket, _) = open.key.split_once('/').unwrap_or((&open.key, ""));
        Error::new(format!(
            "the job that problem {} is about has gone on already. See how it does: mas ticket show \
             {ticket}",
            open.key
        ))
    };
    if open.state != IssueState::Open || failed_job(p, &open).await?.is_none() {
        return Err(gone_on());
    }
    let closed = close_found(p, &open, note).await?;
    closed.resumed.map(Retried::Job).ok_or_else(gone_on)
}

/// Puts the task out again that a problem says was worn out, opens the obligation behind it
/// again if that is exhausted, and closes the problem unless it is closed, all or nothing.
/// Takes the owner of the task's realm. Returns the new task.
///
/// Anybody can raise a problem and put out a task. Only a task that the flow rules, an owner
/// of the realm or its merge actor wrote is put out again, as the caller answers for it then.
async fn retry_task(p: &Participant, open: Typed<Problem>, note: Option<&str>) -> Result<Task> {
    let no_task = || {
        let instead = match is_passing(&open) {
            true => {
                "The run is tried again by itself as soon as a runner can do it, and then the \
                 problem closes by itself"
            }
            false => "Once its cause is mended, mas problem close lets things go on",
        };
        Error::new(format!(
            "problem {} is not about a task that was given up or turned down too often, so there is \
             nothing to put out again. {instead}",
            open.key
        ))
    };
    let (_, slug) = open.key.split_once('/').ok_or_else(no_task)?;
    let given_up = slug.strip_prefix(GIVEN_UP);
    let given_up = given_up.and_then(|rest| rest.rsplit_once('#'));
    let key = given_up.map(|(key, _)| key);
    let key = key.or_else(|| slug.strip_prefix(EXHAUSTED));
    let key = key.ok_or_else(no_task)?;
    let realm = key.split('/').next().unwrap_or_default();
    let own = OwnRealm::enter(p, realm).await?;
    let (before, mut task) = match given_up {
        Some((_, id)) => {
            let id: u64 = id.parse().map_err(|_| no_task())?;
            let dead = dead_task(p, &own.verifier, key, id).await?;
            (id, dead.item)
        }
        // One round more for the task that was rejected in its last.
        None => {
            let mut all = tasks_so_far(p, &own.verifier, key).await?;
            let last = all
                .pop()
                .ok_or_else(|| Error::new(format!("the history has no task {key}")))?;
            (last.id(), last.with_round(last.round.saturating_add(1)))
        }
    };
    let since = tasks_so_far(p, &own.verifier, &task.key()).await?;
    if since.iter().any(|t| t.id() > before) {
        return Err(Error::new(format!(
            "task {} was put out again already",
            task.key()
        )));
    }
    let done = format!("The task was put out again in round {}.", task.round);
    let mut step = close(p, &open, Some(&done)).await?;
    if given_up.is_none() {
        // Nobody has told the next agent why the last round failed. Others can raise a
        // problem, too, but must not write into the brief.
        if in_charge(&own.verifier, &open.envelope, &task.realm) {
            task.brief.context.push(ContextDoc {
                name: "rejection of the last round".into(),
                content: open.text.clone(),
            });
        }
        if task.role == TaskRole::Adapt {
            let obligation = exhausted(p, &own.verifier, &task).await?;
            let again = Obligation {
                state: ObligationState::Open,
                round: task.round,
                ..obligation.item.clone()
            };
            step = step.replace(&obligation, &again)?;
        }
    }
    if let Some(note) = note {
        task.brief.constraints.push(note.to_owned());
    }
    let step = step.out_kind(&p.profile.space, &task)?;
    let same = Task::template_in(&p.profile.space)
        .realm(&task.realm)
        .role(task.role)
        .contract(&task.contract)
        .target(&task.target)
        .round(task.round);
    // One that is there already would swallow this one, and the note with it.
    let step = step.absent(same.into());
    match p.space().step(&step, NOW).await? {
        Some(_) => Ok(task),
        None => Err(Error::new(format!(
            "task {} is there already, or the problem was closed meanwhile",
            task.key()
        ))),
    }
}

/// The obligation that a task was to discharge, if its rounds are used up.
async fn exhausted(p: &Participant, verifier: &Verifier, task: &Task) -> Result<Typed<Obligation>> {
    let template = Obligation::template_in(&p.profile.space)
        .realm(&task.realm)
        .contract(&task.contract);
    let mut found = scan_pages(p.space(), &template, PAGE).await?.items;
    found.retain(|o| in_charge(verifier, &o.envelope, &o.realm) && o.target == task.target);
    let what = format!(
        "the obligation of {} to adapt to version {} of {}",
        task.realm, task.target, task.contract
    );
    match found.pop() {
        Some(o) if o.state == ObligationState::Exhausted => Ok(o),
        Some(o) => Err(Error::new(format!(
            "{what} is {}, so there is nothing to try again. Close the problem with mas problem \
             close",
            o.state
        ))),
        None => Err(Error::new(format!(
            "{what} is not in the space. If the realm does not depend on the contract any more, \
             close the problem with mas problem close"
        ))),
    }
}

/// The task `key` that was given up as tuple `id`.
async fn dead_task(
    p: &Participant,
    verifier: &Verifier,
    key: &str,
    id: u64,
) -> Result<Typed<Task>> {
    let number = i64::try_from(id).map_err(|_| Error::new("no such task"))?;
    let template = Task::template_in(&p.profile.space)
        .meta(MetaKey::Id, number)
        .meta(MetaKey::Dead, true);
    let found = scan_kind(p.space(), &template, 1).await?.items.pop();
    let found = found.filter(|t| t.key() == key && in_charge(verifier, &t.envelope, &t.realm));
    found.ok_or_else(|| Error::new(format!("tuple {id} is no task {key} that was given up")))
}

/// All tasks with this key that there have been, in the order they were put out, without those
/// of strangers. The history has also those that were consumed.
async fn tasks_so_far(p: &Participant, verifier: &Verifier, key: &str) -> Result<Vec<Typed<Task>>> {
    let parts: Vec<&str> = key.split('/').collect();
    let [realm, _, contract, target, round] = parts[..] else {
        return Ok(Vec::new());
    };
    let Ok(round) = round.parse::<u32>() else {
        return Ok(Vec::new());
    };
    let template = Task::template_in(&p.profile.space)
        .realm(realm)
        .contract(contract)
        .target(target)
        .round(round);
    let mut since = 0;
    let mut found = Vec::new();
    loop {
        let batch = p
            .space()
            .events(&template.clone().into(), since, PAGE, NOW)
            .await?;
        if batch.events.is_empty() {
            return Ok(found);
        }
        since = batch.next_rev;
        let outs = batch
            .events
            .into_iter()
            .filter(|e| e.kind == EventKind::Out);
        let tasks = outs.filter_map(|e| Typed::<Task>::try_from(e.tuple).ok());
        found
            .extend(tasks.filter(|t| t.key() == key && in_charge(verifier, &t.envelope, &t.realm)));
    }
}
