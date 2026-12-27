//! Tickets by hand, for groups that do without GitHub: starting one, withdrawing it, and finding it
//! again (section 14.8 of the specification).

use std::collections::BTreeSet;
use std::time::Duration;

use mas_core::{Constraint, EventKind, Space, Step, Template};
use mas_flow::Tickets;
use mas_trust::Verifier;
use mas_vocab::kinds::{Change, Realm, Ticket, TicketState, Wants};
use mas_vocab::{
    check_name, newest_policy, scan_pages, split_run, takes_tickets, ticket_counts, transition,
    with_run, written_by_owner, GithubIssue, Kind, StepExt, Typed,
};

use crate::files::random_token;
use crate::moves::{speaks_for, OwnRealm};
use crate::participant::Participant;
use crate::{Error, Result};

const NOW: Duration = Duration::ZERO;
/// Tuples read in one go.
const PAGE: usize = 1_000;
/// Longest title, in characters. It becomes part of commit messages.
const MAX_TITLE: usize = 200;
/// Longest text in bytes. It goes into every task of the ticket, and a tuple has a limit.
const MAX_BODY: usize = 128 << 10;
/// How much of the title is in an id that nobody has given.
const MAX_SLUG: usize = 32;

/// What helps a realm whose policy keeps tickets out, if nobody meant it to.
pub(crate) const APPLY: &str =
    "mas apply publishes the policy that this version of mas makes from \
                                the manifest, which has lines for tickets";

/// What somebody wants done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTicket {
    /// The realm it is about, one of the caller's.
    pub realm: String,
    /// Its id, or `None` for one made from the title.
    pub id: Option<String>,
    /// What it is about, in one line.
    pub title: String,
    /// All there is to say. May be empty.
    pub body: String,
    /// Code, or an answer.
    pub wants: Wants,
}

/// Puts a ticket into the space. Takes the owner of its realm; from anybody else it would not count.
///
/// Refuses an id that would be mistaken for something else: that of a ticket there is or was, the
/// name of a contract, or what the ticket of an issue on GitHub is called.
pub async fn new(p: &Participant, new: &NewTicket) -> Result<Typed<Ticket>> {
    let title = new.title.trim();
    if title.is_empty() || title.contains(char::is_control) || title.chars().count() > MAX_TITLE {
        return Err(Error::new(format!(
            "a title is one line of 1 to {MAX_TITLE} characters. What else there is to say goes \
             into --body"
        )));
    }
    if new.body.len() > MAX_BODY {
        return Err(Error::new(format!(
            "the text has {} bytes, and {MAX_BODY} are allowed, as every agent gets all of it. Have \
             it refer to a file in the repository instead",
            new.body.len()
        )));
    }
    let id = match &new.id {
        Some(id) => id.clone(),
        None => id_for(title)?,
    };
    check_id(&id)?;
    let own = OwnRealm::enter(p, &new.realm).await?;
    let name = &p.profile.space;
    if contracts(p, &own.verifier).await?.contains(&id) {
        return Err(Error::new(format!(
            "{id} is the name of a contract, so work on the two could not be told apart. Give \
             another --id"
        )));
    }
    if new.wants == Wants::Code {
        let policy = newest_policy(p.space(), name, &own.verifier, &new.realm).await?;
        let why = match policy {
            Some(policy) => takes_tickets(&policy).err(),
            None => Some("the space has none that counts".into()),
        };
        if let Some(why) = why {
            return Err(Error::new(format!(
                "by the policy of realm {} nothing could be merged for a ticket: {why}. {APPLY}",
                new.realm
            )));
        }
    }
    let runs = runs_of(p, &own.verifier, &id).await?;
    if let Some(open) = runs.now.iter().find(|t| t.state == TicketState::Open) {
        return Err(Error::new(format!(
            "ticket {} is open already. To change what it says, withdraw it first: mas ticket \
             withdraw {0}",
            open.ticket
        )));
    }
    if runs.has(&id) {
        let next =
            with_run(&id, runs.last.saturating_add(1)).map_err(|e| Error::new(e.to_string()))?;
        return Err(Error::new(format!(
            "there was a ticket {id} already. To take the same up again, give --id {next}: its \
             agents then get to read what was done for the earlier one. For something else, give \
             another --id"
        )));
    }

    let ticket = Ticket {
        ticket: id.clone(),
        realm: new.realm.clone(),
        state: TicketState::Open,
        wants: new.wants,
        title: title.to_owned(),
        body: new.body.clone(),
        url: None,
        shown: None,
        approved_by: None,
        approval: None,
    };
    // One that does not count can have the key, and would swallow this one.
    let mut step = Step::new();
    for other in &runs.in_the_way {
        step = step.take(Template::new(name, Ticket::KIND).id(*other));
    }
    let step = step.out_kind(name, &ticket)?;
    let done = p.space().step(&step, NOW).await?;
    let out = done.and_then(|commit| commit.outs.into_iter().find(|out| out.created));
    let out = out.ok_or_else(|| {
        Error::new(format!(
            "somebody else has just put out a ticket {id}. Look at it with mas ticket show {id}"
        ))
    })?;
    Ok(out.tuple.try_into()?)
}

