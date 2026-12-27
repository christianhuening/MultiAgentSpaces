//! What the bridge reads in the space.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use mas_core::Space;
use mas_trust::Verifier;
use mas_vocab::kinds::{
    FollowUp, IssueState, Job, Patch, Problem, Realm, Task, Ticket, TicketState, TrustPolicy,
    VerifyRequest, Wants,
};
use mas_vocab::{
    adopt, follow_up_counts, is_passing, job_counts, newest_policy, roles, scan_pages, task_counts,
    ticket_counts, written_by_owner, GithubIssue, Kind, Typed, VocabError, JOB_FAILED,
};
use tracing::debug;

use crate::Repository;

/// Tuples read at a time.
const PAGE: usize = 200;
/// Longest key of a problem that is looked at. Keys are made of at most two names and a few words,
/// but everybody in the space can choose one.
const MAX_KEY: usize = 600;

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

/// The issue whose name a ticket has, if it has a right to it. Owners can write tickets under any
/// name, but only those count by which the owner of a realm withdraws one of its own.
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
    /// Those for tickets that somebody works on or can take.
    tasks: Vec<Typed<Task>>,
    /// Those for tickets that a merge actor has yet to decide on.
    patches: Vec<Typed<Patch>>,
    /// The runs that these still wait for.
    requests: Vec<Typed<VerifyRequest>>,
    /// The open ones about open tickets, one for each key. Those by agents come last: they can say
    /// anything under any key.
    problems: Vec<Typed<Problem>>,
    /// Realms whose tickets cannot be started, and what they lack.
    lacking: Vec<(String, Lack)>,
}

/// What an owner has to do before a ticket for a realm can be started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lack {
    /// To declare the realm.
    Realm,
    /// To publish a policy, without which no code is taken.
    Policy,
}

