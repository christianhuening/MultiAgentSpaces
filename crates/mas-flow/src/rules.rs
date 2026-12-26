//! The rules and the loop that applies them.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::select_all;
use mas_core::{
    Commit, Constraint, MetaKey, OutOpts, Range, Space, SpaceError, Step, Template, Timestamp,
};
use mas_trust::{FixtureRef, TaskRole, Verifier};
use mas_vocab::kinds::{
    Change, Dependency, FollowUp, IssueState, Job, JobState, MergeIntent, MergeRecord, Obligation,
    ObligationState, OpenTo, Policy, Problem, Question, Realm, Rejection, Report, Task, Tests,
    Ticket, TicketState, TrustPolicy,
};
use mas_vocab::{
    one_line, roles, BlobStore, Kind, StepExt, Typed, VocabError, DEFAULT_SPACE, FIRST_ROUND,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::briefs;
use crate::world::{Blocker, Duty, Unreadable, Unverified, World, NO_CONSUMER};

/// A step that cannot commit now is tried again in the next pass.
const NOW: Duration = Duration::ZERO;

/// Changes to these kinds can give the rules something to do.
const WATCHED: [&str; 17] = [
    // Can make a merge record or change count, or no longer count.
    TrustPolicy::KIND,
    Realm::KIND,
    // Work on tickets waits for the first one.
    Policy::KIND,
    Change::KIND,
    MergeRecord::KIND,
    // Withdrawn if what was recorded with a key revoked since is not in the branch.
    MergeIntent::KIND,
    Dependency::KIND,
    Obligation::KIND,
    Task::KIND,
    Question::KIND,
    Problem::KIND,
    // Then the obligation of a realm that has withdrawn can go. A job for which there is no
    // other round goes on, too.
    Rejection::KIND,
    Ticket::KIND,
    Job::KIND,
    Report::KIND,
    Tests::KIND,
    FollowUp::KIND,
];

/// Settings of [`Rules`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowConfig {
    /// Name of the tuple space.
    pub space: String,
    /// How long after its creation an adapt task is opened to delegates if nobody holds
    /// it. Claims do not extend this, or an owner out of capacity, whose worker keeps
    /// claiming the task and giving it back, would hold it forever. While somebody holds
    /// the task it is left alone.
    pub stall_after: Duration,
    /// How long [`Rules::run`] waits for an event before it makes a pass anyway.
    pub resync: Duration,
    /// How long [`Rules::run`] pauses after the space could not be reached.
    pub retry_pause: Duration,
    /// Most jobs of a ticket, from 1, which is the ticket itself, to [`FlowConfig::MOST`].
    pub max_jobs: usize,
    /// How many jobs can lead to another one by one, see [`Job::depth`]. The first has depth 0. If
    /// this is 0, a job that needs other work fails, and says what it needs.
    pub max_depth: u32,
    /// Most follow-ups of a ticket, up to [`FlowConfig::MOST`]. Those beyond are named in the
    /// result of the job; if this is 0, all are.
    pub max_follow_ups: usize,
    /// After which round without a result a job of a ticket has failed, from 1 to
    /// [`FlowConfig::MOST`]. To be the same as that of the merge actors, which count the patches
    /// they turn down.
    pub max_rounds: u32,
}

impl FlowConfig {
    /// No limit for tickets goes beyond this, so that each is one. A job opened again goes on with
    /// the round after the last, or with the limit.
    pub const MOST: u16 = 1000;

    /// With limits that make sense: a value outside of what a field says becomes the nearest one
    /// that does.
    fn within_limits(mut self) -> Self {
        let most = Self::MOST;
        self.max_jobs = self.max_jobs.clamp(1, most.into());
        self.max_depth = self.max_depth.min(most.into());
        self.max_follow_ups = self.max_follow_ups.min(most.into());
        self.max_rounds = self.max_rounds.clamp(1, most.into());
        self
    }
}

