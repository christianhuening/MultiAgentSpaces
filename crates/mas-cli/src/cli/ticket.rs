//! Commands for tickets, and the overview of all work.

use mas_core::Timestamp;
use mas_flow::{shell_word, FollowUpStatus, Status, TicketStatus, Tickets};
use mas_trust::Verifier;
use mas_vocab::kinds::{JobState, TicketState, Wants};
use mas_vocab::GithubIssue;
use serde::Serialize;
use serde_json::json;

use super::args;
use super::{End, Output};
use crate::text::{indented, one_line};
use crate::tickets::{self, NewTicket};
use crate::{spec, Error, Participant, Result};

pub(super) async fn run(p: &Participant, command: args::Ticket, out: &Output) -> Result<End> {
    match command {
        args::Ticket::New(new) => start(p, new, out).await?,
        args::Ticket::Withdraw { ticket } => {
            let old = tickets::withdraw(p, &ticket).await?;
            out.show(&json!({ "ticket": old.ticket, "state": TicketState::Withdrawn }), || {
                let mut text = format!(
                    "ticket {} is withdrawn. The flow rules take its tasks away, and patches for it \
                     that are not merged yet are turned down. What is merged stays",
                    one_line(&old.ticket)
                );
                if old.approval.is_some() && GithubIssue::of_ticket(&old.ticket).is_some() {
                    text.push_str(
                        ".\nIts issue on GitHub stays as it is. To have it worked on again, take the \
                         label off there and set it again",
                    );
                }
                text
            })?;
        }
        args::Ticket::Show { ticket: Some(name) } => {
            let verifier = p.require_verifier().await?;
            if !show_one(p, &verifier, &name, out).await? {
                return Err(tickets::no_ticket(&name));
            }
        }
        args::Ticket::Show { ticket: None } => {
            let verifier = p.require_verifier().await?;
            let all = tickets::all(p, &verifier).await?;
            out.show(&all, || match all.tickets.is_empty() {
                true => "there are no tickets".into(),
                false => list(&all) + &left_over(&all),
            })?;
        }
    }
    Ok(End::Done)
}

async fn start(p: &Participant, a: args::NewTicket, out: &Output) -> Result<()> {
    let body = match &a.body {
        None => String::new(),
        Some(source) => String::from_utf8(spec::read_input(source)?)
            .map_err(|_| Error::new(format!("{source} is no text in UTF-8")))?,
    };
    let new = NewTicket {
        realm: a.realm,
        id: a.id,
        title: a.title,
        body,
        wants: match a.answer {
            true => Wants::Answer,
            false => Wants::Code,
        },
    };
    let ticket = tickets::new(p, &new).await?;
    out.show(&json!({ "ticket": ticket.ticket, "id": ticket.id() }), || {
        let next = match ticket.wants {
            Wants::Code => {
                "First an agent writes tests that fail, then another writes the code that makes them \
                 pass. Both are merged once a runner has shown that"
            }
            Wants::Answer => "An agent finds out the answer. Nothing is changed in any repository",
        };
        format!(
            "ticket {0} is open for realm {1}. {next}.\nWhere it stands: mas ticket show {0}\nTo take \
             it back: mas ticket withdraw {0}",
            ticket.ticket, ticket.realm
        )
    })
}

/// Shows a ticket with its text. `false` if there is none with this name.
async fn show_one(p: &Participant, verifier: &Verifier, name: &str, out: &Output) -> Result<bool> {
    #[derive(Serialize)]
    struct Whole {
        #[serde(flatten)]
        status: TicketStatus,
        body: String,
    }
    let Some((mut one, body)) = tickets::show(p, verifier, name).await? else {
        return Ok(false);
    };
    let Some(status) = one.tickets.first().cloned() else {
        return Ok(false);
    };
    let whole = Whole { status, body };
    out.show(&whole, || {
        // In full below, and not as the last thing that somebody has said.
        let answer = one.tickets.first_mut().and_then(take_answer);
        let mut text = one.at(now()).to_string();
        for (what, said) in [("answer", answer.as_deref()), ("text", Some(&*whole.body))] {
            if let Some(said) = said.filter(|said| !said.trim().is_empty()) {
                text.push_str(&format!("  {what}:\n{}\n", indented(said, "    ")));
            }
        }
        // Others can be read where they have been taken up.
        for found in whole.status.not_taken_up() {
            if !found.body.trim().is_empty() {
                let (number, body) = (found.number, indented(&found.body, "    "));
                text.push_str(&format!("  text of follow-up {number}:\n{body}\n"));
            }
            text.push_str(&take_up(found, one.has_bridge));
        }
        text
    })?;
    Ok(true)
}

/// Takes the answer out of a ticket that has got one: what its first job has ended with.
fn take_answer(ticket: &mut TicketStatus) -> Option<String> {
    let mut jobs = ticket.jobs.iter_mut();
    let first = jobs.find(|j| (&*j.job, j.state, j.wants) == ("1", JobState::Done, Wants::Answer));
    first?.summary.take()
}

