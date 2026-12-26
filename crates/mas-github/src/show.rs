//! From tickets to issues: follow-ups get one, and the issue of a ticket says where it stands.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use mas_core::{Envelope, Space};
use mas_vocab::kinds::{FollowUp, FollowUpState, JobState, Ticket, TicketState, Wants};
use mas_vocab::{scan_kind, transition, Kind, Typed};

use crate::account::Account;
use crate::bridge::{Pass, Place};
use crate::client::{Comment, Issue};
use crate::render::{self, has_mark, is_marked, mark, mark_of_all};
use crate::text;
use crate::world::{Run, World};
use crate::{Bridge, BridgeError};

/// How long a ticket that is over is looked at. Its jobs still change for a moment, and the bridge
/// may have been away.
const SHOWN_FOR: TimeDelta = TimeDelta::days(7);
/// How far the clocks of the space and of GitHub may be apart.
const CLOCKS: TimeDelta = TimeDelta::days(1);
/// Most problems with a ticket that get a comment at the same time. Everybody in the space can
/// raise them.
const PROBLEMS: usize = 5;

impl<S: Space> Bridge<S> {
    /// Opens an issue for each follow-up in one of the repositories that has none yet.
    pub(crate) async fn file_follow_ups(
        &self,
        places: &[Place<'_>],
        account: &Account,
        world: &mut World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        for place in places {
            self.github.next_repository();
            let is_wanted = |f: &&Typed<FollowUp>| {
                let ticket = world.ticket(&f.ticket);
                f.state == FollowUpState::Wanted
                    && f.realm == place.repository.realm()
                    && !ticket.is_some_and(|t| t.state == TicketState::Withdrawn)
            };
            let wanted: Vec<_> = world.follow_ups.iter().filter(is_wanted).cloned().collect();
            let Some(first) = wanted.iter().map(|f| written_at(&f.envelope)).min() else {
                continue;
            };
            // Those there are, in case an earlier pass got only half way.
            let issues = self.github.issues_since(&place.path, first - CLOCKS).await;
            let what = format!("follow-ups in {}", place.repository);
            let Some(issues) = pass.note(&what, issues.map_err(Into::into))? else {
                continue;
            };
            for follow_up in wanted {
                let filed = self
                    .file(place, &follow_up, &issues, account, world, pass)
                    .await;
                let what = format!("follow-up {}", follow_up.key());
                if let Some(Some(filed)) = pass.note(&what, filed)? {
                    world.follow_ups.retain(|f| f.id() != follow_up.id());
                    world.follow_ups.push(filed);
                    world.follow_ups.sort_by_key(|f| f.number);
                }
            }
        }
        Ok(())
    }

    /// Finds or opens the issue for one follow-up and records it. `None` if the follow-up has
    /// changed meanwhile.
    async fn file(
        &self,
        place: &Place<'_>,
        follow_up: &Typed<FollowUp>,
        issues: &[Issue],
        account: &Account,
        world: &World,
        pass: &mut Pass,
    ) -> Result<Option<Typed<FollowUp>>, BridgeError> {
        let mark = mark("follow-up", &follow_up.key());
        let mut there = issues
            .iter()
            .filter(|i| is_marked(i.user.as_ref(), i.body.as_deref(), &account.login, &mark));
        let opened;
        let issue = match there.next() {
            Some(issue) => issue,
            None => {
                let similar = issues.iter().filter(|i| has_mark(i.body.as_deref(), &mark));
                account.check_similar(similar.map(|i| i.user.as_ref()))?;
                let ticket = world.ticket(&follow_up.ticket).map(|t| &t.item);
                let body = render::follow_up(&self.config, follow_up, ticket, &mark);
                let title = text::title(&follow_up.title);
                opened = self.github.create_issue(&place.path, &title, &body).await?;
                account.check_author(opened.user.as_ref())?;
                &opened
            }
        };
        for other in there.filter(|i| i.is_open()) {
            self.drop_duplicate(place, other).await?;
        }
        let new = FollowUp {
            state: FollowUpState::Filed,
            url: Some(issue.html_url.clone()),
            ..follow_up.item.clone()
        };
        if let Some(commit) = transition(&self.space, follow_up, &new, Duration::ZERO).await? {
            pass.filed.push(issue.html_url.clone());
            let filed = commit.outs.into_iter().next();
            return Ok(filed.and_then(|out| out.tuple.try_into().ok()));
        }
        // Another bridge at the same time, or the ticket was withdrawn. An issue that nobody has
        // labelled does no harm, but there should not be two.
        let template = FollowUp::template_in(&self.config.space)
            .ticket(&follow_up.ticket)
            .number(follow_up.number)
            .state(FollowUpState::Filed);
        let filed = scan_kind(&self.space, &template, 1).await?.items.pop();
        let is_other = |f: &Typed<FollowUp>| f.url.as_ref() != Some(&issue.html_url);
        if filed.as_ref().is_some_and(is_other) {
            self.drop_duplicate(place, issue).await?;
        }
        Ok(filed)
    }

    async fn drop_duplicate(&self, place: &Place<'_>, issue: &Issue) -> Result<(), BridgeError> {
        let done = self
            .github
            .close_issue(&place.path, issue.number, "not_planned");
        Ok(done.await?)
    }

    /// Brings the comments of all tickets up to date and closes the issues of those that are done.
    pub(crate) async fn show_all(
        &self,
        places: &[Place<'_>],
        account: &Account,
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        let now = Utc::now();
        for place in places {
            self.github.next_repository();
            for run in &world.runs {
                let is_due = run.ticket.state == TicketState::Open
                    || now - written_at(&run.ticket.envelope) < SHOWN_FOR;
                if !place.repository.has(&run.issue) || !is_due {
                    continue;
                }
                let shown = self.show(place, run, account, world, pass).await;
                pass.note(&run.issue, shown)?;
                if self.github.is_silent() {
                    break;
                }
            }
        }
        Ok(())
    }

    async fn show(
        &self,
        place: &Place<'_>,
        run: &Run,
        account: &Account,
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        let (ticket, number) = (&run.ticket, run.issue.number());
        let comments = match ticket.state {
            TicketState::Open => self.github.comments(&place.path, number).await,
            _ => self.github.comments_of_old(&place.path, number).await,
        };
        let mut thread = Thread::new(place, number, account);
        thread.comments = match comments {
            Ok(comments) => comments,
            // Nobody is left to tell. If the ticket is open, `take_in` sees to it.
            Err(e) if e.is_gone() => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let done = self.write_about(&mut thread, run, world).await;
        if thread.changed {
            pass.commented.push(run.issue.to_string());
        }
        done?;
        let label = self.config.label_for(ticket.wants);
        let is_labelled = place.labelled.get(&number).is_some_and(|i| i.has(label));
        if ticket.state == TicketState::Done
            && is_labelled
            && self.may_close(place, run, world).await?
        {
            self.github
                .close_issue(&place.path, number, "completed")
                .await?;
            pass.closed.push(run.issue.to_string());
        }
        Ok(())
    }

    /// Writes all that there is to say about a ticket. What people should be notified of has a
    /// comment of its own, as changing one notifies nobody.
    async fn write_about(
        &self,
        thread: &mut Thread<'_>,
        run: &Run,
        world: &World,
    ) -> Result<(), BridgeError> {
        let ticket = &run.ticket;
        let jobs = world.jobs_of(&ticket.ticket);
        // Marks of the comments about what waits for a person.
        let mut waiting = Vec::new();
        if ticket.state == TicketState::Open {
            for job in jobs.iter().filter(|j| j.state == JobState::Failed) {
                let mark = mark("failed", &format!("{}#{}", job.key(), job.id()));
                let problem = world.problem_of(job);
                let text = render::failure(&self.config, ticket, job, problem, &mark);
                self.say(thread, &mark, &text, true).await?;
                waiting.push(mark);
            }
            for (i, problem) in world.problems_with(&ticket.ticket).enumerate() {
                let mark = mark("problem", &problem.key);
                let text = render::problem(problem, &mark);
                self.say(thread, &mark, &text, i < PROBLEMS).await?;
                waiting.push(mark);
            }
        }
        if ticket.state == TicketState::Done && ticket.wants == Wants::Answer {
            let result = jobs.first().and_then(|j| j.result.as_ref());
            if let Some(result) = result {
                let mark = mark("answer", &ticket.ticket);
                let label = &self.config.answer_label;
                let text = render::answer(&result.summary, label, &mark);
                self.say(thread, &mark, &text, true).await?;
            }
        }
        let text = render::status(&self.config, world, ticket);
        // Whoever took the label off again at once need not be told anything.
        let is_news = ticket.state != TicketState::Withdrawn;
        let mark = mark("status", &ticket.ticket);
        self.say(thread, &mark, &text, is_news).await?;
        self.settle(thread, ticket, &waiting).await
    }

    /// Changes the comments about what has waited for a person and does not any more. `waiting`
    /// has the marks of the others.
    async fn settle(
        &self,
        thread: &mut Thread<'_>,
        ticket: &Ticket,
        waiting: &[String],
    ) -> Result<(), BridgeError> {
        let whats: &[&str] = match ticket.state {
            // The comment about a job asks for the label to be taken off, which withdraws the
            // ticket, and for more after that.
            TicketState::Withdrawn => &["problem"],
            _ => &["failed", "problem"],
        };
        let account = &thread.account.login;
        let ticket = format!("{}/", ticket.ticket);
        let all: Vec<_> = whats.iter().map(|w| mark_of_all(w, &ticket)).collect();
        let is_about =
            |c: &&Comment, mark: &str| is_marked(c.user.as_ref(), c.body.as_deref(), account, mark);
        let comments = thread.comments.iter();
        let own = comments.filter(|c| all.iter().any(|mark| is_about(c, mark)));
        let over = own.filter(|c| !waiting.iter().any(|mark| is_about(c, mark)));
        let texts = over.filter_map(|c| Some((c.id, render::settled(c.body.as_deref()?)?)));
        for (id, text) in texts.collect::<Vec<_>>() {
            self.github
                .edit_comment(&thread.place.path, id, &text)
                .await?;
            thread.changed = true;
        }
        Ok(())
    }

    /// Sees to it that there is exactly one comment with this mark, and that it says this. If
    /// there is none, it is written only with `create`.
    pub(crate) async fn say(
        &self,
        thread: &mut Thread<'_>,
        mark: &str,
        text: &str,
        create: bool,
    ) -> Result<(), BridgeError> {
        let Thread {
            place,
            number,
            account,
            ..
        } = *thread;
        let marked =
            |c: &&Comment| is_marked(c.user.as_ref(), c.body.as_deref(), &account.login, mark);
        let mut own = thread.comments.iter().filter(marked);
        let Some(first) = own.next() else {
            if !create {
                return Ok(());
            }
            let similar = |c: &&Comment| has_mark(c.body.as_deref(), mark);
            let authors = thread.comments.iter().filter(similar);
            account.check_similar(authors.map(|c| c.user.as_ref()))?;
            let new = self.github.create_comment(&place.path, number, text);
            let new = new.await?;
            thread.changed = true;
            return account.check_author(new.user.as_ref());
        };
        let first_id = first.id;
        // Two bridges at the same time have both found none.
        let surplus: Vec<u64> = own.map(|c| c.id).collect();
        let is_old = !says(first.body.as_deref().unwrap_or_default(), text);
        for id in surplus {
            self.github.delete_comment(&place.path, id).await?;
            thread.changed = true;
        }
        if is_old {
            self.github
                .edit_comment(&place.path, first_id, text)
                .await?;
            thread.changed = true;
        }
        Ok(())
    }

    /// Whether an issue may be closed for a ticket that is done: once, and only if nobody has set
    /// the label again meanwhile, nor the other one, which asks for something else. Who opens it
    /// again afterwards has a reason.
    async fn may_close(
        &self,
        place: &Place<'_>,
        run: &Run,
        world: &World,
    ) -> Result<bool, BridgeError> {
        let is_open = |r: &Run| r.issue == run.issue && r.ticket.state == TicketState::Open;
        if world.runs.iter().any(is_open) {
            return Ok(false);
        }
        let number = run.issue.number();
        let label = self.config.label_for(run.ticket.wants);
        let labels = [&self.config.label, &self.config.answer_label];
        let issue = place.labelled.get(&number);
        let is_there = |other: &String| other != label && issue.is_some_and(|i| i.has(other));
        let others: Vec<_> = labels.into_iter().filter(|l| is_there(l)).collect();
        let events = self.github.events(&place.path, number).await?;
        let mut later = events.iter().filter(|e| e.id > run.approval);
        Ok(!later.any(|e| {
            e.event == "closed"
                || e.is("labeled", label)
                || e.is("unlabeled", label)
                || others.iter().any(|other| e.is("labeled", other))
        }))
    }
}

/// The comments on an issue.
pub(crate) struct Thread<'a> {
    pub place: &'a Place<'a>,
    pub number: u64,
    pub account: &'a Account,
    pub comments: Vec<Comment>,
    /// Whether the bridge has changed anything.
    pub changed: bool,
}

impl<'a> Thread<'a> {
    /// Without comments yet.
    pub fn new(place: &'a Place<'a>, number: u64, account: &'a Account) -> Self {
        Thread {
            place,
            number,
            account,
            comments: Vec::new(),
            changed: false,
        }
    }
}

/// Whether what GitHub has is what was sent. It may have dropped white space at the end of lines.
fn says(there: &str, text: &str) -> bool {
    let lines = |text: &str| -> Vec<String> {
        let lines = text.trim_end().lines();
        lines.map(|line| line.trim_end().to_owned()).collect()
    };
    lines(there) == lines(text)
}

/// By the clock of the space.
fn written_at(envelope: &Envelope) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(envelope.created_at.0).unwrap_or_default()
}
