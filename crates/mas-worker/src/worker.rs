use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use mas_core::{Constraint, MetaKey, OutOpts, Space, SpaceError, Step, Template, Value};
use mas_harness::{Caps, Mode};
use mas_trust::{Digest, Role, TaskRole, Verifier};
use mas_vocab::kinds::{
    Capacity, CapacityState, Delegation, IssueState, OpenTo, Patch, Policy, Problem, ReportOutcome,
    Task, TrustPolicy,
};
use mas_vocab::{
    adopt, holds_back, in_charge, roles, scan_kind, scan_pages, written_by_merge_actor,
    written_by_owner, BlobStore, Kind, TemplateOf, Typed, VocabError,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::job::Job;
use crate::WorkerConfig;

/// Tuples looked at in one scan.
const SCAN: usize = 1000;
/// Longest pause between two tries of a task the model declines.
const MAX_BACKOFF: Duration = Duration::from_secs(60 * 60);
/// The same if the agent never got to work, which costs nothing and is nobody's fault but
/// that of a service that will be back.
const MAX_IDLE_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// How long a cancelled worker waits for the answer to a claim, in order to give it back.
const CLAIM_GRACE: Duration = Duration::from_secs(5);
/// How often a write that lost a race is tried.
const RACES: usize = 5;

const NOW: Duration = Duration::ZERO;

/// Why a worker cannot go on looking for work. What goes wrong with a task it has claimed
/// is an [`Outcome`] instead.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WorkerError {
    /// The configuration makes no sense.
    #[error("worker configuration: {0}")]
    Config(String),
    /// The space refused or failed an operation.
    #[error(transparent)]
    Vocab(#[from] VocabError),
}

impl From<SpaceError> for WorkerError {
    fn from(e: SpaceError) -> Self {
        WorkerError::Vocab(e.into())
    }
}

impl WorkerError {
    /// Whether trying again is pointless until somebody changes a configuration.
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            WorkerError::Config(_)
                | WorkerError::Vocab(VocabError::Space(
                    SpaceError::Denied { .. } | SpaceError::UnknownPrincipal { .. }
                ))
        )
    }
}

/// How one look for work ended. Tasks are named by their key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    /// There was nothing to do.
    Idle,
    /// The person's capacity is in state `limit`, so nothing was claimed.
    Limited {
        /// When that ends.
        until: DateTime<Utc>,
    },
    /// The worker was cancelled.
    Cancelled {
        /// The task it was working on. It was given back, unless the space could not be
        /// reached; then its lease runs out. One claimed at the last moment is given back as
        /// well, but not mentioned.
        task: Option<String>,
    },
    /// The task was consumed and a patch offered.
    Patched {
        /// The task.
        task: String,
        /// Id of the `patch` tuple.
        patch: u64,
        /// Blob with the diff.
        diff: Digest,
        /// Revision of the commit that consumed the task.
        rev: u64,
    },
    /// The task, which was for a ticket, was consumed and reported on, without a patch.
    Reported {
        /// The task.
        task: String,
        /// How the work ended, in the words of the agent.
        outcome: ReportOutcome,
        /// Id of the `report` tuple.
        report: u64,
        /// Revision of the commit that consumed the task.
        rev: u64,
    },
    /// The attempt failed. If the agent worked, or the repository cannot take this work for a
    /// ticket, the space counted it, and may have given up the task; if the agent could not even
    /// start, its model was out of reach or there turned out to be nothing to do, the task was
    /// released.
    Failed {
        /// The task.
        task: String,
        /// What went wrong, as told to the space. If the space did not confirm the patch or
        /// the report in time, it says that the result is unknown: it may be there.
        reason: String,
    },
    /// A limit of the account or provider ended the run; the task was released.
    LimitHit {
        /// The task.
        task: String,
        /// Until when the worker claims nothing.
        until: DateTime<Utc>,
    },
    /// The model declined the task, which was released.
    Refused {
        /// The task.
        task: String,
        /// The model's reason.
        reason: String,
        /// Until when the worker claims nothing.
        until: DateTime<Utc>,
    },
    /// The task's lease was lost during the run. Nothing was offered.
    LeaseLost {
        /// The task.
        task: String,
    },
    /// The ticket was withdrawn during the run, which was ended. The task was released, and the
    /// flow rules take it away.
    Withdrawn {
        /// The task.
        task: String,
    },
}