/// Withdraws an open ticket. Takes an owner of its realm.
pub async fn withdraw(p: &Participant, ticket: &str) -> Result<Typed<Ticket>> {
    let verifier = p.require_verifier().await?;
    let old = find(p, &verifier, ticket).await?;
    let old = old.ok_or_else(|| no_ticket(ticket))?;
    if old.state != TicketState::Open {
        return Err(Error::new(format!(
            "ticket {} is {} already",
            old.ticket, old.state
        )));
    }
    speaks_for(p, &old.realm).await?;
    let new = old.with_state(TicketState::Withdrawn);
    let done = transition(p.space(), &old, &new, NOW).await?;
    if done.is_none() {
        return Err(Error::new(format!(
            "ticket {} has changed at this moment. Look at it with mas ticket show {0}",
            old.ticket
        )));
    }
    Ok(old)
}

/// Where the ticket called `ticket` stands, by its id or by what people call it, with its text. No
/// other is among the tickets.
pub async fn show(
    p: &Participant,
    verifier: &Verifier,
    ticket: &str,
) -> Result<Option<(Tickets, String)>> {
    let Some(ticket) = find(p, verifier, ticket).await? else {
        return Ok(None);
    };
    let (name, id) = (&p.profile.space, Some(ticket.ticket.as_str()));
    let found = mas_flow::tickets(p.space(), verifier, name, id).await?;
    Ok(Some((found, ticket.item.body)))
}

/// What tuples call the work that people call `name`: the id for a ticket, which may be given as on
/// GitHub, or the contract. And whether there is such a ticket or contract; if not, the name is as
/// it was.
pub(crate) async fn called(p: &Participant, name: &str) -> Result<(String, bool)> {
    let verifier = p.require_verifier().await?;
    if let Some(ticket) = find(p, &verifier, name).await? {
        return Ok((ticket.item.ticket, true));
    }
    let is_contract = contracts(p, &verifier).await?.contains(name);
    Ok((name.to_owned(), is_contract))
}

/// The other runs of the ticket with this id, by their ids, in their order. None for a contract.
pub(crate) async fn other_runs(p: &Participant, id: &str) -> Result<Vec<String>> {
    let verifier = p.require_verifier().await?;
    if contracts(p, &verifier).await?.contains(id) {
        return Ok(Vec::new());
    }
    let mut runs = runs_of(p, &verifier, id).await?.known;
    runs.retain(|run| run != id);
    runs.sort_by_key(|run| split_run(run).1);
    runs.dedup();
    Ok(runs)
}

/// That what is said of the ticket `id` leaves out what was done for it in `others`.
pub(crate) fn only_one_run(id: &str, others: &[String]) -> Option<String> {
    (!others.is_empty()).then(|| {
        format!(
            "this is about {id} only. The same was started more than once: {} (each has to be asked \
             for by its id)",
            others.join(", ")
        )
    })
}

/// All tickets, the open ones first.
pub async fn all(p: &Participant, verifier: &Verifier) -> Result<Tickets> {
    let mut all = mas_flow::tickets(p.space(), verifier, &p.profile.space, None).await?;
    all.tickets.sort_by_key(|t| t.state != TicketState::Open);
    Ok(all)
}

/// The names of the contracts there are.
pub(crate) async fn contracts(p: &Participant, verifier: &Verifier) -> Result<BTreeSet<String>> {
    let name = &p.profile.space;
    let mut realms = scan_pages(p.space(), &Realm::template_in(name), PAGE)
        .await?
        .items;
    realms.retain(|r| written_by_owner(verifier, &r.envelope, &r.realm));
    let provided = realms.into_iter().flat_map(|r| r.item.provides);
    let mut names: BTreeSet<String> = provided.collect();
    // One that nobody provides any more has a history all the same.
    let mut changes = scan_pages(p.space(), &Change::template_in(name), PAGE)
        .await?
        .items;
    changes.retain(|c| written_by_owner(verifier, &c.envelope, &c.realm));
    names.extend(changes.into_iter().map(|c| c.item.contract));
    Ok(names)
}

pub(crate) fn no_ticket(ticket: &str) -> Error {
    Error::new(format!(
        "there is no ticket {ticket}. \"mas ticket show\" lists all of them"
    ))
}

/// Neither a ticket nor a contract has the name.
pub(crate) fn nothing_called(name: &str) -> Error {
    Error::new(format!(
        "there is no ticket or contract {name}. \"mas status\" lists the contracts and the open \
         tickets, \"mas ticket show\" all tickets"
    ))
}

fn check_id(id: &str) -> Result<()> {
    check_name(id).map_err(|why| Error::new(format!("the id {id:?} {why}")))?;
    if id.trim() != id || id.contains(char::is_whitespace) || id.starts_with('-') {
        return Err(Error::new(format!(
            "the id {id:?} has a space or begins with a dash, so nobody could type it easily"
        )));
    }
    if let Some(issue) = GithubIssue::of_ticket(id) {
        return Err(Error::new(format!(
            "{id} is what the ticket of the issue {issue} on GitHub is called. Give an --id that \
             does not look like <owner>.<repository>.<number>"
        )));
    }
    Ok(())
}

