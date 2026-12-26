//! From issues to tickets: which are started, and which are withdrawn.

use std::collections::BTreeSet;
use std::sync::PoisonError;
use std::time::Duration;

use chrono::TimeDelta;
use mas_core::{Constraint, EventKind, Space, Step, Template};
use mas_vocab::kinds::{Ticket, TicketState, Wants};
use mas_vocab::{split_run, transition, with_run, GithubIssue, Kind, StepExt, Typed};

use crate::account::Account;
use crate::bridge::{Pass, Place};
use crate::client::{Comment, Event, Issue};
use crate::config::same;
use crate::render::{self, mark};
use crate::show::Thread;
use crate::world::{issue_of, Run, World};
use crate::{Bridge, BridgeError, GithubError, Repository};

/// Passes in a row in which something has to seem so before the bridge takes it for true although
/// GitHub has no record of who did it.
const PERSISTS: u32 = 20;
/// Setting a label changes the issue, too, and GitHub may write that down a moment later than the
/// event.
const AT_ONCE: TimeDelta = TimeDelta::seconds(2);
/// Events read at a time.
const EVENTS: usize = 500;
/// Most bytes in the text of a ticket. It goes into tasks, too, and a tuple has a limit.
const MAX_TEXT: usize = 128 << 10;

/// What GitHub says about the issue of a ticket.
enum Look<'a> {
    Here(&'a Issue),
    /// Deleted, or moved to another repository.
    Gone,
    /// GitHub finds nothing. That can be so because the issue is now where the token does not
    /// reach, or because something is wrong at GitHub.
    Missing,
}

