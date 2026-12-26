//! From tickets to issues: follow-ups get one, and the issue of a ticket says where it stands.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use mas_core::{Envelope, Space};
use mas_vocab::kinds::{FollowUp, FollowUpState, JobState, TicketState, Wants};
use mas_vocab::{scan_kind, transition, Kind, Typed};

use crate::bridge::{wrong_account, Pass, Place};
use crate::client::{Comment, Issue, User};
use crate::config::same;
use crate::render::{self, has_mark, is_marked, mark};
use crate::text;
use crate::world::{Run, World};
use crate::{Bridge, BridgeError, GithubError};

/// How long a ticket that is over is looked at. Its jobs still change for a moment, and the bridge
/// may have been away.
const SHOWN_FOR: TimeDelta = TimeDelta::days(7);
/// How far the clocks of the space and of GitHub may be apart.
const CLOCKS: TimeDelta = TimeDelta::days(1);

impl<S: Space> Bridge<S> {
    /// Opens an issue for each follow-up in one of the repositories that has none yet.
    pub(crate) async fn file_follow_ups(
        &self,
        places: &[Place<'_>],
        account: &str,
        world: &mut World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        for place in places {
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
        account: &str,
        world: &World,
        pass: &mut Pass,
    ) -> Result<Option<Typed<FollowUp>>, BridgeError> {
        let mark = mark("follow-up", &follow_up.key());
        let mut there = issues
            .iter()
            .filter(|i| is_marked(i.user.as_ref(), i.body.as_deref(), account, &mark));
        let opened;
        let issue = match there.next() {
            Some(issue) => issue,
            None => {
                let ticket = world.ticket(&follow_up.ticket).map(|t| &t.item);
                let body = render::follow_up(&self.config, follow_up, ticket, &mark);
                let title = text::title(&follow_up.title);
                opened = self.github.create_issue(&place.path, &title, &body).await?;
                check_author(opened.user.as_ref(), account)?;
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
        account: &str,
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        let now = Utc::now();
        for place in places {
            for run in &world.runs {
                let number = run.issue.number();
                let is_labelled = place.labelled.contains_key(&number);
                let is_due = match run.ticket.state {
                    TicketState::Open => true,
                    TicketState::Done if is_labelled => true,
                    _ => now - written_at(&run.ticket.envelope) < SHOWN_FOR,
                };
                // A comment is a change to the issue. If the label was set again and the ticket for
                // that could not be started yet, it would look as if the text had been changed.
                let is_unsure = place.unsure.contains(&number);
                if !place.repository.has(&run.issue) || !is_due || is_unsure {
                    continue;
                }
                let shown = self.show(place, run, account, world, pass).await;
                pass.note(&run.issue, shown)?;
            }
        }
        Ok(())
    }

    async fn show(
        &self,
        place: &Place<'_>,
        run: &Run,
        account: &str,
        world: &World,
        pass: &mut Pass,
    ) -> Result<(), BridgeError> {
        let (ticket, number) = (&run.ticket, run.issue.number());
        let comments = match self.github.comments(&place.path, number).await {
            Ok(comments) => comments,
            // Nobody is left to tell. If the ticket is open, `take_in` sees to it.
            Err(GithubError::NotFound | GithubError::Deleted | GithubError::Moved(_)) => {
                return Ok(())
            }
            Err(e) => return Err(e.into()),
        };
        let mut thread = Thread {
            place,
            number,
            account,
            comments,
            changed: false,
        };
        let done = self.write_about(&mut thread, run, world).await;
        if thread.changed {
            pass.commented.push(run.issue.to_string());
        }
        done?;
        let is_labelled = place.labelled.contains_key(&number);
        if ticket.state == TicketState::Done && is_labelled && self.may_close(place, run).await? {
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
        if ticket.state == TicketState::Open {
            for job in jobs.iter().filter(|j| j.state == JobState::Failed) {
                let mark = mark("failed", &format!("{}#{}", job.key(), job.id()));
                let text = render::failure(&self.config, ticket, job, &mark);
                self.say(thread, &mark, &text, true).await?;
            }
        }
        if ticket.state == TicketState::Done && ticket.wants == Wants::Answer {
            let result = jobs.first().and_then(|j| j.result.as_ref());
            if let Some(result) = result {
                let mark = mark("answer", &ticket.ticket);
                let text = render::answer(&result.summary, &mark);
                self.say(thread, &mark, &text, true).await?;
            }
        }
        let follow_ups = world.follow_ups_of(&ticket.ticket);
        let text = render::status(&self.config, ticket, &jobs, &follow_ups);
        // Whoever took the label off again at once need not be told anything.
        let is_news = ticket.state != TicketState::Withdrawn;
        let mark = mark("status", &ticket.ticket);
        self.say(thread, &mark, &text, is_news).await
    }

    /// Sees to it that there is exactly one comment with this mark, and that it says this. If
    /// there is none, it is written only with `create`.
    async fn say(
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
        let marked = |c: &&Comment| is_marked(c.user.as_ref(), c.body.as_deref(), account, mark);
        let mut own = thread.comments.iter().filter(marked);
        let Some(first) = own.next() else {
            if !create {
                return Ok(());
            }
            // People can copy a mark, but they are no Apps. So this is the bridge, under another
            // name than the one entered.
            let similar = |c: &&Comment| has_mark(c.body.as_deref(), mark);
            let authors = thread.comments.iter().filter(similar);
            let mut authors = authors.filter_map(|c| c.user.as_ref());
            if let Some(bot) = authors.find(|u| u.is_bot()) {
                return Err(wrong_account(&bot.login, account));
            }
            let new = self.github.create_comment(&place.path, number, text);
            let new = new.await?;
            thread.changed = true;
            return check_author(new.user.as_ref(), account);
        };
        // Two bridges at the same time have both found none.
        for other in own {
            self.github.delete_comment(&place.path, other.id).await?;
            thread.changed = true;
        }
        if !says(first.body.as_deref().unwrap_or_default(), text) {
            self.github
                .edit_comment(&place.path, first.id, text)
                .await?;
            thread.changed = true;
        }
        Ok(())
    }

    /// Whether an issue may be closed for a ticket that is done: once, and only if nobody has set
    /// the label again meanwhile. Who opens it again afterwards has a reason.
    async fn may_close(&self, place: &Place<'_>, run: &Run) -> Result<bool, BridgeError> {
        let label = self.config.label_for(run.ticket.wants);
        let number = run.issue.number();
        let events = self.github.events(&place.path, number).await?;
        let mut later = events.iter().filter(|e| e.id > run.approval);
        Ok(!later
            .any(|e| e.event == "closed" || e.is("labeled", label) || e.is("unlabeled", label)))
    }
}

/// The comments on an issue.
struct Thread<'a> {
    place: &'a Place<'a>,
    number: u64,
    account: &'a str,
    comments: Vec<Comment>,
    changed: bool,
}

/// Whether what GitHub has is what was sent. It may have dropped white space at the end of lines.
fn says(there: &str, text: &str) -> bool {
    let lines = |text: &str| -> Vec<String> {
        let lines = text.trim_end().lines();
        lines.map(|line| line.trim_end().to_owned()).collect()
    };
    lines(there) == lines(text)
}

/// Whether something new is by the account that the bridge looks for.
fn check_author(author: Option<&User>, account: &str) -> Result<(), BridgeError> {
    match author {
        Some(user) if !same(&user.login, account) => Err(wrong_account(&user.login, account)),
        _ => Ok(()),
    }
}

/// By the clock of the space.
fn written_at(envelope: &Envelope) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(envelope.created_at.0).unwrap_or_default()
}