impl Default for FlowConfig {
    /// Space `dev`; stalled after 30 minutes, resync every 30 seconds, retry after one. Tickets
    /// have 20 jobs in 3 levels and 10 follow-ups at most, and jobs 3 rounds.
    fn default() -> Self {
        FlowConfig {
            space: DEFAULT_SPACE.into(),
            stall_after: Duration::from_secs(30 * 60),
            resync: Duration::from_secs(30),
            retry_pause: Duration::from_secs(1),
            max_jobs: 20,
            max_depth: 3,
            max_follow_ups: 10,
            max_rounds: 3,
        }
    }
}

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tick {
    /// Revision from which on to watch for changes this pass may not have seen.
    pub rev: u64,
    /// Keys of the obligations created, each with its adapt task.
    pub fanned_out: Vec<String>,
    /// Keys of the obligations, tasks and tickets put back that somebody took whose business it
    /// was not.
    pub restored: Vec<String>,
    /// Keys of the obligations and tasks withdrawn: because nobody in charge of the realm had
    /// written them, because the realm no longer depends on the contract, or because the work
    /// has merged. Those of tasks and follow-ups for a ticket that has no use for them any more.
    pub withdrawn: Vec<String>,
    /// Keys of the tasks opened to delegates, including those created again because the
    /// owner's had been given up after too many failed attempts.
    pub stalled: Vec<String>,
    /// Keys of the removal tasks created. If several copies under the same principal
    /// issue one at the same moment, each may report it; the task exists once.
    pub removals: Vec<String>,
    /// Keys of the problems raised: about dependencies that came too late, about removals
    /// that no consumer is left to prove, and about tasks given up for which nobody else is
    /// left, neither delegates nor another realm, and about jobs that have failed.
    pub problems: Vec<String>,
    /// Keys of the problems about jobs that were closed, as nothing is to be done for their tickets
    /// any more.
    pub closed: Vec<String>,
    /// Tickets that have come to an end.
    pub tickets: Vec<(String, TicketState)>,
    /// Keys of the jobs of tickets that are new or have changed, with their state now.
    pub jobs: Vec<(String, JobState)>,
    /// Keys of the tasks put out for them.
    pub ticket_tasks: Vec<String>,
    /// Keys of the follow-ups wanted.
    pub follow_ups: Vec<String>,
    /// What reports were about from which nothing followed, because they do not count or their
    /// job is not open.
    pub discarded: Vec<String>,
    /// What could not be done for a reason of its own, e.g. a brief over the size limit.
    /// The rest of the pass went on.
    pub failures: Vec<String>,
    /// Tuples that were ignored because they do not follow the vocabulary.
    pub unreadable: Vec<Unreadable>,
    /// Merge records, changes and waivers that were ignored because nobody entitled to them
    /// vouches for them.
    pub unverified: Vec<Unverified>,
    /// Time until the next unclaimed task stalls, if there is one.
    pub next_stall: Option<Duration>,
}

impl Tick {
    /// Whether the pass changed nothing.
    pub fn is_idle(&self) -> bool {
        self.fanned_out.is_empty()
            && self.restored.is_empty()
            && self.withdrawn.is_empty()
            && self.stalled.is_empty()
            && self.removals.is_empty()
            && self.problems.is_empty()
            && self.closed.is_empty()
            && self.tickets.is_empty()
            && self.jobs.is_empty()
            && self.ticket_tasks.is_empty()
            && self.follow_ups.is_empty()
            && self.discarded.is_empty()
    }
}

impl fmt::Display for Tick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn with_state<S: fmt::Display>(all: &[(String, S)]) -> Vec<String> {
            all.iter().map(|(key, s)| format!("{key} {s}")).collect()
        }
        let mut any = false;
        for (what, keys) in [
            ("new obligation", &self.fanned_out),
            ("put back", &self.restored),
            ("withdrawn", &self.withdrawn),
            ("stalled", &self.stalled),
            ("removal task", &self.removals),
            ("problem", &self.problems),
            ("closed", &self.closed),
            ("ticket", &with_state(&self.tickets)),
            ("job", &with_state(&self.jobs)),
            ("task", &self.ticket_tasks),
            ("follow-up", &self.follow_ups),
            ("ignored report on", &self.discarded),
            ("failed", &self.failures),
        ] {
            for key in keys {
                if any {
                    f.write_str("; ")?;
                }
                write!(f, "{what} {}", one_line(key))?;
                any = true;
            }
        }
        if !any {
            f.write_str("nothing to do")?;
        }
        Ok(())
    }
}