/// An id that says a little of what the ticket is about, and that no other has.
fn id_for(title: &str) -> Result<String> {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= MAX_SLUG {
            break;
        }
    }
    let slug = match slug.trim_matches('-') {
        "" => "ticket",
        slug => slug,
    };
    let random = random_token()?;
    // The token has only hexadecimal digits, and more than that.
    Ok(format!("{slug}-{}", random.get(..6).unwrap_or(&random)))
}

/// The runs of a ticket, by the space's history: whoever put one out may have taken it away again.
struct Runs {
    /// Ids that a ticket had.
    known: Vec<String>,
    /// Number of the last.
    last: u32,
    /// Those that are there.
    now: Vec<Typed<Ticket>>,
    /// Tuples that have the id and do not count.
    in_the_way: Vec<u64>,
}

impl Runs {
    fn has(&self, id: &str) -> bool {
        self.known.iter().any(|known| known == id)
    }
}

async fn runs_of(p: &Participant, verifier: &Verifier, id: &str) -> Result<Runs> {
    let (base, _) = split_run(id);
    let name = &p.profile.space;
    let prefix = Constraint::Prefix(base.to_owned());
    let template = Ticket::template_in(name).ticket(prefix);
    let same = |t: &str| split_run(t).0 == base;
    let mut runs = Runs {
        known: Vec::new(),
        last: 1,
        now: Vec::new(),
        in_the_way: Vec::new(),
    };
    let found = scan_pages(p.space(), &template, PAGE).await?;
    // What cannot be read has the key all the same.
    let unreadable = found.malformed.iter().map(|m| &m.stored);
    let unreadable =
        unreadable.filter(|t| t.tuple.fields.get("ticket").and_then(|v| v.as_str()) == Some(id));
    runs.in_the_way.extend(unreadable.map(|t| t.id()));
    for ticket in found.items.into_iter().filter(|t| same(&t.ticket)) {
        match ticket_counts(verifier, &ticket) {
            true => runs.now.push(ticket),
            false if ticket.ticket == id => runs.in_the_way.push(ticket.id()),
            false => {}
        }
    }
    let template = Template::from(template);
    let mut since = 0;
    loop {
        let batch = p.space().events(&template, since, PAGE, NOW).await?;
        if batch.events.is_empty() {
            return Ok(runs);
        }
        since = batch.next_rev;
        for event in batch.events {
            let Ok(ticket) = Typed::<Ticket>::try_from(event.tuple) else {
                continue;
            };
            if event.kind == EventKind::Out
                && same(&ticket.ticket)
                && ticket_counts(verifier, &ticket)
            {
                runs.last = runs.last.max(split_run(&ticket.ticket).1);
                runs.known.push(ticket.item.ticket);
            }
        }
    }
}

/// The ticket with this id, or the last one that people call so, such as `acme/shop#12`. Only one
/// that counts.
async fn find(p: &Participant, verifier: &Verifier, ticket: &str) -> Result<Option<Typed<Ticket>>> {
    let all = Ticket::template_in(&p.profile.space);
    let by_id = check_name(ticket).is_ok();
    let template = match by_id {
        true => all.ticket(ticket),
        false => all,
    };
    let mut found = scan_pages(p.space(), &template, PAGE).await?.items;
    found.retain(|t| ticket_counts(verifier, t) && (by_id || t.shown.as_deref() == Some(ticket)));
    Ok(found
        .into_iter()
        .max_by_key(|t| (split_run(&t.ticket).1, t.id())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_gets_an_id_that_says_what_it_is_about() {
        for (title, begins) in [
            (
                "Prices in whole cents, please!",
                "prices-in-whole-cents-please-",
            ),
            ("  (Rounding)  ", "rounding-"),
            ("\u{43a}\u{430}\u{43f}", "ticket-"),
            ("", "ticket-"),
            ("a.b/c+2", "a-b-c-2-"),
        ] {
            let id = id_for(title).unwrap();
            let random = id
                .strip_prefix(begins)
                .unwrap_or_else(|| panic!("{title}: {id}"));
            assert_eq!(random.len(), 6, "{id}");
            check_id(&id).unwrap();
            // Nobody else has it by chance, and it is no other ticket's next run.
            assert_ne!(id, id_for(title).unwrap());
            assert_eq!(split_run(&id), (id.as_str(), 1));
        }
        assert!(id_for(&"long ".repeat(100)).unwrap().len() <= MAX_SLUG + 7);
    }

    #[test]
    fn an_id_can_be_typed_and_is_no_issue_on_github() {
        for good in ["shop-1", "TT-12", "slow+2", "v1.2"] {
            check_id(good).unwrap();
        }
        for bad in [
            "",
            " ",
            "a b",
            "-x",
            "a/b",
            "a\nb",
            "acme.shop.12",
            "acme.shop.12+2",
        ] {
            assert!(check_id(bad).is_err(), "{bad:?}");
        }
    }
}