/// What becomes of work that a ticket does without and nobody has taken up.
fn take_up(found: &FollowUpStatus, has_bridge: bool) -> String {
    let (number, realm) = (found.number, &found.realm);
    if has_bridge {
        return format!(
            "  follow-up {number}: the bridge (mas run bridge) opens an issue for it if it looks \
             after {realm}\n"
        );
    }
    let body = match found.body.trim().is_empty() {
        true => "",
        false => " --body FILE, with the text above in FILE",
    };
    one_line(&format!(
        "  follow-up {number}: nobody works on it unless the owner of {realm} makes a ticket of it: \
         mas ticket new --realm {} --title {}{body}",
        shell_word(realm),
        shell_word(&found.title)
    )) + "\n"
}

/// How much of what agents have found nobody has taken up, and where to read it. Nothing if there
/// is none.
fn left_over(all: &Tickets) -> String {
    let count = all.not_taken_up().count();
    if count == 0 {
        return String::new();
    }
    let mut tickets: Vec<&str> = all.not_taken_up().map(|(t, _)| &*t.ticket).collect();
    tickets.dedup();
    let (tickets, more) = tickets.split_at(tickets.len().min(NAMED));
    let mut names = one_line(&tickets.join(", "));
    if !more.is_empty() {
        names.push_str(&format!(" and {} more", more.len()));
    }
    let read = "to read it: mas ticket show TICKET";
    match all.has_bridge {
        true => format!(
            "\nfollow-ups that have no issue yet: {count}, of {names}. The bridge (mas run bridge) \
             opens them. That is other work that agents have found; {read}\n"
        ),
        false => format!(
            "\nfollow-ups that nobody has taken up: {count}, of {names}. That is other work that \
             agents have found; {read}\n"
        ),
    }
}

/// How many tickets are named in a line.
const NAMED: usize = 5;

/// Tickets that are open with all their jobs, and a line for each of the others.
fn list(all: &Tickets) -> String {
    let is_open = |t: &&TicketStatus| t.state == TicketState::Open;
    let open = Tickets {
        tickets: all.tickets.iter().filter(is_open).cloned().collect(),
        ..*all
    };
    let mut text = open.at(now()).to_string();
    for t in all.tickets.iter().filter(|t| !is_open(t)) {
        let line = format!(
            "ticket {}, realm {}, {}: {}",
            t.ticket, t.realm, t.state, t.title
        );
        text.push_str(&one_line(&line));
        text.push('\n');
    }
    text
}

/// Where everything stands, or only what `name` is.
pub(super) async fn status(p: &Participant, name: Option<String>, out: &Output) -> Result<()> {
    let verifier = p.require_verifier().await?;
    let space = &p.profile.space;
    if let Some(name) = name {
        if show_one(p, &verifier, &name, out).await? {
            return Ok(());
        }
        if !tickets::contracts(p, &verifier).await?.contains(&name) {
            return Err(tickets::nothing_called(&name));
        }
        let status = mas_flow::status_in(p.space(), &verifier, space, &name).await?;
        return out.show(&status, || {
            let (tickets, contract) = apart(status.clone());
            match tickets.tickets.is_empty() {
                true => contract.at(now()).to_string(),
                false => format!("{}\n{}", tickets.at(now()), contract.at(now())),
            }
        });
    }

    let mut open = tickets::all(p, &verifier).await?;
    // Also of tickets that are done.
    let more = left_over(&open);
    let found = open.not_taken_up();
    let found = found.map(|(t, f)| json!({ "ticket": t.ticket, "follow_up": f }));
    let found: Vec<_> = found.collect();
    open.tickets.retain(|t| t.state == TicketState::Open);
    let mut contracts = Vec::new();
    for contract in tickets::contracts(p, &verifier).await? {
        let status = mas_flow::status_in(p.space(), &verifier, space, &contract).await?;
        contracts.push(apart(status).1);
    }
    let json = json!({
        "rev": open.rev, "tickets": open.tickets, "contracts": contracts, "not_taken_up": found,
    });
    out.show(&json, || {
        let mut text = match open.tickets.is_empty() {
            true => "no ticket is open\n".into(),
            false => open.at(now()).to_string(),
        };
        text.push_str(&more);
        for status in &contracts {
            text.push_str(&format!("\n{}", status.at(now())));
        }
        text
    })
}

/// This machine's clock, which has to be near that of the hub only.
fn now() -> Timestamp {
    Timestamp(chrono::Utc::now().timestamp_millis())
}

/// The open tickets, which the status of a contract has besides, and the rest of it.
fn apart(mut status: Status) -> (Tickets, Status) {
    let tickets = Tickets {
        rev: status.rev,
        tickets: std::mem::take(&mut status.tickets),
        has_bridge: false,
    };
    (tickets, status)
}