/// Whether an error concerns more than the one item being worked on.
fn is_general(e: &VocabError) -> bool {
    matches!(
        e,
        VocabError::Space(
            SpaceError::Denied { .. }
                | SpaceError::UnknownPrincipal { .. }
                | SpaceError::Unavailable { .. }
                | SpaceError::Internal { .. }
        )
    )
}

/// Whether trying again later may help.
fn is_temporary(e: &VocabError) -> bool {
    matches!(
        e,
        VocabError::Space(
            SpaceError::Unavailable { .. } | SpaceError::Internal { .. } | SpaceError::Limit { .. }
        )
    )
}

/// The flow rules on a space, to be run with a principal of role `flow`.
///
/// Several copies may run at the same time, preferably under the same principal: the key
/// that keeps a removal task from ever being created twice is scoped to it.
#[derive(Clone)]
pub struct Rules<S> {
    pub(crate) space: S,
    /// Shared, so that no clone goes back to an older trust policy.
    verifier: Arc<Mutex<Verifier>>,
    pub(crate) config: FlowConfig,
    pub(crate) blobs: Option<Arc<dyn BlobStore>>,
}

impl<S: fmt::Debug> fmt::Debug for Rules<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown = f.debug_struct("Rules");
        let shown = shown.field("space", &self.space);
        shown.field("config", &self.config).finish_non_exhaustive()
    }
}

impl<S: Space> Rules<S> {
    /// The rules on `space`. Merge records count only if `verifier`, which is pinned to the
    /// root key, accepts them. Every pass adopts the newest trust policy in the space that
    /// the root signed; there is no way back to an older one.
    pub fn new(space: S, verifier: Verifier, config: FlowConfig) -> Self {
        Rules {
            space,
            verifier: Arc::new(Mutex::new(verifier)),
            config: config.within_limits(),
            blobs: None,
        }
    }

    /// Where the diffs of tests are. An agent that is to write the tests for a job anew then gets
    /// to see the last ones; without this, only which files they touch.
    pub fn with_blobs(mut self, blobs: Arc<dyn BlobStore>) -> Self {
        self.blobs = Some(blobs);
        self
    }

    /// The settings, with every limit in its bounds.
    pub fn config(&self) -> &FlowConfig {
        &self.config
    }

