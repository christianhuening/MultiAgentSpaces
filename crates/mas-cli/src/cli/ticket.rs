//! Commands for tickets, and the overview of all work.

use mas_core::Timestamp;
use mas_flow::{Status, TicketStatus, Tickets};
use mas_trust::Verifier;
use mas_vocab::kinds::{TicketState, Wants};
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
                false => list(&all),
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
    let Some((status, body)) = tickets::show(p, verifier, name).await? else {
        return Ok(false);
    };
    let whole = Whole { status, body };
    out.show(&whole, || {
        let one = Tickets {
            rev: 0,
            tickets: vec![whole.status.clone()],
        };
        let mut text = one.at(now()).to_string();
        let t = &whole.status;
        let is_new = t.state == TicketState::Open && t.jobs.is_empty();
        if is_new && t.realm_is_known && !t.waits_for_policy {
            text.push_str("  no job yet: the flow rules have not seen it (mas run flow)\n");
        }
        if !whole.body.trim().is_empty() {
            text.push_str(&format!("  text:\n{}\n", indented(&whole.body, "    ")));
        }
        text
    })?;
    Ok(true)
}

/// Tickets that are open with all their jobs, and a line for each of the others.
fn list(all: &Tickets) -> String {
    let is_open = |t: &&TicketStatus| t.state == TicketState::Open;
    let open = Tickets {
        rev: all.rev,
        tickets: all.tickets.iter().filter(is_open).cloned().collect(),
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
    open.tickets.retain(|t| t.state == TicketState::Open);
    let mut contracts = Vec::new();
    for contract in tickets::contracts(p, &verifier).await? {
        let status = mas_flow::status_in(p.space(), &verifier, space, &contract).await?;
        contracts.push(apart(status).1);
    }
    let json = json!({ "rev": open.rev, "tickets": open.tickets, "contracts": contracts });
    out.show(&json, || {
        let mut text = match open.tickets.is_empty() {
            true => "no ticket is open\n".into(),
            false => open.at(now()).to_string(),
        };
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
    };
    (tickets, status)
}