/// One line for a log or a terminal.
impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pause = "claiming nothing until";
        match self {
            Outcome::Idle => f.write_str("nothing to do"),
            Outcome::Limited { until } => write!(f, "out of capacity, {pause} {until}"),
            Outcome::Cancelled { task: None } => f.write_str("stopped"),
            Outcome::Cancelled { task: Some(task) } => write!(f, "stopped while working on {task}"),
            Outcome::Patched {
                task, patch, diff, ..
            } => write!(f, "offered patch #{patch} for {task} (diff {diff})"),
            Outcome::Reported {
                task,
                outcome,
                report,
                ..
            } => write!(
                f,
                "handed in report #{report} on {task}, without a patch: {outcome}"
            ),
            Outcome::Failed { task, reason } => write!(f, "no patch for {task}: {reason}"),
            Outcome::LimitHit { task, until } => {
                write!(f, "hit a usage limit on {task}, {pause} {until}")
            }
            Outcome::Refused {
                task,
                reason,
                until,
            } => write!(f, "no patch for {task}: {reason}; {pause} {until}"),
            Outcome::LeaseLost { task } => {
                write!(f, "lost the lease on {task}; the work is discarded")
            }
            Outcome::Withdrawn { task } => {
                write!(f, "stopped work on {task}, as the ticket was withdrawn")
            }
        }
    }
}

/// A person's realm agent. See the crate documentation.
pub struct Worker {
    pub(crate) config: WorkerConfig,
    pub(crate) space: Arc<dyn Space>,
    pub(crate) blobs: Arc<dyn BlobStore>,
    pub(crate) caps: Caps,
    /// Has the newest trust policy found so far.
    verifier: Mutex<Option<Verifier>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// By task id.
    returned: HashMap<u64, Returned>,
    limited: Option<(Instant, DateTime<Utc>)>,
    /// When the capacity was last published.
    published: Option<Instant>,
    /// Why some work or all was left alone at the last look, so that it is said once.
    complaints: BTreeSet<String>,
}

/// How often this worker released a task. The space neither counts that nor makes anybody
/// wait after it, unlike failed runs of the agent, which are therefore not in here.
#[derive(Clone, Copy)]
struct Returned {
    /// Because the model declined it.
    refusals: u32,
    /// Because something failed before the agent could work, since it last did.
    starts: u32,
    retry_at: Instant,
}

/// What a look at the space found.
enum Look {
    Limited(DateTime<Utc>),
    Open {
        /// Worth claiming, best first.
        tasks: Vec<Found>,
        /// From before the look: what happens afterwards must wake the worker up.
        rev: u64,
    },
}

/// A task and what allows this person to work on it.
#[derive(Clone)]
struct Found {
    task: Typed<Task>,
    /// If the realm is somebody else's, and there is a verifier to read it.
    delegation: Option<mas_trust::Delegation>,
}

pub(crate) struct Claim {
    pub(crate) task: Typed<Task>,
    /// The permission by which this person may work on it, if the realm is somebody else's.
    /// Unknown without a verifier.
    pub(crate) delegation: Option<mas_trust::Delegation>,
    pub(crate) fence: u64,
    /// Taken before the claim.
    pub(crate) since: Instant,
}

impl Worker {
    /// A worker acting through `space`, a handle for the principal of the configuration
    /// (role `agent`), and storing diffs in `blobs`.
    pub fn new(
        config: WorkerConfig,
        space: Arc<dyn Space>,
        blobs: Arc<dyn BlobStore>,
    ) -> Result<Self, WorkerError> {
        config.check().map_err(WorkerError::Config)?;
        let worker = Worker {
            caps: config.harness.caps(),
            verifier: Mutex::new(config.verifier.clone()),
            config,
            space,
            blobs,
            state: Mutex::default(),
        };
        // Finds names that cannot be part of tuples.
        worker
            .capacity(CapacityState::Available, None)
            .to_tuple(&worker.config.space)
            .map_err(|e| WorkerError::Config(e.to_string()))?;
        Ok(worker)
    }

