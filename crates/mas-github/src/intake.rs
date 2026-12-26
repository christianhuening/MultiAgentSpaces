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
use crate::check::no_edits;
use crate::client::{Comment, Edit, Event, Issue};
use crate::render::{self, is_marked, mark};
use crate::show::Thread;
use crate::world::{issue_of, Run, World};
use crate::{Bridge, BridgeError, GithubError, Repository};

/// Passes in a row in which something has to seem so before the bridge takes it for true although
/// GitHub has no record of who did it.
const PERSISTS: u32 = 20;
/// Whoever sets a label has read the text before, but perhaps not what it was changed to in the
/// last moments.
const READING: TimeDelta = TimeDelta::seconds(60);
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

/// What a label leads to that somebody has set who may.
enum Start {
    Ticket(Box<Ticket>),
    /// It counts for nothing, for this reason.
    Void(&'static str),
    /// The next pass has to look again.
    Nothing,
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
            pass.note(&format!("{}#{number}", place.repository), result)?;
            if self.github.is_silent() {
                return Err(BridgeError::Trouble(
                    "too many answers of GitHub were missing. The next pass tries again".into(),
                ));
            }
        }
        Ok(())
    }

    /// Withdraws the ticket of an issue if it is not wanted any more, and starts one if none is
    /// open.
    async fn look_at(
        &self,
        place: &Place<'_>,
        number: u64,
        account: &Account,
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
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
            return Ok(());
        };
        if is_running || !issue.is_open() {
            return Ok(());
        }
        match self.approval(issue, &events) {
            Some((wants, approval)) if !world.is_used(approval.id) => {
                let thread = Thread::new(place, number, account);
                self.start(thread, wants, approval, world, pass).await
            }
            _ => Ok(()),
        }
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
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        let (place, number) = (thread.place, thread.number);
        let issue = place.repository.issue(number)?;
        let label = self.config.label_for(wants);
        let approver = approval.actor.as_ref().map(|a| a.login.as_str());
        let Some(approver) = self.privileged(place, approver).await? else {
            let who = approver.unwrap_or("a deleted account");
            let why = format!("{issue}: {who}, who set the label {label}, has no right to");
            pass.ignored.push(why);
            return Ok(());
        };
        // If the bridge has said that the label does not count, that stays so.
        let mark = mark("void", &format!("{}#{}", issue.ticket_id(), approval.id));
        thread.comments = self.github.comments(&place.path, number).await?;
        let account = &thread.account.login;
        let said = |c: &&Comment| is_marked(c.user.as_ref(), c.body.as_deref(), account, &mark);
        let said = thread.comments.iter().find(said);
        if let Some(text) = said.and_then(|c| c.body.as_deref()) {
            pass.ignored
                .push(format!("{issue}: {}", render::void_in_log(text)));
            return Ok(());
        }
        let ticket = self.ticket(&thread, wants, approval, approver, world);
        let why = match ticket.await? {
            Start::Nothing => return Ok(()),
            Start::Void(why) => why,
            Start::Ticket(ticket) => return self.put_out(&ticket, world, pass).await,
        };
        let text = render::void(label, why, &mark);
        pass.ignored
            .push(format!("{issue}: {}", render::void_in_log(&text)));
        // Whoever set the label waits for something to happen, and does not see the log.
        let done = self.say(&mut thread, &mark, &text, true).await;
        if thread.changed {
            pass.commented.push(issue.to_string());
        }
        done
    }

    /// The ticket for an issue as it is now, if that is what was approved.
    async fn ticket(
        &self,
        thread: &Thread<'_>,
        wants: Wants,
        approval: &Event,
        approver: &str,
        world: &World,
    ) -> Result<Start, BridgeError> {
        let (place, number) = (thread.place, thread.number);
        let issue = place.repository.issue(number)?;
        let (past, last) = self.past(&issue, world).await?;
        if past.contains(&approval.id) {
            // Another bridge can have started it just now.
            let is_there = self.read().await?.is_used(approval.id);
            return Ok(match is_there {
                true => Start::Nothing,
                false => Start::Void(render::GONE),
            });
        }
        let next = last.checked_add(1).ok_or_else(|| {
            BridgeError::Trouble("a ticket for it has the highest number there is".into())
        })?;
        // First the texts, and then who has changed them, so that nobody can do so in between.
        let found = self.github.shown_issue(&place.path, number).await?;
        let comments = self.comments_until(thread, approval).await?;
        let ids = comments.iter().map(|c| c.node_id.as_str());
        let ids: Vec<&str> = [found.node_id.as_str()].into_iter().chain(ids).collect();
        let edits = self.github.edits(&ids).await.map_err(|e| match e {
            GithubError::Refused { .. } => BridgeError::Trouble(no_edits(&e)),
            _ => e.into(),
        })?;
        let events = self.github.events(&place.path, number).await?;
        let newest = self.approval(&found, &events).map(|(_, e)| e.id);
        if !found.is_open() || newest != Some(approval.id) {
            return Ok(Start::Nothing);
        }
        let is_late = |at| approval.created_at.signed_duration_since(at) < READING;
        let mut edits = edits.iter();
        let edited = edits.next().filter(|e| e.at.is_some_and(is_late));
        let is_renamed = |e: &&Event| e.event == "renamed" && is_late(e.created_at);
        let renamed = events.iter().filter(is_renamed);
        let renamed = renamed.map(|e| e.actor.as_ref().map(|a| a.login.clone()));
        for who in edited.map(Edit::by).into_iter().chain(renamed) {
            if self.privileged(place, who.as_deref()).await?.is_none() {
                return Ok(Start::Void(render::CHANGED));
            }
        }
        // Comments of maintainers, unless somebody else has changed them.
        let mut kept = Vec::new();
        for (comment, edit) in comments.into_iter().zip(edits) {
            let by = edit.by();
            if edit.at.is_none() || self.privileged(place, by.as_deref()).await?.is_some() {
                kept.push(comment);
            }
        }
        let Some((title, body)) = render::ticket_text(&found, &kept, MAX_TEXT) else {
            return Ok(Start::Void(render::NOT_SHOWN));
        };
        Ok(Start::Ticket(Box::new(Ticket {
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
        })))
    }

    /// Puts a new ticket into the space, in the place of whatever has its name there.
    async fn put_out(
        &self,
        ticket: &Ticket,
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        let mut step = Step::new();
        for id in world.in_the_way(&ticket.ticket) {
            step = step.take(Template::new(&self.config.space, Ticket::KIND).id(id));
        }
        let step = step.out_kind(&self.config.space, ticket)?;
        // If another bridge was faster, its ticket has the key, and this step changes nothing.
        let done = self.space.step(&step, Duration::ZERO).await?;
        if done.is_some_and(|commit| commit.outs.iter().any(|out| out.created)) {
            pass.started.push(ticket.ticket.clone());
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
    /// Another ticket of the same name would find the jobs of the first.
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
        thread: &Thread<'_>,
        approval: &Event,
    ) -> Result<Vec<Comment>, BridgeError> {
        let (place, account) = (thread.place, &thread.account.login);
        let comments = self.github.shown_comments(&place.path, thread.number);
        let mut comments = comments.await?;
        comments.retain(|c| c.created_at <= approval.created_at && !render::is_own(c, account));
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
