use std::collections::HashMap;
use std::future::Future;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mas_core::{Claimed, Constraint, MetaKey, Range, Space, SpaceError, Template, Value};
use mas_trust::{
    evaluate_with, forbidden_paths, is_patch_author_admitted, Admission, Digest, KeyPair,
    PublicKey, VerifiedStatement, Verifier,
};
use mas_vocab::kinds::{self, VerifyRequest};
use mas_vocab::{BlobError, BlobStore, Candidate, Git, GitError, Kind, Typed};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::config::{reason, Checkpoint, Halt, Outcome};
use crate::rules::Rules;
use crate::settle::cut;
use crate::{MergeConfig, MergeError, Report};

/// Most patches considered for one claim.
const PATCHES: usize = 1_000;
/// Longest reason given when releasing a patch.
const MAX_RELEASE_REASON: usize = 200;
/// Enough to notice that something happened; the evidence itself is read by scans.
const EVENTS: usize = 1;
/// How often in one attempt a decision may come too late because the rules have changed.
const OVERTAKEN: u32 = 20;

type Hook = Arc<dyn Fn(Checkpoint) -> ControlFlow<()> + Send + Sync>;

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

    /// Reconciles and then processes patches until cancelled. Errors are logged and
    /// retried; only [`MergeError::Stopped`] is returned.
    pub async fn run(&self, cancel: &CancellationToken) -> Result<(), MergeError> {
        let mut reconcile_at = Instant::now();
        while !cancel.is_cancelled() {
            let result = if Instant::now() >= reconcile_at {
                reconcile_at = Instant::now() + self.config.reconcile_every;
                self.reconcile(cancel).await
            } else {
                let wait = reconcile_at.saturating_duration_since(Instant::now());
                let one = self.process_one(wait, cancel).await;
                one.map(|report| report.into_iter().collect())
            };
            match result {
                Ok(reports) => {
                    for r in reports {
                        tracing::info!(
                            realm = self.config.realm,
                            patch = r.patch,
                            "{:?}",
                            r.outcome
                        );
                    }
                }
                Err(e @ MergeError::Stopped(_)) => return Err(e),
                Err(e) => {
                    tracing::warn!(realm = self.config.realm, "{e}");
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
        Ok(Some(Report {
            patch: claimed.id(),
            outcome,
        }))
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
        let release = self.space.release(claimed.id(), claimed.fence, &reason);
        if let Err(e) = release.await {
            // The lease will run out by itself.
            tracing::debug!(patch = claimed.id(), "releasing: {e}");
        }
        Ok(outcome)
    }

    /// Renews the lease until that fails for good.
    async fn lease_lost(&self, claimed: &Claimed) {
        let ttl = self.config.lease;
        let mut renewed = Instant::now();
        loop {
            tokio::time::sleep(ttl / 3).await;
            match self.space.renew(claimed.id(), claimed.fence, ttl).await {
                Ok(_) => renewed = Instant::now(),
                Err(SpaceError::LeaseLost { .. }) => return,
                Err(e) => {
                    tracing::warn!(patch = claimed.id(), "renewing the lease: {e}");
                    if renewed.elapsed() >= ttl {
                        return;
                    }
                }
            }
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
        if let Some(intent) = intents.find(|i| i.patch == claimed.id()) {
            return self.resolve(&rules, &intent, Some(claimed)).await;
        }
        match self.judge(&rules, claimed).await {
            Ok((rules, intent)) => self.land(&rules, &intent, Some(claimed)).await,
            Err(Halt::Reject { reason, detail }) => {
                let patch = Some(&claimed.tuple);
                self.reject(&rules, Some(claimed), None, patch, reason, detail)
                    .await
            }
            Err(Halt::Defer(why)) => Ok(Outcome::Deferred { why }),
            Err(Halt::Fail(e)) => Err(e),
        }
    }

    /// Steps 2 to 8 of the loop: from the patch to the verdict and the merge intent.
    /// Returns the rules the decision was made by.
    async fn judge(
        &self,
        first: &Rules,
        claimed: &Claimed,
    ) -> Result<(Rules, Typed<kinds::MergeIntent>), Halt> {
        let patch = Typed::<kinds::Patch>::try_from(claimed.tuple.clone())
            .map_err(|e| Halt::reject(reason::BAD_SIGNATURE, e))?;
        // Again below; here it keeps unsigned diffs away from git.
        patch
            .verify(&first.verifier)
            .map_err(|e| Halt::reject(reason::BAD_SIGNATURE, e))?;
        let candidate = self.candidate(first, &patch).await?;

        let deadline = Instant::now() + self.config.evidence_timeout;
        let any = kinds::Evidence::template_in(&self.config.space)
            .contract(&patch.contract)
            .target(&patch.target);
        let mut published = false;
        let mut requested = false;
        let mut asked: Vec<VerifyRequest> = Vec::new();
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
            self.admit(&rules, &patch, &candidate.touched).await?;
            let plan = self.plan(&rules, &patch, &candidate.commit, false).await?;
            if !published {
                self.bounded(self.git.publish(&candidate)).await?;
                published = true;
                self.checkpoint(Checkpoint::Published)?;
            }

            // Whatever comes after this revision wakes the wait below.
            let seen = self.space.scan(&any, 0).await?.rev;
            let found = self.gather(&rules.verifier, &plan.requests).await?;
            for request in &found.unproven {
                if !asked.contains(request) {
                    self.ask(request).await?;
                    asked.push((*request).clone());
                }
            }
            if !requested {
                requested = true;
                self.checkpoint(Checkpoint::Requested)?;
            }

            if found.unproven.is_empty() {
                let evaluation =
                    evaluate_with(&rules.policy, &plan.extra, &plan.context, &found.statements);
                if let Some(why) = evaluation.blocked {
                    // The policy admits nothing at all, which is not the patch's fault.
                    return Err(Halt::Defer(why));
                }
                if !evaluation.satisfied {
                    let detail = evaluation.explain();
                    return Err(Halt::reject(reason::POLICY_UNSATISFIED, detail));
                }
                let intent = self
                    .decide(
                        &rules,
                        claimed,
                        &patch,
                        &plan,
                        &evaluation,
                        &candidate.commit,
                    )
                    .await?;
                if let Some(intent) = intent {
                    self.checkpoint(Checkpoint::Decided)?;
                    return Ok((rules, intent));
                }
                overtaken += 1;
                if overtaken >= OVERTAKEN {
                    return Err(MergeError::Contended("decide on the patch").into());
                }
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Halt::Defer(found.missing()));
            }
            let wait = left.min(self.config.poll);
            self.space.events(&any, seen, EVENTS, wait).await?;
        }
    }

    /// The commit the patch amounts to, provided it is for the head of the branch.
    async fn candidate(
        &self,
        rules: &Rules,
        patch: &Typed<kinds::Patch>,
    ) -> Result<Candidate, Halt> {
        let realm = &rules.realm;
        let head = self.git.branch_head(&realm.repo_url, &realm.branch);
        let head = self.bounded(head).await?;
        let Some(head) = head else {
            let why = format!("the repository has no branch {}", realm.branch);
            return Err(MergeError::NotReady(why).into());
        };
        if head != patch.base {
            let detail = format!("the patch is for {}, the branch is at {head}", patch.base);
            return Err(Halt::reject(reason::STALE_BASE, detail));
        }

        let diff = match self.blobs.get(&patch.diff).await {
            Ok(diff) if Digest::of_bytes(&diff) == patch.diff => diff,
            Ok(_) => return Err(BlobError::Corrupt(patch.diff.clone()).into()),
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
        self.bounded(candidate).await.map_err(|e| match e {
            GitError::DoesNotApply(_) | GitError::EmptyDiff | GitError::Unsupported { .. } => {
                Halt::reject(reason::DOES_NOT_APPLY, e)
            }
            e => e.into(),
        })
    }

    /// Holds the author and the paths the diff really touches against policy and
    /// delegations.
    async fn admit(
        &self,
        rules: &Rules,
        patch: &Typed<kinds::Patch>,
        touched: &[String],
    ) -> Result<(), Halt> {
        let forbidden = forbidden_paths(&rules.policy, touched)?;
        if !forbidden.is_empty() {
            let detail = format!("the policy forbids touching {}", forbidden.join(", "));
            return Err(Halt::reject(reason::FORBIDDEN_PATH, detail));
        }
        let template = kinds::Delegation::template_in(&self.config.space)
            .realm(&patch.realm)
            .grantee(&patch.author);
        let delegations: Vec<VerifiedStatement> = self
            .all(&template)
            .await?
            .iter()
            .filter_map(|d| {
                d.verify(&rules.verifier)
                    .map_err(|e| tracing::warn!(id = d.id(), "ignoring a delegation: {e}"))
                    .ok()
            })
            .collect();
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
                if why.is_empty() {
                    detail.push_str(" and holds no delegation");
                }
                for (digest, refusal) in why {
                    detail.push_str(&format!("; {digest}: {refusal}"));
                }
                Err(Halt::reject(reason::AUTHOR_NOT_ADMITTED, detail))
            }
            _ => Ok(()),
        }
    }
}