    /// Works until cancelled. Trouble with the space is waited out, unless it denies the
    /// worker something, which is an error.
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), WorkerError> {
        // What keeps the worker from its work is said once.
        let mut told = String::new();
        while !cancel.is_cancelled() {
            match self.work_one(Duration::from_secs(60 * 60), &cancel).await {
                Ok(Outcome::Idle | Outcome::Cancelled { task: None }) => told.clear(),
                Ok(outcome) => {
                    told.clear();
                    tracing::info!(principal = %self.config.principal, "{outcome}");
                }
                Err(error) if error.is_permanent() => return Err(error),
                Err(error) => {
                    let error = error.to_string();
                    if error != told {
                        tracing::warn!(principal = %self.config.principal, "trying again: {error}");
                        told = error;
                    }
                    let pause = tokio::time::sleep(self.config.poll_interval);
                    let _ = cancel.run_until_cancelled(pause).await;
                }
            }
        }
        Ok(())
    }

    /// Waits up to `timeout` for a task and works on it. The timeout does not limit the
    /// work itself; with zero, the worker looks exactly once.
    pub async fn work_one(
        &self,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Outcome, WorkerError> {
        let cancelled = Outcome::Cancelled { task: None };
        let started = Instant::now();
        loop {
            if cancel.is_cancelled() {
                return Ok(cancelled);
            }
            let look = match cancel.run_until_cancelled(self.look()).await {
                None => return Ok(cancelled),
                Some(look) => look?,
            };
            if let Look::Open { tasks, .. } = &look {
                let mut taken = BTreeSet::new();
                for found in tasks {
                    let task = &found.task;
                    let has_turns = takes_turns(task);
                    if has_turns && taken.contains(&task.realm) {
                        continue;
                    }
                    let claim = self.claim(found, cancel).await?;
                    match claim {
                        Some(claim) if cancel.is_cancelled() => {
                            self.give_back(&claim, "the worker was cancelled").await;
                            return Ok(cancelled);
                        }
                        // Two workers of a person that look at the same moment find different
                        // tasks free. If the space cannot tell, work done twice is the worst.
                        Some(claim)
                            if has_turns && self.is_second(&claim).await.unwrap_or(false) =>
                        {
                            let why = "another worker of the same person is at work in the realm";
                            self.give_back(&claim, why).await;
                            taken.insert(task.realm.clone());
                        }
                        Some(claim) => return Ok(self.work_on(claim, cancel).await),
                        None if cancel.is_cancelled() => return Ok(cancelled),
                        // It is backing off or somebody else was faster.
                        None => {}
                    }
                }
            }
            let wait = timeout
                .saturating_sub(started.elapsed())
                .min(self.config.poll_interval);
            let from_rev = match look {
                Look::Limited(until) if wait.is_zero() => return Ok(Outcome::Limited { until }),
                Look::Open { .. } if wait.is_zero() => return Ok(Outcome::Idle),
                Look::Limited(_) => None,
                Look::Open { rev, .. } => Some(rev),
            };
            let pause = async {
                match from_rev {
                    None => tokio::time::sleep(wait).await,
                    Some(rev) => {
                        let tasks = Task::template_in(&self.config.space);
                        self.space.events(&tasks, rev, 1, wait).await?;
                    }
                }
                Ok::<_, SpaceError>(())
            };
            match cancel.run_until_cancelled(pause).await {
                None => return Ok(cancelled),
                Some(result) => result?,
            }
        }
    }

    /// Claims a task. A claim that is just being made is not dropped on cancellation: if
    /// the space grants it, somebody has to know, or the lease has to run out.
    async fn claim(
        &self,
        found: &Found,
        cancel: &CancellationToken,
    ) -> Result<Option<Claim>, WorkerError> {
        let Found { task, delegation } = found;
        let since = Instant::now();
        let this = task.this();
        let mut claim = self.space.claim(&this, self.config.lease_ttl, NOW);
        let claimed = tokio::select! {
            biased;
            claimed = &mut claim => claimed?,
            () = cancel.cancelled() => match tokio::time::timeout(CLAIM_GRACE, claim).await {
                Ok(Ok(claimed)) => claimed,
                _ => None,
            },
        };
        Ok(claimed.map(|claimed| Claim {
            task: Typed {
                envelope: claimed.tuple.envelope,
                ..task.clone()
            },
            delegation: delegation.clone(),
            fence: claimed.fence,
            since,
        }))
    }

    /// Whether a worker of the same person had claimed a task in the same realm before that takes
    /// turns as well. Then it is the other one that goes on, as fences only grow.
    async fn is_second(&self, claim: &Claim) -> Result<bool, WorkerError> {
        let realm = Task::template_in(&self.config.space).realm(claim.task.realm.as_str());
        let found = scan_kind(&self.space, &realm, SCAN).await?;
        Ok(found.items.iter().any(|t| {
            let lease = t.envelope.lease.as_ref();
            let is_first = lease.is_some_and(|lease| lease.fence < claim.fence);
            is_first && takes_turns(t) && self.is_mine(t)
        }))
    }

    /// Whether a worker of this person is at work on the task.
    fn is_mine(&self, task: &Typed<Task>) -> bool {
        let lease = task.envelope.lease.as_ref();
        lease.is_some_and(|lease| lease.holder == self.config.principal)
    }

    /// Releases a task on which no work was done.
    async fn give_back(&self, claim: &Claim, why: &str) {
        let release = self.space.release(claim.task.id(), claim.fence, why);
        match tokio::time::timeout(CLAIM_GRACE, release).await {
            Ok(Ok(())) => {}
            failed => tracing::warn!(id = claim.task.id(), ?failed, "cannot release the task"),
        }
    }

    async fn work_on(&self, claim: Claim, cancel: &CancellationToken) -> Outcome {
        let id = claim.task.id();
        let (outcome, ran) = Job::new(self, claim, cancel).run().await;
        let mut state = self.state();
        let before = state.returned.get(&id).copied();
        let after = |refused| Returned::after(before, refused, self.config.failure_backoff);
        match &outcome {
            Outcome::Refused { .. } => {
                state.returned.insert(id, after(true));
            }
            Outcome::Failed { .. } if !ran => {
                state.returned.insert(id, after(false));
            }
            // Until the task is taken away.
            Outcome::Withdrawn { .. } => {
                state.returned.insert(id, after(false));
            }
            _ => {}
        }
        outcome
    }

    /// One pass: refreshes the capacity and lists the tasks worth claiming.
    async fn look(&self) -> Result<Look, WorkerError> {
        if let Some(until) = self.limited().await? {
            return Ok(Look::Limited(until));
        }
        let due = self.config.capacity_ttl / 3;
        let published = self.state().published;
        if published.map_or(true, |at| at.elapsed() >= due) {
            if let Some(until) = self.publish_available().await? {
                return Ok(Look::Limited(until));
            }
        }

        self.refresh_trust().await?;
        let verifier = self.verifier();
        let any = || Task::template_in(&self.config.space);
        let mut busy = self.realms_with_a_patch().await?;
        // Those another worker of this person is at work on, also if the delegation by which
        // it got the task is not in force any more. By the same rule as `is_second`, or this
        // worker would claim and give back in turns.
        let held = any().meta(MetaKey::Leased, true);
        let held = scan_kind(&self.space, &held, SCAN).await?;
        // The first look at tasks: whatever happens to one from here on wakes the worker.
        let rev = held.rev;
        let held = held.items.into_iter();
        let held = held.filter(|task| takes_turns(task) && self.is_mine(task));
        busy.extend(held.map(|task| task.item.realm));
        // A patch that cannot be admitted costs as much as any other.
        let mut complaints = BTreeSet::new();
        let mut realms = self.config.realms.clone();
        if let Some(verifier) = &verifier {
            if let Err(why) = self.check_key(verifier) {
                self.complain([why].into());
                let tasks = Vec::new();
                return Ok(Look::Open { tasks, rev });
            }
            complaints = self.retain_admitted(verifier, &mut realms).await?;
        }
        self.complain(complaints);
        let mut templates = Vec::new();
        if !realms.is_empty() {
            let realms = realms.iter().map(Value::from).collect();
            templates.push((any().realm(Constraint::In(realms)), None));
        }
        for (d, permission) in self.delegations(&realms).await? {
            let template = any()
                .realm(d.realm.as_str())
                .contract(d.contract.as_str())
                .open_to(OpenTo::Delegates);
            templates.push((template, permission));
        }

        let mut tasks = Vec::new();
        let mut seen = HashSet::new();
        let mut complete = true;
        for (template, delegation) in templates {
            let snapshot = scan_kind(&self.space, &template, SCAN).await?;
            complete &= !snapshot.truncated;
            for bad in snapshot.malformed {
                tracing::warn!(id = bad.stored.id(), error = %bad.error, "malformed task");
            }
            for task in snapshot.items {
                seen.insert(task.id());
                let genuine = verifier.as_ref().map_or(true, |v| counts(v, &task));
                if !genuine {
                    tracing::debug!(id = task.id(), "ignoring a task written by a stranger");
                } else if task.envelope.lease.is_none() && !self.is_left_alone(task.id()) {
                    let delegation = delegation.clone();
                    tasks.push(Found { task, delegation });
                }
            }
        }
        tasks.retain(|Found { task, .. }| !takes_turns(task) || !busy.contains(&task.realm));
        if !tasks.is_empty() {
            let open = self.open_problems().await?;
            let (person, verifier) = (&self.config.person, verifier.as_ref());
            tasks.retain(|found| {
                let is_for_people = |p| holds_back(p, &found.task, person, verifier);
                found.task.role != TaskRole::Adapt || !open.iter().any(is_for_people)
            });
        }
        if complete {
            self.state().returned.retain(|id, _| seen.contains(id));
        }
        Ok(Look::Open { tasks, rev })
    }

    /// Whether anything the worker signs counts.
    fn check_key(&self, verifier: &Verifier) -> Result<(), String> {
        let trust = verifier.trust_policy();
        let (id, person) = (self.config.key.key_id(), &self.config.person);
        let mut keys = trust.keys.iter();
        let listed = keys.find(|k| {
            (&k.key_id, k.role, k.subject.as_str()) == (&id, Role::Agent, person.as_str())
        });
        let why = match listed {
            None => "is not listed for",
            Some(_) if trust.revoked.iter().any(|r| r.key_id == id) => "is revoked for",
            Some(k) if k.not_after.is_some_and(|t| t < Utc::now()) => "has expired for",
            Some(_) => return Ok(()),
        };
        Err(format!(
            "claiming nothing: by version {} of the trust policy, key {id} {why} the agent of \
             {person}, so no patch it signs is accepted",
            trust.version
        ))
    }

    /// Drops the realms whose merge actor would turn every patch of this person down, because
    /// the policy in force does not name him, and says why. Where nobody has published any
    /// policy yet, nobody has said no.
    async fn retain_admitted(
        &self,
        verifier: &Verifier,
        realms: &mut Vec<String>,
    ) -> Result<BTreeSet<String>, WorkerError> {
        let mut complaints = BTreeSet::new();
        if realms.is_empty() {
            return Ok(complaints);
        }
        let which = realms.iter().map(Value::from).collect();
        let policies = Policy::template_in(&self.config.space).realm(Constraint::In(which));
        let policies = scan_pages(&self.space, &policies, SCAN).await?.items;
        let person = &self.config.person;
        realms.retain(|realm| {
            let mut of_it = policies.iter().filter(|p| p.realm == *realm).peekable();
            if of_it.peek().is_none() {
                return true;
            }
            let signed = of_it.filter_map(|p| p.verify(verifier).ok());
            let signed = signed.filter_map(|v| v.get::<mas_trust::Policy>().cloned());
            let why = match signed.max_by_key(|p| p.version) {
                Some(policy) if policy.patch_from.contains(person) => return true,
                Some(policy) => format!(
                    "version {} of its policy does not name {person} in patch_from",
                    policy.version
                ),
                None => "no owner of it has signed any of its policies".into(),
            };
            complaints.insert(format!(
                "claiming nothing in realm {realm:?}, except by delegation: {why}"
            ));
            false
        });
        Ok(complaints)
    }

    /// Tells the log what was not told at the last look.
    fn complain(&self, complaints: BTreeSet<String>) {
        let mut state = self.state();
        for why in complaints.difference(&state.complaints) {
            tracing::warn!(principal = %self.config.principal, "{why}");
        }
        state.complaints = complaints;
    }

    /// Delegations to this person that hold, as far as the worker can tell, for other realms
    /// than these. What they allow is known if there is a verifier.
    async fn delegations(
        &self,
        realms: &[String],
    ) -> Result<Vec<(Typed<Delegation>, Option<mas_trust::Delegation>)>, WorkerError> {
        let mine = Delegation::template_in(&self.config.space).grantee(self.config.person.as_str());
        let verifier = self.verifier();
        let found = scan_kind(&self.space, &mine, SCAN).await?.items;
        Ok(found
            .into_iter()
            .filter(|d| !realms.contains(&d.realm))
            .filter_map(|d| match check_delegation(verifier.as_ref(), &d) {
                Ok(permission) => Some((d, permission)),
                Err(why) => {
                    tracing::warn!(id = d.id(), realm = %d.realm, %why, "delegation ignored");
                    None
                }
            })
            .collect())
    }

    /// Everything that people have not settled yet.
    async fn open_problems(&self) -> Result<Vec<Typed<Problem>>, WorkerError> {
        let open = Problem::template_in(&self.config.space).state(IssueState::Open);
        // All of them: anybody can raise as many as he likes.
        Ok(scan_pages(&self.space, &open, SCAN).await?.items)
    }

    /// Realms in which a patch of this worker for a contract is waiting for its verdict, unless it
    /// has been waiting for long and nobody is judging it.
    async fn realms_with_a_patch(&self) -> Result<BTreeSet<String>, WorkerError> {
        let mine = Patch::template_in(&self.config.space).author(self.config.person.as_str());
        let found = scan_kind(&self.space, &mine, SCAN).await?;
        let since = Utc::now()
            .timestamp_millis()
            .saturating_sub(i64::try_from(self.config.patch_wait.as_millis()).unwrap_or(i64::MAX));
        Ok(found
            .items
            .into_iter()
            .filter(|p| !p.role.is_for_ticket() && p.envelope.author == self.config.principal)
            .filter(|p| p.envelope.created_at.0 > since || p.envelope.lease.is_some())
            .map(|p| p.item.realm)
            .collect())
    }

    /// Adopts the newest trust policy in the space that the root signed. There is no way back
    /// to an older one.
    async fn refresh_trust(&self) -> Result<(), WorkerError> {
        if self.config.verifier.is_none() {
            return Ok(());
        }
        let policies = TrustPolicy::template_in(&self.config.space);
        let found = scan_kind(&self.space, &policies, SCAN).await?.items;
        // An update takes effect completely or not at all.
        let mut verifier = self.verifier.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(verifier) = verifier.as_mut() {
            for (id, error) in adopt(verifier, &found) {
                tracing::debug!(id, %error, "ignoring a trust policy");
            }
        }
        Ok(())
    }

    /// The verifier with the newest trust policy known.
    pub(crate) fn verifier(&self) -> Option<Verifier> {
        let verifier = self.verifier.lock().unwrap_or_else(PoisonError::into_inner);
        verifier.clone()
    }

    fn is_left_alone(&self, id: u64) -> bool {
        self.state()
            .returned
            .get(&id)
            .is_some_and(|r| r.refusals >= self.config.max_refusals || Instant::now() < r.retry_at)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // --- capacity ---------------------------------------------------------------------------

    fn capacity(&self, state: CapacityState, resets_at: Option<DateTime<Utc>>) -> Capacity {
        Capacity {
            person: self.config.person.clone(),
            mode: mode(self.caps.mode).into(),
            provider: self.caps.provider.clone(),
            state,
            resets_at,
        }
    }

    /// This person's capacity in this mode: one tuple, shared by all workers of the person.
    fn capacity_template(&self) -> TemplateOf<Capacity> {
        Capacity::template_in(&self.config.space)
            .person(self.config.person.as_str())
            .mode(mode(self.caps.mode))
    }

    /// A limit that concerns this worker.
    fn limit_template(&self) -> TemplateOf<Capacity> {
        self.capacity_template()
            .provider(self.caps.provider.as_str())
            .state(CapacityState::Limit)
    }

    /// Until when nothing may be claimed: a limit this worker ran into, or one another
    /// worker of the person published.
    async fn limited(&self) -> Result<Option<DateTime<Utc>>, WorkerError> {
        {
            let mut state = self.state();
            match state.limited {
                Some((end, until)) if Instant::now() < end => return Ok(Some(until)),
                _ => state.limited = None,
            }
        }
        let found = self.space.rd(&self.limit_template(), NOW).await?;
        Ok(found.map(|stored| self.end_of_limit(&stored)))
    }

    fn end_of_limit(&self, stored: &mas_core::Stored) -> DateTime<Utc> {
        stored
            .envelope
            .expires_at
            .and_then(|t| DateTime::from_timestamp_millis(t.0))
            .unwrap_or_else(|| Utc::now() + self.config.limit_default)
    }

    /// Publishes or refreshes `available`. Leaves a limit in place, whose end it returns.
    pub(crate) async fn publish_available(&self) -> Result<Option<DateTime<Utc>>, WorkerError> {
        let not_limited = self
            .capacity_template()
            .state([CapacityState::Available, CapacityState::Busy]);
        let new = self.capacity(CapacityState::Available, None);
        let there = self
            .replace_capacity(not_limited, &new, self.config.capacity_ttl)
            .await?;
        self.state().published = Some(Instant::now());
        // The tuple's key does not include the provider, so a limit at another provider is
        // in the way of the news, but not of the work.
        Ok(there
            .filter(|stored| stored.tuple.get_str("provider") == Some(&self.caps.provider))
            .map(|stored| self.end_of_limit(&stored)))
    }

    /// Stops claiming, here at once and through the space also in the person's other
    /// workers. Returns when it ends, which is later than asked for if a longer limit is
    /// known.
    pub(crate) async fn publish_limit(&self, resets_at: Option<DateTime<Utc>>) -> DateTime<Utc> {
        let now = Utc::now();
        let ttl = limit_ttl(resets_at, now, &self.config);
        let until = now + ttl;
        let mut until = self.pause(until);
        let new = self.capacity(CapacityState::Limit, resets_at);
        match self.replace_by_limit(&new, ttl, until).await {
            Ok(None) => {}
            Ok(Some(longer)) => until = self.pause(longer),
            Err(error) => tracing::warn!(%error, "cannot publish the limit"),
        }
        // Say `available` again as soon as it is over.
        self.state().published = None;
        until
    }

    /// Claims nothing until then, or until the end of a longer pause, which is returned.
    fn pause(&self, until: DateTime<Utc>) -> DateTime<Utc> {
        let mut state = self.state();
        match state.limited {
            Some((_, longer)) if longer >= until => longer,
            _ => {
                let rest = (until - Utc::now()).to_std().unwrap_or_default();
                state.limited = Some((Instant::now() + rest, until));
                until
            }
        }
    }

    /// Replaces the person's capacity, unless it is a limit at the same provider that
    /// lasts beyond `until`: then it stays, and its end is returned.
    async fn replace_by_limit(
        &self,
        new: &Capacity,
        ttl: Duration,
        until: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>, WorkerError> {
        let tuple = new.to_tuple(&self.config.space)?;
        let opts = OutOpts {
            dedup: new.dedup_key(),
            ..OutOpts::new().ttl(ttl)
        };
        for _ in 0..RACES {
            let Some(old) = self.space.rd(&self.capacity_template(), NOW).await? else {
                if self.space.out(tuple.clone(), opts.clone()).await?.created {
                    return Ok(None);
                }
                continue;
            };
            let end = self.end_of_limit(&old);
            if self.limit_template().matches(&old) && end > until {
                return Ok(Some(end));
            }
            let step = Step::new()
                .take(Template::new(&self.config.space, Capacity::KIND).id(old.id()))
                .out_with(tuple.clone(), opts.clone());
            if self.space.step(&step, NOW).await?.is_some() {
                return Ok(None);
            }
        }
        tracing::warn!("other workers keep changing the capacity");
        Ok(None)
    }

    /// Replaces what matches `old`, if anything. Returns the tuple that is in the way.
    async fn replace_capacity(
        &self,
        old: TemplateOf<Capacity>,
        new: &Capacity,
        ttl: Duration,
    ) -> Result<Option<mas_core::Stored>, WorkerError> {
        let tuple = new.to_tuple(&self.config.space)?;
        let opts = OutOpts {
            dedup: new.dedup_key(),
            ..OutOpts::new().ttl(ttl)
        };
        let step = Step::new()
            .take(old.clone().into())
            .out_with(tuple.clone(), opts.clone());
        for _ in 0..RACES {
            if self.space.step(&step, NOW).await?.is_some() {
                return Ok(None);
            }
            let out = self.space.out(tuple.clone(), opts.clone()).await?;
            if out.created {
                return Ok(None);
            }
            // One that does match appeared after the step.
            if !old.matches(&out.tuple) {
                return Ok(Some(out.tuple));
            }
        }
        tracing::warn!("other workers keep changing the capacity");
        Ok(None)
    }
}

impl Returned {
    fn after(before: Option<Self>, refused: bool, backoff: Duration) -> Self {
        let (refusals, starts) = before.map_or((0, 0), |r| (r.refusals, r.starts));
        let (refusals, starts) = if refused {
            (refusals.saturating_add(1), 0)
        } else {
            (refusals, starts.saturating_add(1))
        };
        let (count, max) = if refused {
            (refusals, MAX_BACKOFF)
        } else {
            (starts, MAX_IDLE_BACKOFF)
        };
        let factor = 1u32.checked_shl(count - 1).unwrap_or(u32::MAX);
        let pause = backoff.saturating_mul(factor).min(max);
        Returned {
            refusals,
            starts,
            retry_at: Instant::now() + pause,
        }
    }
}

/// Whether workers of one person do this one at a time in a realm, and wait for the verdict on a
/// patch of this kind before the next. What was begun at an older head of the branch than that of
/// the merge would have to be done again. Not so with tickets: the merge actor puts their patches
/// on top of whatever is there by then. Nor does anything wait for work on a ticket. That could
/// move the branch as well, but there is always some of it, and a contract would never get its turn.
fn takes_turns(task: &Task) -> bool {
    !task.role.is_for_ticket()
}

/// Whether anybody will look at what comes of a task. A report on one for a ticket counts only if
/// the flow rules or the merge actor have put that task out, an owner's word is not enough.
fn counts(verifier: &Verifier, task: &Typed<Task>) -> bool {
    let (envelope, realm) = (&task.envelope, &task.realm);
    if task.role.is_for_ticket() {
        return envelope.role == roles::FLOW || written_by_merge_actor(verifier, envelope, realm);
    }
    in_charge(verifier, envelope, realm)
}

/// Saves the person from working for nothing. The merge actor is what enforces delegations.
/// Returns what was signed, if there is a verifier.
fn check_delegation(
    verifier: Option<&Verifier>,
    delegation: &Typed<Delegation>,
) -> Result<Option<mas_trust::Delegation>, String> {
    let Some(verifier) = verifier else {
        return Ok(None);
    };
    let verified = delegation.verify(verifier).map_err(|e| e.to_string())?;
    if !written_by_owner(verifier, &delegation.envelope, &delegation.realm) {
        // The signature cannot be taken back, but the tuple can.
        return Err("it was not put up by the realm's owner".into());
    }
    match verified.get::<mas_trust::Delegation>() {
        Some(d) if Utc::now() >= d.expires_at => Err(format!("it expired at {}", d.expires_at)),
        Some(d) => Ok(Some(d.clone())),
        None => Err("it is no delegation".into()),
    }
}

/// How long a limit is respected: until it resets, within bounds.
fn limit_ttl(
    resets_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    config: &WorkerConfig,
) -> Duration {
    resets_at
        .and_then(|t| (t - now).to_std().ok())
        // Over already, although the provider just refused: it does not know either.
        .filter(|d| !d.is_zero())
        .map_or(config.limit_default, |d| d.max(Duration::from_secs(1)))
        .min(config.limit_max)
}

/// The value recorded in tuples.
pub(crate) fn mode(mode: Mode) -> &'static str {
    match mode {
        Mode::Api => "api",
        Mode::Seat => "seat",
        Mode::Mock => "mock",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mas_harness::MockHarness;
    use mas_trust::KeyPair;

    fn config() -> WorkerConfig {
        let harness = Arc::new(MockHarness::from_fn(|_, _| Vec::new()));
        WorkerConfig::new(
            "bob",
            "agent-bob",
            KeyPair::generate(),
            ["b"],
            "/tmp",
            harness,
        )
    }

    #[test]
    fn limits_end_within_bounds() {
        let config = config();
        let now = Utc::now();
        let ttl = |secs: i64| {
            let at = now + chrono::TimeDelta::seconds(secs);
            limit_ttl(Some(at), now, &config)
        };
        assert_eq!(ttl(3600), Duration::from_secs(3600));
        assert_eq!(ttl(i64::from(u32::MAX)), config.limit_max);
        assert_eq!(ttl(-5), config.limit_default);
        assert_eq!(limit_ttl(None, now, &config), config.limit_default);
    }

    #[test]
    fn failing_to_start_is_no_refusal() {
        let backoff = Duration::from_secs(5);
        let mut r = None;
        for _ in 0..100 {
            r = Some(Returned::after(r, false, backoff));
        }
        let g = r.unwrap();
        assert_eq!((g.refusals, g.starts), (0, 100));
        assert!(g.retry_at <= Instant::now() + MAX_IDLE_BACKOFF);
        let g = Returned::after(r, true, backoff);
        assert_eq!((g.refusals, g.starts), (1, 0));
        assert!(g.retry_at <= Instant::now() + backoff);
    }

    #[test]
    fn refuses_senseless_configurations() {
        config().check().unwrap();
        let mut c = config();
        c.renew_interval = c.lease_ttl;
        assert!(c.check().is_err());
        let mut c = config();
        c.poll_interval = Duration::ZERO;
        assert!(c.check().is_err());
        for name in ["", "A=B", "A\0", "PATH", "HOME", "MAS_OLD_PATH"] {
            let mut c = config();
            c.test_env = [(name.to_owned(), "x".to_owned())].into();
            assert!(c.check().unwrap_err().contains("test_env"), "{name}");
        }
        let mut c = config();
        c.test_env = [("KUBEBUILDER_ASSETS".to_owned(), "/opt".to_owned())].into();
        c.check().unwrap();
    }
}
