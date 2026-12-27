use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mas_core::{Claimed, Constraint, MetaKey, Range, Space, SpaceError, Stored, Template, Value};
use mas_trust::{
    evaluate_with, forbidden_paths, is_patch_author_admitted, Admission, KeyPair, PublicKey,
    TaskRole, VerifiedStatement, Verifier,
};
use mas_vocab::kinds::{self, VerifyRequest};
use mas_vocab::{
    written_by_owner, BlobError, BlobStore, CommitId, Framework, Git, GitError, Kind, RepoUrl,
    TestBehindLink, TestFiles, Typed,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::blame::others_hindered;
use crate::config::{reason, Checkpoint, Halt, Outcome};
use crate::evidence::Gathered;
use crate::rules::Rules;
use crate::settle::cut;
use crate::ticket::{is_unfit, Built};
use crate::waiting::Waiting;
use crate::{MergeConfig, MergeError, Report};

/// Most patches considered for one claim.
const PATCHES: usize = 1_000;
/// Longest reason given when releasing a patch. It is what tells people what a patch waits
/// for.
const MAX_RELEASE_REASON: usize = 1_000;
/// How long the same trouble is not logged again.
const QUIET: Duration = Duration::from_secs(60);
/// Enough to notice that something happened; the evidence itself is read by scans.
const EVENTS: usize = 1;
/// How often in one attempt a decision may come too late because the rules have changed.
const OVERTAKEN: u32 = 20;

/// How long what is under way may still take after cancellation. A space that hangs would
/// otherwise keep the actor from stopping.
const LAST_CALLS: Duration = Duration::from_secs(5);

/// Why a patch for a ticket is given back, or a merge is not carried out. Neither is lost.
pub(crate) fn has_moved(from: &CommitId, to: &CommitId) -> String {
    format!("the branch has moved from {from} to {to}; the patch is judged again there")
}

/// What the judgement of a patch comes to.
enum Decision {
    /// To be merged, by these rules.
    Merge(Box<(Rules, Typed<kinds::MergeIntent>)>),
    /// There is nothing more to do.
    Done(Outcome),
}

type Hook = Arc<dyn Fn(Checkpoint) -> ControlFlow<()> + Send + Sync>;

/// Does `work` to its end, but drops it if it is still going on some time after
/// cancellation; then `None`.
pub(crate) async fn hurry<T>(
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
) -> Option<T> {
    let too_late = async {
        cancel.cancelled().await;
        tokio::time::sleep(LAST_CALLS).await;
    };
    tokio::select! {
        biased;
        result = work => Some(result),
        () = too_late => None,
    }
}

/// The merge actor of one realm. See the crate documentation.
///
/// Several instances may serve the same realm; leases and compare-and-swap keep them from
/// merging twice.
pub struct MergeActor<S, B> {
    pub(crate) space: S,
    blobs: B,
    pub(crate) key: KeyPair,
    pub(crate) root: PublicKey,
    pub(crate) config: MergeConfig,
    pub(crate) git: Git,
    /// Kept between patches so that the trust policy never goes back.
    pub(crate) verifier: Mutex<Option<Verifier>>,
    /// Patches given back undecided, and when to look at them again.
    deferred: Mutex<HashMap<u64, Instant>>,
    /// Commits known to be in the history of others, as repository, head and commit.
    pub(crate) contained: Mutex<HashSet<(RepoUrl, CommitId, CommitId)>>,
    pub(crate) waiting: Mutex<Waiting>,
    hook: Option<Hook>,
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// `space` must act as a principal with role `merge-actor`, named like the subject of
    /// `key` in the trust policy. `root` is the pinned root key everything is verified
    /// against.
    pub fn new(space: S, blobs: B, key: KeyPair, root: PublicKey, config: MergeConfig) -> Self {
        MergeActor {
            space,
            blobs,
            key,
            root,
            config,
            git: Git::new(),
            verifier: Mutex::new(None),
            deferred: Mutex::new(HashMap::new()),
            contained: Mutex::new(HashSet::new()),
            waiting: Mutex::default(),
            hook: None,
        }
    }

    /// Calls `hook` at every [`Checkpoint`]. If it breaks, the actor stops there as if it
    /// had crashed: the call returns [`MergeError::Stopped`] and the lease stays behind.
    pub fn with_checkpoints(
        mut self,
        hook: impl Fn(Checkpoint) -> ControlFlow<()> + Send + Sync + 'static,
    ) -> Self {
        self.hook = Some(Arc::new(hook));
        self
    }

    /// Bounds a git operation: a remote that stops answering must not keep the patch
    /// leased for ever. Whether a push took effect is then unknown, as after a crash.
    pub(crate) async fn bounded<T>(
        &self,
        operation: impl Future<Output = Result<T, GitError>>,
    ) -> Result<T, GitError> {
        let limit = self.config.git_timeout;
        tokio::time::timeout(limit, operation)
            .await
            .unwrap_or_else(|_| {
                Err(GitError::Io {
                    what: "waiting for git".into(),
                    source: std::io::ErrorKind::TimedOut.into(),
                })
            })
    }

    /// The configuration.
    pub fn config(&self) -> &MergeConfig {
        &self.config
    }

    pub(crate) fn checkpoint(&self, at: Checkpoint) -> Result<(), MergeError> {
        match self.hook.as_ref().map(|hook| hook(at)) {
            Some(ControlFlow::Break(())) => Err(MergeError::Stopped(at)),
            _ => Ok(()),
        }
    }

    pub(crate) fn blobs(&self) -> &B {
        &self.blobs
    }

    /// Reconciles and then processes patches until cancelled. Errors are logged and
    /// retried; only [`MergeError::Stopped`] and a refusal by the space, see
    /// [`MergeError::is_refused`], are returned.
    pub async fn run(&self, cancel: &CancellationToken) -> Result<(), MergeError> {
        let mut reconcile_at = Instant::now();
        let mut trouble: Option<(String, Instant)> = None;
        while !cancel.is_cancelled() {
            let result = if Instant::now() >= reconcile_at {
                let reports = self.reconcile(cancel).await;
                // Counted from the end of the pass: however long one takes, patches get
                // their turn between two of them.
                reconcile_at = Instant::now() + self.config.reconcile_every;
                reports
            } else {
                let wait = reconcile_at.saturating_duration_since(Instant::now());
                let one = self.process_one(wait, cancel).await;
                one.map(|report| report.into_iter().collect())
            };
            match result {
                Ok(reports) => {
                    trouble = None;
                    for r in reports {
                        let realm = &self.config.realm;
                        tracing::info!(realm, "patch #{} {}", r.patch, r.outcome);
                    }
                }
                Err(e @ MergeError::Stopped(_)) => return Err(e),
                Err(e) if e.is_refused() => return Err(e),
                Err(e) => {
                    let e = e.to_string();
                    let known = |(old, at): &(String, Instant)| *old == e && at.elapsed() < QUIET;
                    if !trouble.as_ref().is_some_and(known) {
                        tracing::warn!(realm = self.config.realm, "{e}");
                        trouble = Some((e, Instant::now()));
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(self.config.poll) => {}
                        _ = cancel.cancelled() => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// Waits up to `wait` for a patch and takes it as far as possible. `None` if there was
    /// none, or on cancellation before one was claimed.
    ///
    /// Trouble with a claimed patch is reported as [`Outcome::Deferred`]; an error means
    /// that no patch could be claimed, or [`MergeError::Stopped`].
    pub async fn process_one(
        &self,
        wait: Duration,
        cancel: &CancellationToken,
    ) -> Result<Option<Report>, MergeError> {
        // First, so that an actor that cannot decide anything does not hold patches.
        let ready = async {
            self.rules().await?;
            self.next_patch(wait).await
        };
        let claimed = tokio::select! {
            c = ready => c?,
            _ = cancel.cancelled() => None,
        };
        let Some(claimed) = claimed else {
            return Ok(None);
        };
        let outcome = self
            .under_lease(&claimed, cancel, self.handle(&claimed))
            .await?;
        self.decided(claimed.id(), &outcome, cancel).await;
        Ok(Some(Report {
            patch: claimed.id(),
            outcome,
        }))
    }

    /// Once a patch is decided on, nobody waits for what was still to be run for it, unless
    /// another one needs the same.
    pub(crate) async fn decided(&self, patch: u64, outcome: &Outcome, cancel: &CancellationToken) {
        let over = matches!(
            outcome,
            Outcome::Merged { .. } | Outcome::TestsAccepted { .. } | Outcome::Rejected { .. }
        );
        if over {
            let work = async {
                self.waits_no_more(patch).await?;
                self.take_leftovers(&self.rules().await?).await
            };
            if let Some(Err(e)) = hurry(cancel, work).await {
                tracing::debug!(patch, "the next pass ends what is over: {e}");
            }
        }
    }

    /// Runs `work` while renewing the lease, and gives the patch back if it was not
    /// settled. Work is dropped where it stands when the lease is lost or on cancellation;
    /// what it had begun, the next attempt or the reconciler completes.
    pub(crate) async fn under_lease(
        &self,
        claimed: &Claimed,
        cancel: &CancellationToken,
        work: impl Future<Output = Result<Outcome, MergeError>>,
    ) -> Result<Outcome, MergeError> {
        let outcome = tokio::select! {
            biased;
            r = work => match r {
                Ok(outcome) => outcome,
                Err(e @ MergeError::Stopped(_)) => return Err(e),
                Err(e) if e.is_lease_lost() => Outcome::LeaseLost,
                Err(e) => Outcome::Deferred { why: e.to_string() },
            },
            _ = self.lease_lost(claimed) => Outcome::LeaseLost,
            _ = cancel.cancelled() => Outcome::Cancelled,
        };
        let why = match &outcome {
            Outcome::Deferred { why } => {
                let until = Instant::now() + self.config.retry_after;
                self.deferred().insert(claimed.id(), until);
                why.as_str()
            }
            Outcome::Cancelled => "cancelled",
            _ => return Ok(outcome),
        };
        let reason = cut(why.to_owned(), MAX_RELEASE_REASON);
        hurry(cancel, self.give_back(claimed, &reason, cancel)).await;
        Ok(outcome)
    }

    /// Releases a patch, however long the space takes to answer, unless cancelled.
    async fn give_back(&self, claimed: &Claimed, reason: &str, cancel: &CancellationToken) {
        loop {
            let release = self.space.release(claimed.id(), claimed.fence, reason);
            match release.await {
                Ok(()) => return,
                // Leases stand still while the hub is down, so this one may still be held
                // when it is back. If it ran out then, that would count as an attempt.
                Err(e @ SpaceError::Unavailable { .. }) if !cancel.is_cancelled() => {
                    let patch = claimed.id();
                    tracing::warn!(patch, "waiting for the space, to release the patch: {e}");
                    let pause = tokio::time::sleep(self.config.poll);
                    let _ = cancel.run_until_cancelled(pause).await;
                }
                Err(e) => {
                    tracing::debug!(patch = claimed.id(), "releasing: {e}");
                    return;
                }
            }
        }
    }

    /// Renews the lease until the space says that it is lost. Silence does not mean that:
    /// while the hub is down, leases stand still. If it is only out of reach and the lease
    /// runs out meanwhile, nothing can be decided or recorded under it any more.
    async fn lease_lost(&self, claimed: &Claimed) {
        let ttl = self.config.lease;
        let mut pause = ttl / 3;
        loop {
            tokio::time::sleep(pause).await;
            pause = match self.space.renew(claimed.id(), claimed.fence, ttl).await {
                Ok(_) => ttl / 3,
                Err(SpaceError::LeaseLost { .. }) => return,
                Err(e) => {
                    tracing::warn!(patch = claimed.id(), "renewing the lease: {e}");
                    ttl / 10
                }
            };
        }
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Instant>> {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Claims the oldest patch that this actor has not put off.
    async fn next_patch(&self, wait: Duration) -> Result<Option<Claimed>, MergeError> {
        let deadline = Instant::now() + wait;
        let patches = Template::new(&self.config.space, kinds::Patch::KIND)
            .eq("realm", self.config.realm.as_str());
        loop {
            let now = Instant::now();
            // Before the scan: a patch put off for longer is looked for by id, not waited
            // for.
            let resume = {
                let mut deferred = self.deferred();
                deferred.retain(|_, until| *until > now);
                deferred.values().min().copied()
            };
            let found = self
                .space
                .scan(&patches.clone().leased(false), PATCHES)
                .await?;
            let ready: Vec<Value> = {
                let deferred = self.deferred();
                let ids = found.tuples.iter().map(|s| s.id());
                ids.filter(|id| !deferred.contains_key(id))
                    .filter_map(|id| i64::try_from(id).ok().map(Value::Int))
                    .collect()
            };
            if !ready.is_empty() {
                let these = patches.clone().meta(MetaKey::Id, Constraint::In(ready));
                let claimed = self
                    .space
                    .claim(&these, self.config.lease, Duration::ZERO)
                    .await?;
                if claimed.is_some() {
                    return Ok(claimed);
                }
            }
            let until = resume.map_or(deadline, |r| r.min(deadline));
            let left = until
                .saturating_duration_since(Instant::now())
                .min(self.config.poll);
            if Instant::now() >= deadline {
                return Ok(None);
            }
            // Ids grow, so this matches only what is new.
            let last = found.tuples.last().map_or(0, |s| s.id());
            let newer = Range {
                min: i64::try_from(last).ok().map(|id| id.saturating_add(1)),
                max: None,
            };
            let new = patches.clone().meta(MetaKey::Id, Constraint::Range(newer));
            let claimed = self.space.claim(&new, self.config.lease, left).await?;
            if let Some(claimed) = claimed {
                return Ok(Some(claimed));
            }
        }
    }

    /// Decides on a claimed patch and carries the decision out.
    async fn handle(&self, claimed: &Claimed) -> Result<Outcome, MergeError> {
        let rules = self.rules().await?;
        // Intents, verdicts and records are its own only if their author is the one the key
        // belongs to. Under another name the actor could not repair any of its merges.
        let lease = claimed.tuple.envelope.lease.as_ref();
        if let Some(lease) = lease.filter(|l| l.holder != rules.identity) {
            return Err(MergeError::NotReady(format!(
                "principal {:?} is not named like the subject of its key, {:?}",
                lease.holder, rules.identity
            )));
        }
        // An earlier attempt may have got further. This comes before everything else: if
        // it moved the branch, the patch would now look stale.
        let mut intents = self.intents(&rules).await?.into_iter();
        let patience = self.config.evidence_timeout;
        if let Some(intent) = intents.find(|i| i.patch == claimed.id()) {
            return self.resolve(&rules, &intent, Some(claimed), patience).await;
        }
        self.settle(&rules, &claimed.tuple, Some(claimed), None, patience)
            .await
    }

    /// Judges a patch and carries the decision out. A patch that is not held is one the space
    /// has given up; then there is a `former` intent, from a decision that has not taken
    /// effect. The new decision replaces it. Waits for evidence as long as `patience` says.
    pub(crate) async fn settle(
        &self,
        rules: &Rules,
        patch: &Stored,
        held: Option<&Claimed>,
        former: Option<&Typed<kinds::MergeIntent>>,
        patience: Duration,
    ) -> Result<Outcome, MergeError> {
        match self.judge(rules, patch, held, former, patience).await {
            Ok(Decision::Merge(merge)) => self.land(&merge.0, &merge.1, held).await,
            Ok(Decision::Done(outcome)) => Ok(outcome),
            Err(Halt::Reject(why)) => {
                // The push of the former decision may have taken effect only now. What is in
                // the branch cannot be turned down any more.
                if let Some(intent) = former {
                    if self.has_landed(rules, intent).await? {
                        return self.complete(rules, intent, held).await;
                    }
                }
                self.reject(rules, held, former, Some(patch), why).await
            }
            Err(Halt::Defer(why)) => Ok(Outcome::Deferred { why }),
            Err(Halt::Fail(e)) => Err(e),
        }
    }

    /// Steps 2 to 8 of the loop: from the patch to the verdict and the merge intent. Tests for a
    /// ticket are put into force instead.
    async fn judge(
        &self,
        first: &Rules,
        offered: &Stored,
        held: Option<&Claimed>,
        former: Option<&Typed<kinds::MergeIntent>>,
        patience: Duration,
    ) -> Result<Decision, Halt> {
        let patch = Typed::<kinds::Patch>::try_from(offered.clone())
            .map_err(|e| Halt::reject(reason::BAD_SIGNATURE, e))?;
        // Again below; here it keeps unsigned diffs away from git.
        patch
            .verify(&first.verifier)
            .map_err(|e| Halt::reject(reason::BAD_SIGNATURE, e))?;
        let built = self.build(first, &patch).await?;
        let candidate = &built.candidate;
        let commits = (built.base.clone(), candidate.commit.clone());
        self.waiting().candidates.insert(patch.id(), commits);
        let mut looked = Instant::now();

        let deadline = Instant::now() + patience;
        let any = kinds::Evidence::template_in(&self.config.space)
            .contract(&patch.contract)
            .target(&patch.target);
        let mut published = false;
        let mut requested = false;
        // Each with the number of useless answers there were at the time.
        let mut asked: Vec<(VerifyRequest, usize)> = Vec::new();
        let mut overtaken = 0;
        // Waiting takes long, and meanwhile the author's key may be revoked or the policy
        // replaced. So each round goes through all the rules again as they are then.
        loop {
            let rules = self.rules().await?;
            if rules.realm.item != first.realm.item {
                let why = "the realm was redefined while the patch was being judged";
                return Err(Halt::Defer(why.into()));
            }
            patch
                .verify(&rules.verifier)
                .map_err(|e| Halt::reject(reason::BAD_SIGNATURE, e))?;
            self.admit(&rules, &patch, &built).await?;
            let commits = (&built.base, &candidate.commit);
            let plan = self.plan(&rules, &patch, commits, false).await?;
            if !published {
                self.bounded(self.git.publish(candidate)).await?;
                published = true;
                self.checkpoint(Checkpoint::Published)?;
            }

            // Whatever comes after this revision wakes the wait below.
            let seen = self.space.scan(&any, 0).await?.rev;
            let evaluate = |found: &Gathered<'_>| {
                found.unproven.is_empty().then(|| {
                    let (policy, extra) = (&rules.policy, &plan.extra);
                    evaluate_with(policy, extra, &plan.context, &found.statements())
                })
            };
            // Before a patch is blamed for a test that did not pass, the same is run without
            // the patch. All that is read together: what is new in one run can make another
            // one out of date, so that it has to be done again.
            let mut without = Vec::new();
            let (found, controls, evaluation) = loop {
                let (found, controls) = self.gather(&rules, plan.questions(), &without).await?;
                let evaluation = evaluate(&found);
                let mut more = match &evaluation {
                    Some(e) if !e.satisfied && e.blocked.is_none() => {
                        self.controls(&rules, &patch, &plan, &found)
                    }
                    _ => Vec::new(),
                };
                more.retain(|control| !without.contains(control));
                if more.is_empty() {
                    break (found, controls, evaluation);
                }
                drop((found, controls));
                without.extend(more);
            };
            self.wait_for(&rules, &patch, patch.id(), false, [&found, &controls])
                .await?;
            if let Some(halt) = self.quarrel(&rules, &found, &controls).await? {
                return Err(halt);
            }
            if let Some(halt) = self.hopeless(&rules, &patch, &plan, &found).await? {
                return Err(halt);
            }
            for (request, useless) in found.unproven.iter().chain(&controls.unproven) {
                let question = ((*request).clone(), *useless);
                if !asked.contains(&question) {
                    self.ask(request).await?;
                    asked.push(question);
                }
            }
            if !requested {
                requested = true;
                self.checkpoint(Checkpoint::Requested)?;
            }

            if let Some(evaluation) = evaluation.filter(|_| controls.unproven.is_empty()) {
                if let Some(why) = evaluation.blocked {
                    // The policy admits nothing at all, which is not the patch's fault.
                    return Err(Halt::Defer(why));
                }
                if let Some(halt) = others_hindered(&found).filter(|_| patch.role == TaskRole::Code)
                {
                    return Err(halt);
                }
                if !evaluation.satisfied {
                    // For a ticket, people read it as well if there is no other round, next to
                    // lines for contract changes that say nothing to them.
                    let why = match patch.role.is_for_ticket() {
                        true => evaluation.explain_missing(),
                        false => evaluation.explain(),
                    };
                    let blame = self.blame(&rules, &patch, &plan, &found, &controls, why);
                    return Err(blame.await?);
                }
                if patch.role == TaskRole::Test {
                    let accepted =
                        self.accept_tests(&rules, held, &patch, &plan, &evaluation, candidate);
                    if let Some(outcome) = accepted.await? {
                        return Ok(Decision::Done(outcome));
                    }
                } else {
                    if patch.role.is_for_ticket() {
                        self.tests_pass_again(&rules, &patch.contract).await?;
                    }
                    let intent = self
                        .decide(
                            &rules,
                            (held, former),
                            &patch,
                            &plan,
                            &evaluation,
                            &candidate.commit,
                        )
                        .await?;
                    if let Some(intent) = intent {
                        self.checkpoint(Checkpoint::Decided)?;
                        return Ok(Decision::Merge(Box::new((rules, intent))));
                    }
                }
                overtaken += 1;
                if overtaken >= OVERTAKEN {
                    return Err(MergeError::Contended("decide on the patch").into());
                }
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let missing = if found.unproven.is_empty() {
                    &controls
                } else {
                    &found
                };
                return Err(Halt::Defer(missing.missing()));
            }
            if looked.elapsed() >= self.config.head_every {
                match self.is_current(&rules, patch.role, &built.base).await {
                    // Evidence can come all the same, and landing compares once more.
                    Err(Halt::Fail(e)) => {
                        tracing::warn!(patch = patch.id(), "looking at the branch: {e}");
                    }
                    other => other?,
                }
                looked = Instant::now();
            }
            let wait = left.min(self.config.poll).min(self.config.head_every);
            self.space.events(&any, seen, EVENTS, wait).await?;
        }
    }

    /// Head of the realm's branch.
    pub(crate) async fn head(&self, rules: &Rules) -> Result<CommitId, MergeError> {
        let realm = &rules.realm;
        let head = self.git.branch_head(&realm.repo_url, &realm.branch);
        self.bounded(head).await?.ok_or_else(|| {
            let why = format!("the repository has no branch {}", realm.branch);
            MergeError::NotReady(why)
        })
    }

    /// Turns a patch down that is not for the head of the branch. One for a ticket is only given
    /// back, to be built on the new head.
    async fn is_current(&self, rules: &Rules, role: TaskRole, base: &CommitId) -> Result<(), Halt> {
        let head = self.head(rules).await?;
        if head == *base {
            return Ok(());
        }
        if role.is_for_ticket() {
            return Err(Halt::Defer(has_moved(base, &head)));
        }
        let detail = format!("the patch is for {base}, the branch is at {head}");
        Err(Halt::reject(reason::STALE_BASE, detail))
    }

    /// The commit the patch amounts to, provided it is for the head of the branch, or for a
    /// ticket.
    async fn build(&self, rules: &Rules, patch: &Typed<kinds::Patch>) -> Result<Built, Halt> {
        if patch.role.is_for_ticket() {
            return self.build_for_ticket(rules, patch).await;
        }
        self.is_current(rules, patch.role, &patch.base).await?;
        let realm = &rules.realm;
        let diff = match self.diff(&patch.diff).await {
            Ok(diff) => diff,
            Err(e @ BlobError::NotFound(_)) => {
                return Err(Halt::reject(reason::DOES_NOT_APPLY, e));
            }
            Err(e) => return Err(e.into()),
        };
        let candidate = self.git.build_candidate(
            &realm.repo_url,
            &patch.realm,
            &patch.base,
            &diff,
            patch.envelope.created_at,
        );
        let candidate = self
            .bounded(candidate)
            .await
            .map_err(|e| match is_unfit(&e) {
                true => Halt::reject(reason::DOES_NOT_APPLY, e),
                false => e.into(),
            })?;
        Ok(Built {
            base: patch.base.clone(),
            candidate,
            tests: None,
        })
    }

    /// The delegations of the realm to a person that are in force, and why others that an
    /// owner of the realm has put up are not.
    pub(crate) async fn delegations(
        &self,
        rules: &Rules,
        grantee: &str,
    ) -> Result<(Vec<VerifiedStatement>, Vec<String>), MergeError> {
        let template = kinds::Delegation::template_in(&self.config.space)
            .realm(&self.config.realm)
            .grantee(grantee);
        let found = self.all(&template).await?;
        // The signature cannot be taken back, but the tuple can. Whoever puts a withdrawn
        // delegation up again does not renew it.
        let by_owner = |d: &&Typed<kinds::Delegation>| {
            written_by_owner(&rules.verifier, &d.envelope, &d.realm)
        };
        let (mut in_force, mut ignored) = (Vec::new(), Vec::new());
        for d in found.iter().filter(by_owner) {
            match d.verify(&rules.verifier) {
                Ok(verified) => in_force.push(verified),
                Err(e) => {
                    tracing::warn!(id = d.id(), "ignoring a delegation: {e}");
                    ignored.push(format!("delegation tuple {} does not count: {e}", d.id()));
                }
            }
        }
        Ok((in_force, ignored))
    }

    /// Holds the author and the paths the diff really touches against policy and
    /// delegations.
    async fn admit(
        &self,
        rules: &Rules,
        patch: &Typed<kinds::Patch>,
        built: &Built,
    ) -> Result<(), Halt> {
        let candidate = &built.candidate;
        let touched = &candidate.touched;
        let (realm, dir) = (&rules.realm, rules.realm.test_dir.clone());
        // No runner takes a realm whose tests are not like that.
        let tests = Framework::named(&realm.framework)
            .and_then(|framework| TestFiles::new(framework, dir).ok());
        if patch.role.is_for_ticket() {
            self.admit_paths_for_ticket(rules, patch.role, built, tests.as_ref())?;
            if let Some(tests) = &built.tests {
                self.admit_tests(rules, &tests.patch).await?;
            }
            return self.admit_author(rules, patch, touched).await;
        }
        let mut forbidden = forbidden_paths(&rules.policy, touched)?;
        let behind = tests.map(|tests| candidate.tests_behind_links(&tests));
        let behind = behind.transpose();
        let behind = behind.map_err(|e| Halt::reject(reason::DOES_NOT_APPLY, e))?;
        for changed in behind.into_iter().flatten() {
            let TestBehindLink { test, file } = changed;
            if !forbidden_paths(&rules.policy, &[&test])?.is_empty() {
                forbidden.push(format!("{test}, where a symbolic link leads to {file}"));
            }
        }
        if !forbidden.is_empty() {
            let detail = format!("the policy forbids touching {}", forbidden.join(", "));
            return Err(Halt::reject(reason::FORBIDDEN_PATH, detail));
        }
        self.admit_author(rules, patch, touched).await
    }

    /// Turns the patch down unless the realm accepts work from its author.
    pub(crate) async fn admit_author(
        &self,
        rules: &Rules,
        patch: &Typed<kinds::Patch>,
        touched: &[String],
    ) -> Result<(), Halt> {
        // One is for a contract, and never for a ticket.
        let (delegations, ignored) = match patch.role.is_for_ticket() {
            true => (Vec::new(), Vec::new()),
            false => self.delegations(rules, &patch.author).await?,
        };
        // The hub's time of the offer, not this machine's.
        let Some(offered) = patch.observed().time else {
            let why = "the patch has no usable time";
            return Err(Halt::reject(reason::AUTHOR_NOT_ADMITTED, why));
        };
        match is_patch_author_admitted(
            &rules.policy,
            &patch.author,
            &delegations,
            offered,
            &patch.contract,
            touched,
        ) {
            Admission::Refused(why) => {
                let mut detail = format!("{} is not in patch_from", patch.author);
                if patch.role.is_for_ticket() {
                    detail.push_str(", and no delegation is about tickets");
                } else if why.is_empty() {
                    detail.push_str(" and holds no delegation");
                }
                for (digest, refusal) in why {
                    detail.push_str(&format!("; {digest}: {refusal}"));
                }
                for why in ignored {
                    detail.push_str(&format!("; {why}"));
                }
                Err(Halt::reject(reason::AUTHOR_NOT_ADMITTED, detail))
            }
            _ => Ok(()),
        }
    }
}
