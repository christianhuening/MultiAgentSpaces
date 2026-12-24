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
    Change, Dependency, IssueState, MergeRecord, Obligation, ObligationState, OpenTo, Problem,
    Question, Realm, Task, TrustPolicy,
};
use mas_vocab::{Kind, StepExt, Typed, VocabError, DEFAULT_SPACE, FIRST_ROUND};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::briefs;
use crate::world::{Duty, Unreadable, Unverified, World};

/// A step that cannot commit now is tried again in the next pass.
const NOW: Duration = Duration::ZERO;

/// Changes to these kinds can give the rules something to do.
const WATCHED: [&str; 9] = [
    // Can make a merge record or change count, or no longer count.
    TrustPolicy::KIND,
    Realm::KIND,
    Change::KIND,
    MergeRecord::KIND,
    Dependency::KIND,
    Obligation::KIND,
    Task::KIND,
    Question::KIND,
    Problem::KIND,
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
}

impl Default for FlowConfig {
    /// Space `dev`; stalled after 30 minutes, resync every 30 seconds, retry after one.
    fn default() -> Self {
        FlowConfig {
            space: DEFAULT_SPACE.into(),
            stall_after: Duration::from_secs(30 * 60),
            resync: Duration::from_secs(30),
            retry_pause: Duration::from_secs(1),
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
    /// Keys of the tasks opened to delegates, including those created again because the
    /// owner's had been given up after too many failed attempts.
    pub stalled: Vec<String>,
    /// Keys of the removal tasks created. If several copies under the same principal
    /// issue one at the same moment, each may report it; the task exists once.
    pub removals: Vec<String>,
    /// Keys of the problems raised: about dependencies that came too late, and about tasks
    /// given up for which nobody else is left, neither delegates nor another realm.
    pub problems: Vec<String>,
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
            && self.stalled.is_empty()
            && self.removals.is_empty()
            && self.problems.is_empty()
    }
}

impl fmt::Display for Tick {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut any = false;
        for (what, keys) in [
            ("new obligation", &self.fanned_out),
            ("stalled", &self.stalled),
            ("removal task", &self.removals),
            ("problem", &self.problems),
            ("failed", &self.failures),
        ] {
            for key in keys {
                if any {
                    f.write_str("; ")?;
                }
                write!(f, "{what} {key}")?;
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
#[derive(Debug, Clone)]
pub struct Rules<S> {
    space: S,
    /// Shared, so that no clone goes back to an older trust policy.
    verifier: Arc<Mutex<Verifier>>,
    config: FlowConfig,
}

impl<S: Space> Rules<S> {
    /// The rules on `space`. Merge records count only if `verifier`, which is pinned to the
    /// root key, accepts them. Every pass adopts the newest trust policy in the space that
    /// the root signed; there is no way back to an older one.
    pub fn new(space: S, verifier: Verifier, config: FlowConfig) -> Self {
        Rules {
            space,
            verifier: Arc::new(Mutex::new(verifier)),
            config,
        }
    }

    /// The settings.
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
        loop {
            let result = match self.tick().await {
                Ok(tick) => {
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
                    warn!(error = %e, "will try again");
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

    /// One pass over everything: fan-out, then the removal gates, then stalled tasks.
    /// Never waits. What a pass creates is taken up by the next one, so repeat it until
    /// [`Tick::is_idle`] to reach a fixed point.
    pub async fn tick(&self) -> Result<Tick, VocabError> {
        let world = World::read(&self.space, &self.config.space, None, &self.verifier).await?;
        let mut tick = Tick {
            rev: world.rev,
            unreadable: world.unreadable.clone(),
            unverified: world.unverified.clone(),
            ..Tick::default()
        };
        for change in world.changes.iter().filter(|c| c.breaking) {
            let Some(expand) = world.provider_merge(change, TaskRole::Expand) else {
                continue;
            };
            // Merge records are never withdrawn, so this need not be a guard of the steps.
            if world.unfinished_before(change).is_some() {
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
        self.stall(&world, &mut tick).await?;
        Ok(tick)
    }

    async fn step(&self, step: &Step) -> Result<Option<Commit>, VocabError> {
        Ok(self.space.step(step, NOW).await?)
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
        let previous = match world.duty(change, realm) {
            Duty::Assigned | Duty::Busy => return Ok(()),
            Duty::Missing => None,
            Duty::Settled(o) => Some(o),
        };
        let guards = Step::new().read(expand.this()).read(dependency.this());

        // The removal waits for every dependency there is, so one that is not covered now
        // was declared after the removal was issued.
        let late = world.removal_issued(&self.space, change).await?;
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
            None => guards.absent(
                Obligation::template_in(space)
                    .contract(contract)
                    .realm(realm)
                    .into(),
            ),
        };
        let mut step = guards
            .out_kind(space, &obligation)?
            .out_kind(space, &task)?;
        if late {
            step = step.out_kind(space, &problem)?;
        }
        if let Some(commit) = self.step(&step).await? {
            tick.fanned_out.push(obligation.key());
            if commit.outs.get(2).is_some_and(|o| o.created) {
                tick.problems.push(problem.key);
            }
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
        if !world.blockers(change).is_empty() || world.removal_issued(&self.space, change).await? {
            return Ok(());
        }
        let (contract, target) = (&change.contract, &change.to);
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
        // is held stays until its holder is done with it.
        let free = |t: &&Typed<Task>| {
            let e = &t.envelope;
            !e.dead && e.lease.is_none() && e.not_before.is_none()
        };
        let same = world.tasks.iter().filter(|t| t.key() == task.key());
        for other in same.filter(free) {
            step = step.take(other.this());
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

    /// Outs a problem under the guards, unless it was raised before, closed or not.
    async fn raise(
        &self,
        guards: Step,
        problem: Problem,
        tick: &mut Tick,
    ) -> Result<(), VocabError> {
        let space = self.config.space.as_str();
        let known = Problem::template_in(space).key(&problem.key);
        let step = guards.absent(known.into()).out_kind(space, &problem)?;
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

/// The problem that a task was given up. It is about this tuple: if the task is put out
/// again and given up again, that is another one.
fn given_up(dead: &Typed<Task>, but: &str) -> Problem {
    let key = dead.key();
    Problem {
        key: Problem::key_for(&dead.contract, &format!("given-up:{key}#{}", dead.id())),
        state: IssueState::Open,
        text: format!(
            "Task {key} was given up: {} attempts at it failed or were never finished, {but}. \
             Find out why, then put the task out again and close this problem.",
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
fn note(tick: &mut Tick, what: String, done: Result<(), VocabError>) -> Result<(), VocabError> {
    match done {
        Err(e) if !is_general(&e) => {
            warn!(error = %e, "{what} failed");
            tick.failures.push(format!("{what}: {e}"));
            Ok(())
        }
        done => done,
    }
}