    /// Applies the rules until cancelled. Makes a pass after every relevant event, when a
    /// task is due to stall, and at least every [`FlowConfig::resync`]. An event only
    /// shortens the wait: every pass reads the whole state.
    ///
    /// Waits out an unreachable space. Fails if the space refuses the principal.
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), VocabError> {
        // Dropping a pass half way is as good as crashing, which is harmless.
        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(()),
            result = self.run_forever() => result,
        }
    }

    async fn run_forever(&self) -> Result<(), VocabError> {
        // What keeps the rules from going on is said once.
        let mut told = String::new();
        loop {
            let result = match self.tick().await {
                Ok(tick) => {
                    told.clear();
                    if !tick.is_idle() {
                        info!(rev = tick.rev, "{tick}");
                    }
                    for u in &tick.unreadable {
                        debug!(id = u.id, kind = %u.kind, error = %u.error, "ignored a tuple");
                    }
                    for u in &tick.unverified {
                        debug!(id = u.id, kind = %u.kind, error = %u.error, "not believed");
                    }
                    let wait = tick.next_stall.unwrap_or(Duration::MAX);
                    let wait = wait.max(Duration::from_millis(1)).min(self.config.resync);
                    self.changed(tick.rev, wait).await.map_err(VocabError::from)
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(()) => {}
                Err(e) if is_temporary(&e) => {
                    let e = e.to_string();
                    if e != told {
                        warn!(error = %e, "will try again");
                        told = e;
                    }
                    tokio::time::sleep(self.config.retry_pause).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Waits for an event after `rev` on any watched kind, or for the time to pass.
    async fn changed(&self, rev: u64, wait: Duration) -> Result<(), SpaceError> {
        let polls = WATCHED.map(|kind| {
            let template = Template::new(&self.config.space, kind);
            Box::pin(async move { self.space.events(&template, rev, 1, wait).await })
        });
        let (first, _, _) = select_all(polls).await;
        first.map(drop)
    }

    /// One pass over everything: tidying up, fan-out, then the removal gates, then lost and
    /// stalled tasks, then the tickets.
    /// Never waits. What a pass creates is taken up by the next one, so repeat it until
    /// [`Tick::is_idle`] to reach a fixed point.
    pub async fn tick(&self) -> Result<Tick, VocabError> {
        let name = &self.config.space;
        let mut world = World::read(&self.space, name, None, &self.verifier).await?;
        let mut tick = Tick {
            rev: world.rev,
            unreadable: world.unreadable.clone(),
            unverified: world.unverified.clone(),
            ..Tick::default()
        };
        self.tidy(&world, &mut tick).await?;
        if !tick.withdrawn.is_empty() {
            world = World::read(&self.space, name, None, &self.verifier).await?;
        }
        for change in world.changes.iter().filter(|c| c.breaking) {
            let Some(expand) = world.provider_merge(change, TaskRole::Expand) else {
                continue;
            };
            // Merge records are never withdrawn, so this need not be a guard of the steps.
            if world.unfinished_before(change).is_some() {
                continue;
            }
            // Perhaps the old behaviour is gone. Then nobody can adapt to that any more, and
            // the merge actor would have to show that the removal works for the newcomers.
            let (contract, target) = (&change.contract, &change.to);
            if world.is_in_doubt(&change.realm, TaskRole::Contract, contract, target) {
                continue;
            }
            for dependency in world.consumers(&change.contract) {
                let done = self
                    .fan_out(&world, change, expand, dependency, &mut tick)
                    .await;
                let what = format!("fan-out to {} for {}", dependency.realm, change.contract);
                note(&mut tick, what, done)?;
            }
            let done = self.remove(&world, change, expand, &mut tick).await;
            note(&mut tick, format!("removal in {}", change.contract), done)?;
        }
        for change in &world.changes {
            let done = self.restore_tasks(&world, change, &mut tick).await;
            note(
                &mut tick,
                format!("putting back work on {}", change.contract),
                done,
            )?;
        }
        self.stall(&world, &mut tick).await?;
        self.tend_tickets(&world, &mut tick).await?;
        Ok(tick)
    }

    pub(crate) async fn step(&self, step: &Step) -> Result<Option<Commit>, VocabError> {
        Ok(self.space.step(step, NOW).await?)
    }

    /// Takes away what counts for nothing, but would be in the way: the hub keeps one live
    /// obligation or task per key, whoever wrote it. Then the tasks for work that has merged
    /// since they were written, and the unproven obligations of realms whose owner has
    /// withdrawn the dependency, or declared it again only when the change was finished, with
    /// their tasks.
    async fn tidy(&self, world: &World, tick: &mut Tick) -> Result<(), VocabError> {
        // Nobody takes what somebody else holds. Whether a task still rests after a failed
        // attempt is for the hub to say: then it refuses the step, and a later pass comes back.
        let free = |t: &&Typed<Task>| !t.envelope.dead && t.envelope.lease.is_none();
        for o in &world.foreign_obligations {
            if self.step(&Step::new().take(o.this())).await?.is_some() {
                tick.withdrawn.push(o.key());
            }
        }
        // One that is newer than the merge is there to repair it.
        let is_done = |t: &Typed<Task>| {
            let merged = world.merged(&t.realm, t.role, &t.contract, &t.target);
            merged.is_some_and(|m| m.id() > t.id())
        };
        let needless = world.tasks.iter();
        let needless = needless.filter(|t| !world.is_genuine(t) || is_done(t));
        for t in needless.filter(free) {
            if self.step(&Step::new().take(t.this())).await?.is_some() {
                tick.withdrawn.push(t.key());
            }
        }
        for o in &world.obligations {
            let judged = world.patches.iter().any(|p| {
                (&p.realm, &p.contract, &p.target, p.role)
                    == (&o.realm, &o.contract, &o.target, TaskRole::Adapt)
            });
            if judged || !ObligationState::BLOCKING.contains(&o.state) || world.still_concerns(o) {
                continue;
            }
            let tasks: Vec<_> = world
                .tasks
                .iter()
                .filter(|t| {
                    (&t.realm, &t.contract, t.role) == (&o.realm, &o.contract, TaskRole::Adapt)
                })
                .filter(|t| !t.envelope.dead)
                .collect();
            if !tasks.iter().all(free) {
                // Somebody works on it. What comes of that is taken as usual.
                continue;
            }
            let step = Step::new()
                .absent(world.newer_dependency(&o.contract, Some(&o.realm)))
                .take(o.this());
            let step = tasks.iter().fold(step, |step, t| step.take(t.this()));
            if self.step(&step).await?.is_some() {
                tick.withdrawn.push(o.key());
            }
        }
        Ok(())
    }

    /// Puts tasks out again that were consumed although no patch came of it.
    async fn restore_tasks(
        &self,
        world: &World,
        change: &Typed<Change>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let space = &self.space;
        let mut lost = Vec::new();
        for role in [TaskRole::Expand, TaskRole::Contract] {
            if world.provider_merge(change, role).is_none() {
                if let Some((task, guards)) =
                    world.lost_task(space, change, &change.realm, role).await?
                {
                    let news = world.no_news(change, role);
                    lost.push((
                        task,
                        news.guards
                            .into_iter()
                            .fold(guards, |step, g| step.guard(g)),
                    ));
                }
            }
        }
        for o in &world.obligations {
            let role = TaskRole::Adapt;
            let merged = world.merged(&o.realm, role, &o.contract, &o.target);
            if (&o.contract, &o.target) != (&change.contract, &change.to) || merged.is_some() {
                continue;
            }
            // Proven by a merge that counts no more.
            let undone = o.state == ObligationState::Proven && world.had_adapted(&o.realm, change);
            if !undone && !ObligationState::PROVABLE.contains(&o.state) {
                continue;
            }
            if let Some((task, guards)) = world.lost_task(space, change, &o.realm, role).await? {
                let guards = guards.absent(world.newer_merge(change, &o.realm, role));
                let guards = if undone {
                    guards.replace(o, &o.with_state(ObligationState::Open))?
                } else {
                    guards.read(o.this())
                };
                lost.push((task.with_round(o.round), guards));
            }
        }
        for (task, guards) in lost {
            let step = guards.out_kind(&self.config.space, &task)?;
            let commit = self.step(&step).await?;
            if commit.is_some_and(|c| c.outs.iter().any(|o| o.created)) {
                tick.restored.push(task.key());
            }
        }
        Ok(())
    }

    /// Rule 1, for one consumer. The obligation is the record that its fan-out happened:
    /// it outlives the task, so a task that is being worked on is not created again.
    async fn fan_out(
        &self,
        world: &World,
        change: &Typed<Change>,
        expand: &Typed<MergeRecord>,
        dependency: &Typed<Dependency>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let space = self.config.space.as_str();
        let (contract, realm) = (&change.contract, &dependency.realm);
        if world.came_after(change, dependency) {
            // The next change is its first, also if it had to do with this one before.
            return Ok(());
        }
        let previous = match world.duty(change, realm) {
            Duty::Assigned | Duty::Busy => return Ok(()),
            Duty::Missing => None,
            Duty::Settled(o) => Some(o),
        };
        let mut guards = Step::new().read(expand.this());
        if world.is_there(dependency) {
            guards = guards.read(dependency.this());
        }
        if previous.is_none() {
            let former = world
                .former_obligation(&self.space, contract, realm)
                .await?;
            if let Some(former) = former {
                if former.target == change.to {
                    return self.restore(world, guards, &former, tick).await;
                }
                if world.is_before(change, &former.target) {
                    return Ok(());
                }
            }
        }

        // The removal waits for every dependency there is, so one that is not covered now
        // was declared after the removal was issued.
        let late = world.removal_issued(&self.space, change).await?;
        let others = world.others_first(change, expand, realm);
        if !late && !others.is_empty() {
            return Ok(());
        }
        let problem = Problem {
            key: Problem::key_for(contract, &format!("late-dependency/{realm}/{}", change.to)),
            state: IssueState::Open,
            text: format!(
                "Realm {realm:?} declared its dependency on {contract:?} after the removal of \
                 the behaviour before version {} had been issued to realm {:?}. Nothing shows \
                 that {realm:?} works without it. Check that before the removal is merged or \
                 released, then close this problem.",
                change.to, change.realm
            ),
        };
        if world.provider_merge(change, TaskRole::Contract).is_some() {
            // The old behaviour is gone; there is nothing left to move away from.
            return self.raise(guards, problem, tick).await;
        }

        let fixture = FixtureRef {
            realm: expand.realm.clone(),
            commit: expand.candidate.to_string(),
        };
        let obligation = Obligation {
            contract: contract.clone(),
            realm: realm.clone(),
            target: change.to.clone(),
            state: ObligationState::Open,
            round: FIRST_ROUND,
        };
        let head = world.last_merge_into(realm);
        let task = Task {
            realm: realm.clone(),
            contract: contract.clone(),
            target: change.to.clone(),
            role: TaskRole::Adapt,
            round: FIRST_ROUND,
            open_to: OpenTo::Owner,
            obligation: Some(obligation.key()),
            brief: briefs::adapt(change, realm, world.realm(realm), &fixture),
            base_hint: head.map(|m| m.candidate.clone()),
            fixture: Some(fixture),
        };
        let guards = match previous {
            Some(settled) => guards.take(settled.this()),
            None => guards.absent(world.newer_obligation(contract, realm)),
        };
        // This pass may have created one for another contract of the provider just now.
        let guards = guards.absent(world.newer_work(change, realm));
        let mut step = guards
            .out_kind(space, &obligation)?
            .out_kind(space, &task)?;
        if late {
            step = out_problem(step, space, &problem)?;
        }
        if let Some(commit) = self.step(&step).await? {
            tick.fanned_out.push(obligation.key());
            if commit.outs.get(2).is_some_and(|o| o.created) {
                tick.problems.push(problem.key);
            }
        }
        Ok(())
    }

    /// Puts back an obligation that is gone although nobody in charge replaced it.
    async fn restore(
        &self,
        world: &World,
        guards: Step,
        former: &Typed<Obligation>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let (realm, contract) = (&former.realm, &former.contract);
        let role = TaskRole::Adapt;
        let state = match world.merged(realm, role, contract, &former.target) {
            Some(_) => ObligationState::Proven,
            None => former.state,
        };
        let step = guards
            .absent(world.newer_obligation(contract, realm))
            .out_kind(&self.config.space, &former.with_state(state))?;
        let commit = self.step(&step).await?;
        if commit.is_some_and(|c| c.outs.iter().any(|o| o.created)) {
            tick.restored.push(former.key());
        }
        Ok(())
    }

    /// Rule 3, for one change.
    async fn remove(
        &self,
        world: &World,
        change: &Typed<Change>,
        expand: &Typed<MergeRecord>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        // Checked first because the brief names every consumer and its commit, and is
        // fixed when the step is issued. The step decides.
        let blockers = world.blockers(change);
        let nobody_left = blockers == [Blocker::NoConsumers];
        if !(blockers.is_empty() || nobody_left)
            || world.removal_issued(&self.space, change).await?
        {
            return Ok(());
        }
        let (contract, target) = (&change.contract, &change.to);
        if nobody_left {
            let problem = Problem {
                key: Problem::key_for(contract, &format!("{NO_CONSUMER}{target}")),
                state: IssueState::Open,
                text: format!(
                    "The new behaviour of {contract:?}, version {target}, is there, but no realm \
                     depends on the contract. A removal of the old behaviour is proven by the \
                     consumers' tests, so without any it cannot be done here, and later \
                     changes of the contract wait for it. If a realm uses the contract, its owner \
                     has to declare that: with consumes in space.toml and mas apply. Close this \
                     problem then, for nothing is merged for the contract while it is open; the \
                     realm adapts, and the change goes on. If none does, close this problem as \
                     well. Other contracts do not wait for it."
                ),
            };
            let guards = Step::new().absent(world.newer_dependency(contract, None));
            return self.raise(guards, problem, tick).await;
        }
        let consumers: Vec<_> = world
            .obligations
            .iter()
            .filter(|o| o.contract == *contract && o.target == *target)
            .filter_map(|o| world.merged(&o.realm, TaskRole::Adapt, contract, target))
            .map(|m| &m.item)
            .collect();
        let head = world.last_merge_into(&change.realm);
        let task = Task {
            realm: change.realm.clone(),
            contract: contract.clone(),
            target: target.clone(),
            role: TaskRole::Contract,
            round: FIRST_ROUND,
            open_to: OpenTo::Owner,
            obligation: None,
            brief: briefs::contract(change, world.realm(&change.realm), &consumers),
            base_hint: Some(head.unwrap_or(expand).candidate.clone()),
            fixture: None,
        };
        let mut step = world.gate(change, expand);
        // Whoever wrote a task under this key beforehand, its brief is not this one. One that
        // is held stays until its holder is done with it, and so does one that rests after a
        // failed attempt: it could hold the removal up again and again.
        let same = world.tasks.iter().filter(|t| t.key() == task.key());
        for other in same {
            let e = &other.envelope;
            let rests = match e.not_before {
                Some(until) => until > self.hub_time().await?,
                None => false,
            };
            if !e.dead && e.lease.is_none() && !rests {
                step = step.take(other.this());
            }
        }
        // The guards alone would let a second task through once the first has been worked
        // on without success. The step's key does not: it is good for one commit, ever. So
        // that this commit has the task in it, the task goes without a dedup key: another
        // one that holds it would be taken for it.
        let step = step
            .out_with(task.to_tuple(&self.config.space)?, OutOpts::new())
            .idem(format!("flow/removal/{}/{contract}/{target}", change.realm));
        if let Some(commit) = self.step(&step).await? {
            if commit.rev > world.rev {
                tick.removals.push(task.key());
            }
        }
        Ok(())
    }

    /// Rule 2, for all tasks.
    async fn stall(&self, world: &World, tick: &mut Tick) -> Result<(), VocabError> {
        for change in &world.changes {
            for role in [TaskRole::Expand, TaskRole::Contract] {
                let done = self.report_dead(world, change, role, tick).await;
                note(tick, format!("{role:?} work on {}", change.contract), done)?;
            }
        }
        for task in &world.tasks {
            if task.role == TaskRole::Adapt && task.envelope.dead {
                let done = self.replace_dead(world, task, tick).await;
                note(tick, format!("replacing {}", task.key()), done)?;
            }
        }
        let waiting = |t: &&Typed<Task>| {
            t.role == TaskRole::Adapt
                && t.open_to == OpenTo::Owner
                && t.envelope.lease.is_none()
                && !t.envelope.dead
        };
        let waiting: Vec<_> = world.tasks.iter().filter(waiting).collect();
        if waiting.is_empty() {
            return Ok(());
        }
        let now = self.hub_time().await?;
        for task in waiting {
            let due = task.envelope.created_at.after(self.config.stall_after);
            // While it backs off after a failed attempt it can be neither claimed nor taken.
            let due = due.max(task.envelope.not_before.unwrap_or(due));
            if due > now {
                let left = due.since(now);
                tick.next_stall = Some(tick.next_stall.map_or(left, |n| n.min(left)));
                continue;
            }
            let done = self.open_to_delegates(world, task, tick).await;
            note(tick, format!("stalling {}", task.key()), done)?;
        }
        Ok(())
    }

    async fn open_to_delegates(
        &self,
        world: &World,
        task: &Typed<Task>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let Some(obligation) = provable(world, task) else {
            return Ok(());
        };
        // Taking the task fails if somebody holds a lease on it by now.
        let step = Step::new()
            .replace(task, &task.opened_to_delegates())?
            .replace(obligation, &obligation.with_state(ObligationState::Stalled))?;
        if self.step(&step).await?.is_some() {
            tick.stalled.push(task.key());
        }
        Ok(())
    }

    /// For an adapt task given up after too many attempts that failed or whose lease
    /// expired, which can be neither claimed nor taken any more: if the owner's agents wore
    /// it out, delegates get a new one, whatever its age. If delegates did too, that is a
    /// problem for people.
    async fn replace_dead(
        &self,
        world: &World,
        dead: &Typed<Task>,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let Some(obligation) = provable(world, dead).filter(|o| o.round == dead.round) else {
            return Ok(());
        };
        let space = self.config.space.as_str();
        let same = Task::template_in(space)
            .realm(&dead.realm)
            .role(dead.role)
            .contract(&dead.contract)
            .target(&dead.target)
            .round(dead.round);
        // The dead tuple stays, and its successor is gone while a patch is being judged,
        // so only the history tells whether there was one.
        let newer = same.clone().meta(
            MetaKey::Id,
            Constraint::Range(Range {
                min: Some(
                    i64::try_from(dead.id())
                        .unwrap_or(i64::MAX)
                        .saturating_add(1),
                ),
                max: None,
            }),
        );
        let since = dead.envelope.rev;
        let batch = self.space.events(&newer, since, 1, NOW).await?;
        if !batch.events.is_empty() {
            return Ok(());
        }
        let guards = Step::new().absent(same.into());
        if dead.open_to == OpenTo::Owner {
            // A copy that was faster has replaced the obligation, so this fails then.
            let step = guards
                .replace(obligation, &obligation.with_state(ObligationState::Stalled))?
                .out_kind(space, &dead.opened_to_delegates())?;
            if self.step(&step).await?.is_some() {
                tick.stalled.push(dead.key());
            }
            return Ok(());
        }
        let problem = given_up(dead, "although delegates could claim it too");
        self.raise(guards.read(obligation.this()), problem, tick)
            .await
    }

    /// The same for the provider's own tasks. No delegates are asked to do its work, so when
    /// one is given up that is a problem at once: the migration would end there, and nothing
    /// else would say so.
    async fn report_dead(
        &self,
        world: &World,
        change: &Typed<Change>,
        role: TaskRole,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let Some(dead) = world.given_up(&self.space, change, role).await? else {
            return Ok(());
        };
        let problem = given_up(dead, "and the change cannot go on without it");
        self.raise(world.no_news(change, role), problem, tick).await
    }

    /// Outs a problem under the guards, unless the rules raised it before, closed or not. What
    /// others put up under its key is their word, not that of the rules.
    async fn raise(
        &self,
        guards: Step,
        problem: Problem,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let space = self.config.space.as_str();
        let known = Problem::template_in(space)
            .key(&problem.key)
            .meta(MetaKey::Role, roles::FLOW);
        let before = self.space.events(&known, 0, 1, NOW).await?;
        if !before.events.is_empty() {
            return Ok(());
        }
        let step = out_problem(guards.absent(known.into()), space, &problem)?;
        if self.step(&step).await?.is_some() {
            tick.problems.push(problem.key);
        }
        Ok(())
    }

    /// The hub's clock, by which tuples and events are stamped: the time of a step that
    /// holds trivially and does nothing.
    async fn hub_time(&self) -> Result<Timestamp, VocabError> {
        let nothing = Task::template_in(&self.config.space).meta(MetaKey::Id, Constraint::from(-1));
        match self.step(&Step::new().absent(nothing.into())).await? {
            Some(commit) => Ok(commit.at),
            None => Err(SpaceError::internal("a step that always holds did not").into()),
        }
    }
}

/// Adds a problem to a step, without a dedup key: whatever somebody else had put up under it
/// before would swallow this one.
pub(crate) fn out_problem(step: Step, space: &str, problem: &Problem) -> Result<Step, VocabError> {
    Ok(step.out_with(problem.to_tuple(space)?, OutOpts::new()))
}

/// The problem that a task was given up. It is about this tuple: if the task is put out
/// again and given up again, that is another one.
fn given_up(dead: &Typed<Task>, but: &str) -> Problem {
    let key = dead.key();
    Problem {
        key: Problem::key_for(&dead.contract, &format!("given-up:{key}#{}", dead.id())),
        state: IssueState::Open,
        text: format!(
            "Task {key} was given up: {} attempts at it failed or were never finished, {but}. \
             Find out why, then put the task out again: mas problem retry NUMBER, with the \
             number that mas problem list shows. That closes this problem as well.",
            dead.envelope.attempt
        ),
    }
}

/// The obligation an adapt task is for, if it can still be proven. It may be stalled
/// already, if a later round was opened to the owner only.
fn provable<'a>(world: &'a World, task: &Task) -> Option<&'a Typed<Obligation>> {
    world
        .obligation(&task.contract, &task.realm)
        .filter(|o| o.target == task.target)
        .filter(|o| ObligationState::PROVABLE.contains(&o.state))
}

/// Keeps an error with one item from stopping the pass.
pub(crate) fn note(
    tick: &mut Tick,
    what: String,
    done: Result<(), VocabError>,
) -> Result<(), VocabError> {
    match done {
        Err(e) if !is_general(&e) => {
            warn!(error = %e, "{what} failed");
            tick.failures.push(format!("{what}: {e}"));
            Ok(())
        }
        done => done,
    }
}
