//! More moves of an owner: withdrawing a delegation, and getting on after a problem.

use std::time::Duration;

use mas_core::{Commit, Constraint, EventKind, MetaKey, Space, Step, Stored, Template};
use mas_trust::{Role, TaskRole, Verifier};
use mas_vocab::kinds::{
    ContextDoc, Delegation, IssueState, Obligation, ObligationState, Problem, Question, Realm, Task,
};
use mas_vocab::{
    in_charge, is_passing, realm_by_owner, scan_kind, scan_pages, Kind, StepExt, Typed, EXHAUSTED,
};

use crate::participant::Participant;
use crate::{Error, Result};

const NOW: Duration = Duration::ZERO;
/// Tuples read in one go.
const PAGE: usize = 1_000;
/// How the slug of a problem begins that says that a task's runs are used up. That its rounds are
/// is [`EXHAUSTED`].
const GIVEN_UP: &str = "given-up:";

/// A realm of the caller, who is accepted as its owner.
pub(crate) struct OwnRealm {
    pub(crate) verifier: Verifier,
    pub(crate) realm: Typed<Realm>,
}

impl OwnRealm {
    /// Fails unless the trust policy in the space lets the caller's key speak for the realm
    /// and the realm is there. What somebody else signs or writes would count for nothing.
    pub(crate) async fn enter(p: &Participant, realm: &str) -> Result<Self> {
        let person = p.person()?;
        let verifier = p.require_verifier().await?;
        let id = p.key()?.key_id();
        let trust = verifier.trust_policy();
        let accepted = trust.keys.iter().any(|k| {
            k.key_id == id
                && k.role == Role::Owner
                && k.subject == person
                && k.realms.iter().any(|r| r == realm)
                && !trust.revoked.iter().any(|r| r.key_id == id)
        });
        if !accepted {
            return Err(Error::new(format!(
                "trust policy version {} does not let {} speak for realm {realm}",
                trust.version, p.profile.principal
            )));
        }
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

/// Problems that hold something up, or with `all` the closed ones too.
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

/// Closes a problem, given by its key or the id of its tuple. One that cannot be read, or
/// such a question, is taken out of the space. Takes an owner.
pub async fn close_problem(p: &Participant, problem: &str, note: Option<&str>) -> Result<Commit> {
    let id = tuple_id(problem);
    let unreadable = unreadable(p).await?;
    let done = match unreadable.iter().find(|u| Some(u.stored.id()) == id) {
        Some(u) => {
            let tuple = Template::new(&p.profile.space, &u.stored.tuple.kind).id(u.stored.id());
            p.space().step(&Step::new().take(tuple), NOW).await?
        }
        None => {
            let open = find_problem(p, problem, false).await?;
            let step = close(p, &open, note).await?;
            p.space().step(&step, NOW).await?
        }
    };
    done.ok_or_else(|| Error::new("somebody else has closed the problem meanwhile"))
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

/// Puts the task out again that a problem says was worn out, opens the obligation behind it
/// again if that is exhausted, and closes the problem unless it is closed, all or nothing.
/// Takes the owner of the task's realm. Returns the new task.
///
/// Anybody can raise a problem and put out a task. Only a task that the flow rules, an owner
/// of the realm or its merge actor wrote is put out again, as the caller answers for it then.
pub async fn retry(p: &Participant, problem: &str, note: Option<&str>) -> Result<Task> {
    let open = find_problem(p, problem, true).await?;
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