/// What is under way for an open job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activity {
    /// Nobody has its task.
    Free,
    /// An agent has it.
    Working,
    /// No merge actor has the patch yet, or no runner has begun with its tests.
    HandedIn,
    /// The patch is tested, or a merge actor looks at what has come of that.
    Judged,
    /// The patch waits for a person, as there is a problem with the tests of the realm.
    Stuck,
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
            tasks: Vec::new(),
            patches: Vec::new(),
            requests: Vec::new(),
            problems: Vec::new(),
            lacking: Vec::new(),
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
        let follow_ups = scan_pages(space, &FollowUp::template_in(name), PAGE).await?;
        world.follow_ups = follow_ups.items;
        world.follow_ups.retain(follow_up_counts);
        world.follow_ups.sort_by_key(|f| f.number);
        Ok(world)
    }

    /// Reads what is under way for the open tickets, and what keeps them from getting on. Until
    /// then nothing is.
    pub async fn read_progress(
        &mut self,
        space: &(impl Space + ?Sized),
        name: &str,
    ) -> Result<(), VocabError> {
        let open = self.runs.iter().map(|r| &r.ticket);
        let open: Vec<&Ticket> = open
            .filter(|t| t.state == TicketState::Open)
            .map(|t| &t.item)
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        // In this order, as a patch takes the place of its task.
        let mut tasks = scan_pages(space, &Task::template_in(name), PAGE).await?;
        tasks.items.retain(|t| {
            t.role.is_for_ticket() && !t.envelope.dead && task_counts(&self.verifier, t)
        });
        self.tasks = tasks.items;
        let mut patches = scan_pages(space, &Patch::template_in(name), PAGE).await?;
        patches.items.retain(|p| p.role.is_for_ticket());
        self.patches = patches.items;
        let mut requests = scan_pages(space, &VerifyRequest::template_in(name), PAGE).await?;
        requests.items.retain(|r| r.role.is_for_ticket());
        self.requests = requests.items;

        let problems = Problem::template_in(name).state(IssueState::Open);
        let mut problems = scan_pages(space, &problems, PAGE).await?.items;
        problems.retain(|p| {
            let ticket = p.key.split_once('/').map(|(ticket, _)| ticket);
            p.key.len() <= MAX_KEY && open.iter().any(|t| Some(&*t.ticket) == ticket)
        });
        problems.sort_by_key(|p| (p.envelope.role == roles::AGENT, p.id()));
        let mut keys = BTreeSet::new();
        problems.retain(|p| keys.insert(p.key.clone()));
        self.problems = problems;

        let mut lacking = BTreeMap::new();
        for ticket in open {
            let is_known = lacking.contains_key(&ticket.realm);
            if !is_known && !self.jobs.iter().any(|j| j.ticket == ticket.ticket) {
                let lack = lack_of(space, name, &self.verifier, &ticket.realm).await?;
                lacking.insert(ticket.realm.clone(), lack);
            }
        }
        let lacking = lacking.into_iter();
        self.lacking = lacking.filter_map(|(r, l)| Some((r, l?))).collect();
        Ok(())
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
        problems.find(|p| p.key == key).map(|p| p.key.as_str())
    }

    /// The open problems with a ticket, but for those that say that a job has failed: the job says
    /// so itself.
    pub fn problems_with<'a>(
        &'a self,
        ticket: &'a str,
    ) -> impl Iterator<Item = &'a Typed<Problem>> {
        self.problems.iter().filter(move |p| {
            let parts = p.key.split_once('/');
            parts.is_some_and(|(of, slug)| of == ticket && !slug.starts_with(JOB_FAILED))
        })
    }

    /// What is under way for an open job.
    pub fn activity(&self, job: &Job) -> Activity {
        let job_is = |ticket: &str, number: &str, realm: &str| {
            (ticket, number, realm) == (&*job.ticket, &*job.job, &*job.realm)
        };
        let mut tasks = self.tasks.iter();
        if let Some(task) = tasks.find(|t| job_is(&t.contract, &t.target, &t.realm)) {
            return match task.envelope.lease {
                Some(_) => Activity::Working,
                None => Activity::Free,
            };
        }
        let mut patches = self.patches.iter();
        // The space has given up those of another role, and they stay.
        let patch =
            patches.find(|p| p.role == job.role && job_is(&p.contract, &p.target, &p.realm));
        let Some(patch) = patch else {
            // The flow rules are about to go on.
            return Activity::Free;
        };
        let problems = self.problems_with(&job.ticket);
        let problems = problems.filter(|p| is_with_tests_of(p, &job.realm));
        let problems: Vec<_> = problems.collect();
        // While runs are out, a merge actor holds the patch only from time to time, to see whether
        // they are through. They stay out meanwhile.
        let requests = self.requests.iter();
        let mut requests =
            requests.filter(|r| r.role == job.role && job_is(&r.contract, &r.target, &r.realm));
        let held = |r: &Typed<VerifyRequest>| r.envelope.lease.is_some();
        let is_run = match requests.next() {
            // They wait for a person to see to the runner, however often it tries.
            _ if problems.iter().any(|p| is_passing(p)) => return Activity::Stuck,
            Some(first) => held(first) || requests.any(held),
            // What the runs that are through have shown.
            None if !problems.is_empty() => return Activity::Stuck,
            None => patch.envelope.lease.is_some(),
        };
        match is_run {
            true => Activity::Judged,
            false => Activity::HandedIn,
        }
    }

    /// Why an open ticket without a job cannot be started, if so.
    pub fn lack_of(&self, ticket: &Ticket) -> Option<Lack> {
        let mut lacking = self.lacking.iter();
        let (_, lack) = lacking.find(|(realm, _)| *realm == ticket.realm)?;
        let needs_policy = ticket.wants == Wants::Code;
        Some(*lack).filter(|lack| needs_policy || *lack == Lack::Realm)
    }

    /// What was found with a ticket that it does not need itself.
    pub fn follow_ups_of(&self, ticket: &str) -> Vec<&Typed<FollowUp>> {
        let all = self.follow_ups.iter();
        all.filter(|f| f.ticket == ticket).collect()
    }
}

/// Whether a problem is with the tests of a realm, so that no patch gets on there: the merge actor
/// calls it `<ticket>/<what>:<realm>`, with a number after it if there can be several.
fn is_with_tests_of(problem: &Problem, realm: &str) -> bool {
    let of = problem.slug().and_then(|slug| slug.split_once(':'));
    let rest = of.and_then(|(_, of)| of.strip_prefix(realm));
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('#'))
}

/// What keeps the flow rules from starting tickets for a realm.
async fn lack_of(
    space: &(impl Space + ?Sized),
    name: &str,
    verifier: &Verifier,
    realm: &str,
) -> Result<Option<Lack>, VocabError> {
    let declared = scan_pages(space, &Realm::template_in(name).realm(realm), PAGE).await?;
    let mut declared = declared.items.iter();
    if !declared.any(|r| written_by_owner(verifier, &r.envelope, &r.realm)) {
        return Ok(Some(Lack::Realm));
    }
    let policy = newest_policy(space, name, verifier, realm).await?;
    Ok(policy.is_none().then_some(Lack::Policy))
}