/// Whether a ticket is not wanted any more, and why.
enum Lapse {
    No,
    /// It looks like it, but there is no record of anybody saying so.
    Perhaps(&'static str),
    Yes(&'static str),
}

impl<S: Space> Bridge<S> {
    /// Withdraws and starts tickets for the issues of one repository.
    pub(crate) async fn take_in(
        &self,
        place: &mut Place<'_>,
        account: &Account,
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        for label in [&self.config.label, &self.config.answer_label] {
            let issues = self.github.labelled(&place.path, label).await?;
            let issues = issues.into_iter().map(|i| (i.number, i));
            place.labelled.extend(issues);
        }
        let running = world.runs.iter().filter(|r| r.is_running(place.repository));
        let running = running.map(|r| r.issue.number());
        let all: BTreeSet<u64> = place.labelled.keys().copied().chain(running).collect();
        for number in all {
            let result = self.look_at(place, number, account, world, pass).await;
            match pass.note(&format!("{}#{number}", place.repository), result)? {
                Some(seen) => drop(place.seen.insert(number, seen)),
                None => drop(place.unsure.insert(number)),
            }
            if self.github.is_silent() {
                return Err(BridgeError::Trouble(
                    "too many answers of GitHub were missing. The next pass tries again".into(),
                ));
            }
        }
        Ok(())
    }

    /// Withdraws the ticket of an issue if it is not wanted any more, and starts one if none is
    /// open. Returns the id of the newest event that it knows of.
    async fn look_at(
        &self,
        place: &Place<'_>,
        number: u64,
        account: &Account,
        world: &World,
        pass: &mut Pass,
    ) -> Result<u64, BridgeError> {
        let asked;
        let look = match place.labelled.get(&number) {
            Some(issue) => Look::Here(issue),
            // That it is not in the list is no proof, so it is asked for by itself.
            None => match self.github.issue(&place.path, number).await {
                Ok(issue) => {
                    asked = issue;
                    Look::Here(&asked)
                }
                Err(e) => self.missing(place, e).await?,
            },
        };
        let events = match look {
            Look::Here(_) => self.github.events(&place.path, number).await?,
            _ => Vec::new(),
        };
        let seen = events.iter().map(|e| e.id).max().unwrap_or(0);
        let mut is_running = false;
        let of_issue = |r: &&Run| r.is_running(place.repository) && r.issue.number() == number;
        for run in world.runs.iter().filter(of_issue) {
            let label = self.config.label_for(run.ticket.wants);
            let lapse = lapse(run, label, &look, &events);
            match self.confirmed(&run.ticket.ticket, lapse) {
                Some(why) => self.withdraw(run, why, pass).await?,
                None => is_running = true,
            }
        }
        let Look::Here(issue) = look else {
            return Ok(seen);
        };
        if is_running || !issue.is_open() {
            return Ok(seen);
        }
        if let Some((wants, approval)) = self.approval(issue, &events) {
            if !world.is_used(approval.id) {
                let thread = Thread::new(place, number, account, world, seen);
                self.start(thread, wants, approval, pass).await?;
            }
        }
        Ok(seen)
    }

    /// What it means that GitHub does not give an issue that has a ticket.
    async fn missing(&self, place: &Place<'_>, e: GithubError) -> Result<Look<'_>, BridgeError> {
        let look = match &e {
            GithubError::Deleted | GithubError::Moved(_) => Look::Gone,
            GithubError::NotFound => Look::Missing,
            _ => return Err(e.into()),
        };
        // The same is said if the repository has just got another name or is out of reach, or if
        // somebody has just turned its issues off.
        let name = place.repository.to_string();
        let repo = self.github.repository(&name).await?;
        match repo.full_name == place.path && repo.has_issues {
            true => Ok(look),
            false => Err(e.into()),
        }
    }

    /// The reason to withdraw a ticket if it is certain, or has seemed so for long enough.
    fn confirmed(&self, ticket: &str, lapse: Lapse) -> Option<&'static str> {
        let mut doubts = self.doubts.lock().unwrap_or_else(PoisonError::into_inner);
        let why = match lapse {
            Lapse::No => None,
            Lapse::Yes(why) => Some(why),
            Lapse::Perhaps(why) => {
                let times = doubts.entry(ticket.to_owned()).or_default();
                *times += 1;
                if *times < PERSISTS {
                    return None;
                }
                Some(why)
            }
        };
        doubts.remove(ticket);
        why
    }

    async fn withdraw(&self, run: &Run, why: &str, pass: &mut Pass) -> Result<(), BridgeError> {
        let ticket = &run.ticket;
        let new = ticket.with_state(TicketState::Withdrawn);
        // If somebody else changes it at this moment, the next pass looks again.
        let done = transition(&self.space, ticket, &new, Duration::ZERO).await?;
        if done.is_some() {
            pass.withdrawn.push(format!("{} ({why})", ticket.ticket));
        }
        Ok(())
    }

    /// The last time that somebody set one of the labels the issue has now, and what it asks for.
    fn approval<'a>(&self, issue: &Issue, events: &'a [Event]) -> Option<(Wants, &'a Event)> {
        let labels = [Wants::Code, Wants::Answer].map(|w| (w, self.config.label_for(w)));
        let there = labels.into_iter().filter(|(_, label)| issue.has(label));
        let newest = there.filter_map(|(wants, label)| {
            let set = events.iter().filter(|e| e.is("labeled", label));
            Some((wants, set.max_by_key(|e| e.id)?))
        });
        newest.max_by_key(|(_, e)| e.id)
    }

    /// Starts a ticket if the label was set by somebody who may, for the text that is there.
    async fn start(
        &self,
        mut thread: Thread<'_>,
        wants: Wants,
        approval: &Event,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        let Thread {
            place,
            number,
            account,
            world,
            ..
        } = thread;
        let issue = place.repository.issue(number)?;
        let label = self.config.label_for(wants);
        let approver = approval.actor.as_ref().map(|a| a.login.as_str());
        let Some(approver) = self.privileged(place, approver).await? else {
            let who = approver.unwrap_or("a deleted account");
            let why = format!("{issue}: {who}, who set the label {label}, has no right to");
            pass.ignored.push(why);
            return Ok(());
        };
        // Read again, so that the text is not older than the approval.
        let found = self.github.issue(&place.path, number).await?;
        if !found.is_open() || !found.has(label) {
            return Ok(());
        }
        let (past, last) = self.past(&issue, world).await?;
        if past.contains(&approval.id) {
            let why = "its ticket is gone. To start anew, take the label off and set it again";
            pass.ignored.push(format!("{issue}: {why}"));
            return Ok(());
        }
        // GitHub tells when an issue was changed last, but not what was changed.
        let author = found.user.as_ref().map(|u| u.login.as_str());
        let is_changed = found.updated_at > approval.created_at + AT_ONCE;
        // What the bridge has opened itself, nobody else can change without the permission. For an
        // App, GitHub does not say that.
        let is_own = author.is_some_and(|a| same(a, &account.login));
        if is_changed && !is_own && self.privileged(place, author).await?.is_none() {
            pass.ignored.push(format!(
                "{issue}: something was changed after the label {label} was set, perhaps the text by \
                 its author, who has no right to approve it. Take the label off and set it again"
            ));
            // Whoever set the label waits for something to happen, and does not see this.
            let mark = mark("changed", &format!("{}#{}", issue.ticket_id(), approval.id));
            thread.comments = self.github.comments(&place.path, number).await?;
            let text = render::changed(label, &mark);
            let done = self.say(&mut thread, &mark, &text, true).await;
            if thread.changed {
                pass.commented.push(issue.to_string());
            }
            return done;
        }
        let comments = self
            .comments_until(place, number, approval, account)
            .await?;
        let next = last.checked_add(1).ok_or_else(|| {
            BridgeError::Trouble("a ticket for it has the highest number there is".into())
        })?;
        let (title, body) = render::ticket_text(&found, &comments, MAX_TEXT);
        let ticket = Ticket {
            ticket: with_run(&issue.ticket_id(), next)?,
            realm: place.repository.realm().to_owned(),
            state: TicketState::Open,
            wants,
            title,
            body,
            url: Some(found.html_url),
            shown: Some(issue.to_string()),
            approved_by: Some(approver.to_owned()),
            approval: Some(approval.id.to_string()),
        };
        let mut step = Step::new();
        for id in world.in_the_way(&ticket.ticket) {
            step = step.take(Template::new(&self.config.space, Ticket::KIND).id(id));
        }
        let step = step.out_kind(&self.config.space, &ticket)?;
        // If another bridge was faster, its ticket has the key, and this step changes nothing.
        let done = self.space.step(&step, Duration::ZERO).await?;
        if done.is_some_and(|commit| commit.outs.iter().any(|out| out.created)) {
            pass.started.push(ticket.ticket);
        }
        Ok(())
    }

    /// The account if it may set labels.
    async fn privileged<'a>(
        &self,
        place: &Place<'_>,
        login: Option<&'a str>,
    ) -> Result<Option<&'a str>, BridgeError> {
        let Some(login) = login else {
            return Ok(None);
        };
        let may = self.github.may_label(&place.path, login).await?;
        Ok(may.then_some(login))
    }

    /// The approvals that have started a ticket for the issue, and the number of its last run, by
    /// the space's history: owners can take tickets away, and an approval counts once all the same.
    /// Another ticket of the same name would find the jobs of the first. That is also why the names
    /// of tickets that owners wrote by hand are not used again.
    async fn past(
        &self,
        issue: &GithubIssue,
        world: &World,
    ) -> Result<(BTreeSet<u64>, u32), BridgeError> {
        let is_same = |ticket: &Typed<Ticket>| {
            let whose = issue_of(ticket, &self.config.repositories, &world.verifier);
            whose.as_ref() == Some(issue)
        };
        let there = world.runs.iter().map(|r| &r.ticket).chain(&world.by_hand);
        let there = there.filter(|t| is_same(t));
        let mut last = there.map(|t| split_run(&t.ticket).1).max().unwrap_or(0);
        let mut approvals = BTreeSet::new();
        let prefix = Constraint::Prefix(issue.ticket_id());
        let template = Ticket::template_in(&self.config.space).ticket(prefix);
        let mut since = 0;
        loop {
            let batch = self
                .space
                .events(&template, since, EVENTS, Duration::ZERO)
                .await?;
            if batch.events.is_empty() {
                return Ok((approvals, last));
            }
            since = batch.next_rev;
            for event in batch.events {
                let Ok(ticket) = Typed::<Ticket>::try_from(event.tuple) else {
                    continue;
                };
                if event.kind != EventKind::Out || !is_same(&ticket) {
                    continue;
                }
                let approval = ticket.approval.as_deref();
                approvals.extend(approval.and_then(|a| a.parse::<u64>().ok()));
                last = last.max(split_run(&ticket.ticket).1);
            }
        }
    }

    /// The comments that belong to what was approved: by people who could have approved it
    /// themselves, up to then. What the bridge wrote about earlier runs is not among them.
    async fn comments_until(
        &self,
        place: &Place<'_>,
        number: u64,
        approval: &Event,
        account: &Account,
    ) -> Result<Vec<Comment>, BridgeError> {
        let mut comments = self.github.comments(&place.path, number).await?;
        comments
            .retain(|c| c.created_at <= approval.created_at && !render::is_own(c, &account.login));
        let authors: BTreeSet<String> = comments
            .iter()
            .filter_map(|c| c.user.as_ref().map(|u| u.login.clone()))
            .collect();
        let mut trusted = BTreeSet::new();
        for author in authors {
            if self.privileged(place, Some(&author)).await?.is_some() {
                trusted.insert(author);
            }
        }
        comments.retain(|c| c.user.as_ref().is_some_and(|u| trusted.contains(&u.login)));
        Ok(comments)
    }
}

