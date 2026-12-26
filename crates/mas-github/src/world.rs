//! What the bridge reads in the space.

use std::sync::{Mutex, PoisonError};

use mas_core::Space;
use mas_trust::Verifier;
use mas_vocab::kinds::{FollowUp, IssueState, Job, JobState, Problem, Ticket, TrustPolicy};
use mas_vocab::{
    adopt, follow_up_counts, job_counts, roles, scan_pages, ticket_counts, GithubIssue, Kind,
    Typed, VocabError,
};
use tracing::debug;

use crate::Repository;

/// Tuples read at a time.
const PAGE: usize = 200;

/// A ticket that the bridge has made from an issue.
#[derive(Debug)]
pub(crate) struct Run {
    pub ticket: Typed<Ticket>,
    pub issue: GithubIssue,
    /// Id of the event by which somebody set the label.
    pub approval: u64,
}

impl Run {
    /// The ticket as one of the bridge's. It is given back if it is about none of these
    /// repositories, does not count, or if somebody wrote it by hand, which leaves no approval.
    pub fn of(
        ticket: Typed<Ticket>,
        repositories: &[Repository],
        verifier: &Verifier,
    ) -> Result<Run, Box<Typed<Ticket>>> {
        let approval = ticket.approval.as_deref().and_then(|a| a.parse().ok());
        match (issue_of(&ticket, repositories, verifier), approval) {
            (Some(issue), Some(approval)) => Ok(Run {
                ticket,
                issue,
                approval,
            }),
            _ => Err(Box::new(ticket)),
        }
    }
}

/// The issue whose name a ticket has, if it has a right to it. Owners can write tickets for their
/// realms under any name. For another realm than that of the repository, such a ticket is no
/// business of the issue.
pub(crate) fn issue_of(
    ticket: &Typed<Ticket>,
    repositories: &[Repository],
    verifier: &Verifier,
) -> Option<GithubIssue> {
    let issue = GithubIssue::of_ticket(&ticket.ticket)?;
    let repository = repositories.iter().find(|r| r.has(&issue))?;
    let counts = ticket.envelope.role == roles::BRIDGE
        || repository.realm() == ticket.realm && ticket_counts(verifier, ticket);
    counts.then_some(issue)
}

/// The tickets, and what has come of them.
#[derive(Debug)]
pub(crate) struct World {
    /// Later changes are events after this revision.
    pub rev: u64,
    /// The policies in force when it was read.
    pub verifier: Verifier,
    pub runs: Vec<Run>,
    /// All other tuples of kind `ticket`: their ids, names and dedup keys.
    others: Vec<(u64, Option<String>, Option<String>)>,
    /// Approvals of tickets for a repository that is not one of the bridge's any more, or has
    /// another name now.
    former: Vec<String>,
    /// Those that the bridge did not write, by hand for example.
    pub by_hand: Vec<Typed<Ticket>>,
    pub jobs: Vec<Typed<Job>>,
    pub follow_ups: Vec<Typed<FollowUp>>,
    /// Keys of the open problems that jobs have failed.
    problems: Vec<String>,
}