impl Run {
    fn is_running(&self, repository: &Repository) -> bool {
        self.ticket.state == TicketState::Open && repository.has(&self.issue)
    }
}

/// Whether a ticket is still wanted. GitHub keeps a record of who closes an issue or sets and
/// takes off a label. Only what is in there is certain: a single answer can be out of date.
fn lapse(run: &Run, label: &str, look: &Look<'_>, events: &[Event]) -> Lapse {
    let issue = match look {
        Look::Here(issue) => issue,
        Look::Gone => return Lapse::Yes("the issue was deleted or moved"),
        Look::Missing => return Lapse::Perhaps("the issue cannot be found any more"),
    };
    let later = || events.iter().filter(|e| e.id > run.approval);
    let (is_off, is_closed) = ("the label was taken off", "the issue was closed");
    if later().any(|e| e.is("labeled", label)) {
        Lapse::Yes("the label was set again")
    } else if later().any(|e| e.is("unlabeled", label)) {
        Lapse::Yes(is_off)
    } else if later().any(|e| e.event == "closed") {
        // Also if it was opened again: whoever closed it has said that nothing is to be done.
        Lapse::Yes(is_closed)
    } else if !issue.has(label) {
        Lapse::Perhaps(is_off)
    } else if !issue.is_open() {
        Lapse::Perhaps(is_closed)
    } else {
        Lapse::No
    }
}