impl World {
    /// Reads the space, after teaching `verifier` the newest trust policy in it.
    pub async fn read(
        space: &(impl Space + ?Sized),
        name: &str,
        repositories: &[Repository],
        verifier: &Mutex<Verifier>,
    ) -> Result<World, VocabError> {
        let policies = scan_pages(space, &TrustPolicy::template_in(name), PAGE).await?;
        let verifier = {
            // An update takes effect completely or not at all.
            let mut verifier = verifier.lock().unwrap_or_else(PoisonError::into_inner);
            for (id, error) in adopt(&mut verifier, &policies.items) {
                debug!(id, %error, "ignored a trust policy");
            }
            verifier.clone()
        };
        // Before the jobs: if a ticket is done, so are the jobs that are read after it.
        let tickets = scan_pages(space, &Ticket::template_in(name), PAGE).await?;
        let mut world = World {
            rev: tickets.rev,
            verifier,
            runs: Vec::new(),
            others: Vec::new(),
            former: Vec::new(),
            by_hand: Vec::new(),
            jobs: Vec::new(),
            follow_ups: Vec::new(),
            problems: Vec::new(),
        };
        for m in tickets.malformed {
            let name = m.stored.tuple.get_str("ticket").map(str::to_owned);
            let key = m.stored.envelope.dedup.clone();
            world.others.push((m.stored.id(), name, key));
        }
        for ticket in tickets.items {
            match Run::of(ticket, repositories, &world.verifier) {
                Ok(run) => world.runs.push(run),
                Err(other) => {
                    let name = Some(other.ticket.clone());
                    let key = other.envelope.dedup.clone();
                    world.others.push((other.id(), name, key));
                    // The flow writes the successor of one that is done.
                    if [roles::BRIDGE, roles::FLOW].contains(&&*other.envelope.role) {
                        world.former.extend(other.approval.clone());
                    }
                    if ticket_counts(&world.verifier, &other) {
                        world.by_hand.push(*other);
                    }
                }
            }
        }
        world.jobs = scan_pages(space, &Job::template_in(name), PAGE)
            .await?
            .items;
        world.jobs.retain(job_counts);
        let failed = world.jobs.iter().filter(|j| j.state == JobState::Failed);
        let keys: Vec<String> = failed.map(Problem::job_failed).collect();
        if !keys.is_empty() {
            let open = Problem::template_in(name).state(IssueState::Open);
            let problems = scan_pages(space, &open, PAGE).await?.items;
            let problems = problems.into_iter().map(|p| p.item.key);
            world.problems = problems.filter(|key| keys.contains(key)).collect();
        }
        let follow_ups = scan_pages(space, &FollowUp::template_in(name), PAGE).await?;
        world.follow_ups = follow_ups.items;
        world.follow_ups.retain(follow_up_counts);
        world.follow_ups.sort_by_key(|f| f.number);
        Ok(world)
    }

    /// Whether a ticket was started by this approval already.
    pub fn is_used(&self, approval: u64) -> bool {
        self.runs.iter().any(|r| r.approval == approval)
            || self.former.contains(&approval.to_string())
    }

    /// Ids of the tuples that hold the name of a ticket and are not the bridge's.
    pub fn in_the_way(&self, ticket: &str) -> impl Iterator<Item = u64> + '_ {
        let ticket = Some(ticket.to_owned());
        let others = self.others.iter();
        others
            .filter(move |(_, name, key)| *name == ticket || *key == ticket)
            .map(|(id, ..)| *id)
    }

    /// The ticket of that name if it counts.
    pub fn ticket(&self, name: &str) -> Option<&Typed<Ticket>> {
        let runs = self.runs.iter().map(|r| &r.ticket);
        runs.chain(&self.by_hand).find(|t| t.ticket == name)
    }

    /// The jobs of a ticket in the order of their numbers.
    pub fn jobs_of(&self, ticket: &str) -> Vec<&Typed<Job>> {
        let mut jobs: Vec<_> = self.jobs.iter().filter(|j| j.ticket == ticket).collect();
        jobs.sort_by_key(|j| mas_vocab::job_number(&j.job));
        jobs
    }

    /// The key of the open problem that a job has failed. Closing it gives the job one more attempt.
    pub fn problem_of(&self, job: &Typed<Job>) -> Option<&str> {
        let key = Problem::job_failed(job);
        let mut problems = self.problems.iter();
        problems.find(|p| **p == key).map(String::as_str)
    }

    /// What was found with a ticket that it does not need itself.
    pub fn follow_ups_of(&self, ticket: &str) -> Vec<&Typed<FollowUp>> {
        let all = self.follow_ups.iter();
        all.filter(|f| f.ticket == ticket).collect()
    }
}
