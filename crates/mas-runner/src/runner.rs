//! Claiming requests, keeping their leases and completing them.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mas_core::{Claimed, Constraint, MetaKey, Range, Space, SpaceError, Step, Template};
use mas_go::Missing;
use mas_trust::{Digest, KeyPair, Role, TestResult, TrustPolicy, Verifier};
use mas_vocab::kinds::{self, VerifyRequest};
use mas_vocab::{adopt, scan_kind, BlobStore, Kind, StepExt, Typed, VocabError, DEFAULT_SPACE};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::adapter::Sandbox;
use crate::execute::{Product, Trouble};
use crate::process::hide_own_memory;

/// Bounds one attempt at completing a request or giving it back.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Requests looked through for one that is not waiting for its retry.
const SCAN_LIMIT: usize = 1000;

/// The interpreter unless another is asked for.
pub(crate) const PYTHON: &str = "python3";
/// The go command unless another is asked for.
pub(crate) const GO: &str = "go";
/// Limits unless others are asked for.
pub(crate) const RUN_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const PREPARE_TIMEOUT: Duration = Duration::from_secs(600);

/// Settings of a [`Runner`].
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// Tuple space the requests are in.
    pub space: String,
    /// Identifier of the kernel's space, the audience of the evidence.
    pub space_id: String,
    /// Lease time of a request. It is renewed three times as often.
    pub lease: Duration,
    /// How long [`Runner::run_once`] waits for a request.
    pub claim_wait: Duration,
    /// Wall-clock limit of one run of a kit, and of listing its tests in Python. In Go building
    /// is part of a run: each has a new checkout, whose packages Go has to compile again. Only
    /// what they need from elsewhere is there already.
    pub run_timeout: Duration,
    /// Limit for everything before the runs of a request: its repositories, for Go also its
    /// modules, and listing the tests. For Go all of it is built then, which takes long the
    /// first time.
    pub prepare_timeout: Duration,
    /// Most runs a request may ask for.
    pub max_runs: u32,
    /// Most output kept per run, in bytes.
    pub log_limit: usize,
    /// How long a request is left alone after it could not be carried out. Doubles each
    /// time, up to `retry_max`.
    pub retry_base: Duration,
    /// Upper bound of that time.
    pub retry_max: Duration,
    /// How long a version of a module that does not exist may still turn up. If a patch names one,
    /// its requests are given back for that long, and then the run counts as failed. This is
    /// counted from when this runner has noticed, and forgotten when it stops.
    pub version_patience: Duration,
    /// Python interpreter; see [`interpreter`] for the difference between a bare name and a
    /// path.
    pub python: PathBuf,
    /// The go command; see [`mas_go::Go::find`]. The caches it uses are those that it has in
    /// the environment of this process.
    pub go: PathBuf,
    /// Variables for downloading modules, such as `GOPRIVATE` and `GOPROXY`, on top of those of
    /// this process. Tests do not get them.
    pub go_env: BTreeMap<String, String>,
    /// Variables for the tests besides those of section 11.5, which they do not override, such
    /// as `KUBEBUILDER_ASSETS`. The code of every patch can read them.
    pub test_env: BTreeMap<String, String>,
    /// `PATH` given to the tests.
    pub test_path: OsString,
    /// Where checkouts are made. Must exist. A path of at most 35 characters leaves those of the
    /// directories that tests in Go make short enough for sockets, see [`mas_go::Go::environment`].
    pub work_dir: PathBuf,
}

impl RunnerConfig {
    /// Defaults for the space with the given identifier.
    pub fn new(space_id: impl Into<String>) -> Self {
        RunnerConfig {
            space: DEFAULT_SPACE.into(),
            space_id: space_id.into(),
            lease: Duration::from_secs(60),
            claim_wait: Duration::from_secs(30),
            run_timeout: RUN_TIMEOUT,
            prepare_timeout: PREPARE_TIMEOUT,
            max_runs: 100,
            log_limit: 1 << 20,
            retry_base: Duration::from_secs(2),
            retry_max: Duration::from_secs(300),
            version_patience: Duration::from_secs(1800),
            python: PYTHON.into(),
            go: GO.into(),
            go_env: BTreeMap::new(),
            test_env: BTreeMap::new(),
            test_path: mas_go::TEST_PATH.into(),
            work_dir: std::env::temp_dir(),
        }
    }
}

/// Why a runner cannot be set up.
#[derive(Debug, thiserror::Error)]
pub enum RunnerError {
    /// Nobody would accept what it signs.
    #[error("the trust policy lists key {0} not as a runner's")]
    NotARunnerKey(String),
    /// The key has expired or is revoked.
    #[error("the trust policy no longer accepts key {key_id}: {why}")]
    KeyNotAccepted {
        /// The key.
        key_id: String,
        /// What is wrong with it.
        why: String,
    },
    /// The interpreter is missing.
    #[error("no program {} found, which tests in Python need", .0.display())]
    NoPython(PathBuf),
    /// The go command that was asked for is missing.
    #[error("no program {} found, which tests in Go need", .0.display())]
    NoGo(PathBuf),
    /// The directory for checkouts is unusable.
    #[error("work directory {}: {source}", .path.display())]
    WorkDir {
        /// The directory.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
}

/// A request that was claimed, and what became of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Processed {
    /// Id of the request tuple.
    pub request: u64,
    /// What became of it.
    pub outcome: Outcome,
}

/// How the processing of a request ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The request was consumed and evidence published.
    Evidence {
        /// What was observed.
        result: TestResult,
        /// Digest of the signed statement.
        statement: Digest,
    },
    /// The request was given back, or will be when its lease runs out. Nothing was
    /// published, with the exception described at [`Outcome::LeaseLost`].
    Released {
        /// Why.
        reason: String,
    },
    /// The lease was lost, so the result was discarded. Nothing was published, unless the
    /// space stopped answering while the evidence was handed in: if it does not answer
    /// again before the runner is cancelled, the runner cannot tell. The evidence is then
    /// in the space or the request is, never both.
    LeaseLost,
}

/// One line for a log or a terminal.
impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Evidence { result, statement } => {
                write!(f, "tests {result}, signed evidence {statement}")
            }
            Outcome::Released { reason } => write!(f, "given back: {reason}"),
            Outcome::LeaseLost => f.write_str("the lease was lost, the result is discarded"),
        }
    }
}

/// Failures of a request and when to try it again.
struct Retry {
    failures: u32,
    at: Instant,
    /// Since when it is known of versions of modules that they do not exist.
    absent: HashMap<(String, String), Instant>,
}

impl Retry {
    fn new() -> Self {
        Retry {
            failures: 0,
            at: Instant::now(),
            absent: HashMap::new(),
        }
    }

    /// How long it has been known of all these versions that they do not exist, for the one that was
    /// noticed last. `None` without any.
    fn waited_for(&mut self, modules: &[Missing], now: Instant) -> Option<Duration> {
        let since = modules.iter().map(|m| {
            let version = (m.module.clone(), m.version.clone());
            *self.absent.entry(version).or_insert(now)
        });
        since
            .max()
            .map(|since| now.saturating_duration_since(since))
    }

    /// Whether to go on keeping this after `now`: it is not over, or was so for less than `keep`.
    fn matters(&self, now: Instant, keep: Duration) -> bool {
        self.at > now || now.saturating_duration_since(self.at) < keep
    }
}

/// Executes `verify-request`s and signs `evidence`. See the crate documentation.
///
/// Its requests are processed one at a time; use several runners for more.
pub struct Runner {
    pub(crate) space: Arc<dyn Space>,
    pub(crate) blobs: Arc<dyn BlobStore>,
    pub(crate) key: KeyPair,
    pub(crate) identity: String,
    /// Has the newest trust policy found so far.
    verifier: Mutex<Verifier>,
    pub(crate) config: RunnerConfig,
    pub(crate) sandbox: Sandbox,
    retries: Mutex<HashMap<u64, Retry>>,
}

impl Runner {
    /// Sets up a runner. `key` must be a runner's key according to the verifier's trust
    /// policy, neither expired nor revoked, not even from a later revision on. The policy
    /// also supplies the runner's identity and trust domain. Newer trust policies are
    /// picked up from the space.
    ///
    /// On Linux this makes the whole process non-dumpable, so that the code it tests cannot
    /// read the key from its memory.
    pub fn new(
        space: Arc<dyn Space>,
        blobs: Arc<dyn BlobStore>,
        key: KeyPair,
        verifier: Verifier,
        mut config: RunnerConfig,
    ) -> Result<Self, RunnerError> {
        hide_own_memory();
        let id = key.key_id();
        let identity = verifier
            .trust_policy()
            .keys
            .iter()
            .find(|k| k.key_id == id && k.role == Role::Runner)
            .map(|k| k.subject.clone())
            .ok_or_else(|| RunnerError::NotARunnerKey(id.to_string()))?;
        if let Some(why) = key_trouble(verifier.trust_policy(), &key, &identity, None) {
            return Err(RunnerError::KeyNotAccepted {
                key_id: id.to_string(),
                why,
            });
        }
        let has_go = is_program(&config.go);
        if !has_go && config.go != Path::new(GO) {
            return Err(RunnerError::NoGo(config.go));
        }
        let python = interpreter(&config.python).ok_or_else(|| config.python.clone());
        match &python {
            Ok(python) => config.python.clone_from(python),
            // Where all tests are in Go nobody needs it. But whoever has some in Python should
            // not have to find out from requests that are given back.
            Err(name) if has_go && name == Path::new(PYTHON) => {
                tracing::warn!(
                    "no program {PYTHON} found: this runner will give back every request for \
                     tests in Python"
                );
            }
            Err(name) => return Err(RunnerError::NoPython(name.clone())),
        }
        // Tests change their working directory; the paths they are given must not move.
        config.work_dir =
            std::fs::canonicalize(&config.work_dir).map_err(|source| RunnerError::WorkDir {
                path: config.work_dir.clone(),
                source,
            })?;
        let sandbox = Sandbox {
            python,
            go: config.go.clone(),
            go_env: config.go_env.clone(),
            path: config.test_path.clone(),
            env: config.test_env.clone(),
            work_dir: config.work_dir.clone(),
            timeout: config.run_timeout,
            log_limit: config.log_limit,
            go_adapter: Default::default(),
            notes: Default::default(),
        };
        Ok(Runner {
            space,
            blobs,
            key,
            identity,
            verifier: Mutex::new(verifier),
            config,
            sandbox,
            retries: Mutex::default(),
        })
    }

    /// The settings in force.
    pub fn config(&self) -> &RunnerConfig {
        &self.config
    }

    /// Processes requests until cancelled. While the space is unreachable it keeps trying;
    /// it fails only if the runner cannot go on: the space refuses it, for example for lack
    /// of permission, or the trust policy no longer accepts its key. The latter is
    /// [`SpaceError::Invalid`].
    pub async fn run(&self, cancel: &CancellationToken) -> Result<(), SpaceError> {
        while !cancel.is_cancelled() {
            match self.run_once(cancel).await {
                Ok(Some(done)) => {
                    tracing::info!("request #{}: {}", done.request, done.outcome);
                }
                Ok(None) => {}
                Err(
                    error @ (SpaceError::Unavailable { .. }
                    | SpaceError::Internal { .. }
                    | SpaceError::Limit { .. }),
                ) => {
                    tracing::warn!(%error, "cannot claim a request");
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(self.config.retry_base) => {}
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Waits up to `claim_wait` for a request and processes it. `None` if there was none or
    /// the runner was cancelled while waiting. Claims nothing and fails with
    /// [`SpaceError::Invalid`] if the trust policy no longer accepts the runner's key.
    pub async fn run_once(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<Processed>, SpaceError> {
        let next = async {
            self.check_key(self.refresh_trust().await?)?;
            self.next().await
        };
        let claimed = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(None),
            claimed = next => claimed?,
        };
        match claimed {
            Some(claimed) => Ok(Some(self.process(claimed, cancel).await)),
            None => Ok(None),
        }
    }

    /// Adopts the newest trust policy in the space that the root signed, and returns the
    /// revision of the look at it. There is no way back to an older one.
    pub(crate) async fn refresh_trust(&self) -> Result<u64, SpaceError> {
        let template = kinds::TrustPolicy::template_in(&self.config.space);
        let found = scan_kind(&*self.space, &template, SCAN_LIMIT).await;
        let found = found.map_err(|e| match e {
            VocabError::Space(e) => e,
            e => SpaceError::internal(e.to_string()),
        })?;
        let mut verifier = self.lock_verifier();
        for (id, error) in adopt(&mut verifier, &found.items) {
            tracing::debug!(id, %error, "ignoring a trust policy");
        }
        Ok(found.rev)
    }

    /// Whether what the runner signs now, to be published after revision `rev`, will be
    /// accepted.
    pub(crate) fn check_key(&self, rev: u64) -> Result<(), SpaceError> {
        let verifier = self.lock_verifier();
        let trust = verifier.trust_policy();
        match key_trouble(trust, &self.key, &self.identity, Some(rev)) {
            None => Ok(()),
            Some(why) => Err(SpaceError::invalid(format!(
                "the trust policy no longer accepts the runner's key: {why}"
            ))),
        }
    }

    /// The verifier with the newest trust policy known.
    pub(crate) fn verifier(&self) -> Verifier {
        self.lock_verifier().clone()
    }

    fn lock_verifier(&self) -> std::sync::MutexGuard<'_, Verifier> {
        // An update takes effect completely or not at all.
        self.verifier.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Claims the oldest request that is not waiting for its retry.
    async fn next(&self) -> Result<Option<Claimed>, SpaceError> {
        let any = Template::from(VerifyRequest::template_in(&self.config.space));
        let (lease, wait) = (self.config.lease, self.config.claim_wait);
        let now = Instant::now();
        let waiting: HashMap<u64, Instant> = {
            let mut retries = self.lock_retries();
            // Forget those somebody else must have dealt with. But a runner that is busy for long
            // still has to know how long it has waited for a module.
            let twice = self.config.retry_max.saturating_mul(2);
            let keep = twice.max(self.config.version_patience);
            retries.retain(|_, r| r.matters(now, keep));
            let waiting = retries.iter().filter(|(_, r)| r.at > now);
            waiting.map(|(id, r)| (*id, r.at)).collect()
        };
        let (Some(newest), Some(next)) = (waiting.keys().max(), waiting.values().min()) else {
            return self.space.claim(&any, lease, wait).await;
        };
        let open = any.clone().leased(false);
        for request in self.space.scan(&open, SCAN_LIMIT).await?.tuples {
            if !waiting.contains_key(&request.id()) {
                let this = any.clone().id(request.id());
                let claimed = self.space.claim(&this, lease, Duration::ZERO).await?;
                if claimed.is_some() {
                    return Ok(claimed);
                }
            }
        }
        // New requests have higher ids. Whatever else becomes claimable is found next time.
        let min = i64::try_from(newest.saturating_add(1)).ok();
        let newer = any.meta(MetaKey::Id, Constraint::Range(Range { min, max: None }));
        let wait = wait.min(next.saturating_duration_since(now));
        self.space.claim(&newer, lease, wait).await
    }

    /// Processes a request claimed with the runner's principal: the evidence is published,
    /// or the request released, or the lease lost.
    pub async fn process(&self, claimed: Claimed, cancel: &CancellationToken) -> Processed {
        let id = claimed.id();
        let attempt = claimed.tuple.envelope.attempt.saturating_add(1);
        let work = async {
            let request = Typed::<VerifyRequest>::try_from(claimed.tuple.clone())?;
            tracing::info!(
                "request #{id}: {:?} run of realm {} at {}",
                request.phase,
                request.realm,
                request.subject
            );
            self.execute(id, &request, attempt).await
        };
        // Whichever branch wins, the others are dropped; that kills running tests.
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            () = self.keep_lease(&claimed) => {
                return Processed { request: id, outcome: Outcome::LeaseLost };
            }
            result = work => Some(result),
        };
        for note in self.sandbox.new_notes() {
            tracing::warn!("{}", mas_vocab::one_line(&note));
        }
        let outcome = match result {
            None => {
                let reason = "the runner is stopping".into();
                self.release(&claimed, reason, cancel).await
            }
            Some(Ok(product)) => match self.complete(&claimed, &product, cancel).await {
                Ok(outcome) => outcome,
                Err(trouble) => self.put_off(&claimed, trouble, cancel).await,
            },
            Some(Err(trouble)) => self.put_off(&claimed, trouble, cancel).await,
        };
        if !matches!(outcome, Outcome::Released { .. }) {
            self.lock_retries().remove(&id);
        }
        Processed {
            request: id,
            outcome,
        }
    }

    /// Renews the lease; returns when the space says that it is lost. Silence does not mean
    /// that: while the hub is down, leases stand still. If it is only out of reach and the
    /// lease runs out meanwhile, the space will refuse the result.
    async fn keep_lease(&self, claimed: &Claimed) {
        let lease = self.config.lease;
        let mut pause = lease / 3;
        loop {
            tokio::time::sleep(pause).await;
            let renew = self.space.renew(claimed.id(), claimed.fence, lease);
            let error = match tokio::time::timeout(lease, renew).await {
                Ok(Ok(_)) => {
                    pause = lease / 3;
                    continue;
                }
                Ok(Err(SpaceError::LeaseLost { .. })) => return,
                Ok(Err(error)) => error,
                Err(_) => SpaceError::unavailable("no answer"),
            };
            tracing::warn!(request = claimed.id(), %error, "cannot renew the lease");
            pause = lease / 10;
        }
    }

    /// Consumes the request and publishes the evidence in one step. While the space does not
    /// answer it tries again, until the runner is cancelled.
    async fn complete(
        &self,
        claimed: &Claimed,
        product: &Product,
        cancel: &CancellationToken,
    ) -> Result<Outcome, Trouble> {
        let space = &self.config.space;
        // An attempt without an answer may have been committed; with the same key it is not
        // done twice.
        let mut step = Step::new()
            .consume(claimed.id(), claimed.fence)
            .out_kind(space, &product.evidence)?
            .idem(format!("evidence/{}/{}", claimed.id(), claimed.fence));
        if let Some(kit) = &product.kit {
            step = step.out_kind(space, kit)?;
        }
        loop {
            let commit = self.space.step(&step, Duration::ZERO);
            let error = match tokio::time::timeout(CALL_TIMEOUT, commit).await {
                Ok(Ok(Some(_))) => {
                    return Ok(Outcome::Evidence {
                        result: product.evidence.result,
                        statement: product.evidence.statement.clone(),
                    })
                }
                Ok(Ok(None)) | Ok(Err(SpaceError::LeaseLost { .. })) => {
                    return Ok(Outcome::LeaseLost)
                }
                Ok(Err(error @ SpaceError::Unavailable { .. })) => error,
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => SpaceError::unavailable("no answer"),
            };
            let what = "publish the evidence";
            if !self.try_again(claimed, what, error.clone(), cancel).await {
                return Err(error.into());
            }
        }
    }

    /// Releases a request that could not be carried out and leaves it alone for a while.
    async fn put_off(
        &self,
        claimed: &Claimed,
        trouble: Trouble,
        cancel: &CancellationToken,
    ) -> Outcome {
        {
            let mut retries = self.lock_retries();
            let retry = retries.entry(claimed.id()).or_insert_with(Retry::new);
            let factor = 1u32.checked_shl(retry.failures).unwrap_or(u32::MAX);
            let pause = self.config.retry_base.saturating_mul(factor);
            retry.at = Instant::now() + pause.min(self.config.retry_max);
            retry.failures = retry.failures.saturating_add(1);
        }
        self.release(claimed, trouble.to_string(), cancel).await
    }

    /// Whether a request needs versions that have not existed for as long as this runner waits for
    /// that to change. Remembers since when.
    pub(crate) fn has_waited_for(&self, request: u64, modules: &[Missing]) -> bool {
        let mut retries = self.lock_retries();
        let retry = retries.entry(request).or_insert_with(Retry::new);
        let waited = retry.waited_for(modules, Instant::now());
        waited.is_some_and(|time| time >= self.config.version_patience)
    }

    /// Pauses before a call is repeated that the space did not answer, and says what for.
    /// `false` if the runner is cancelled.
    async fn try_again(
        &self,
        claimed: &Claimed,
        what: &str,
        error: SpaceError,
        cancel: &CancellationToken,
    ) -> bool {
        tracing::warn!(request = claimed.id(), %error, "waiting for the space, to {what}");
        let pause = tokio::time::sleep(self.config.lease / 10);
        cancel.run_until_cancelled(pause).await.is_some()
    }

    /// Gives a request back. While the space does not answer it tries again, until the
    /// runner is cancelled: a lease that runs out instead counts as an attempt.
    async fn release(
        &self,
        claimed: &Claimed,
        reason: String,
        cancel: &CancellationToken,
    ) -> Outcome {
        let reason: String = reason.chars().take(1000).collect();
        loop {
            let release = self.space.release(claimed.id(), claimed.fence, &reason);
            let error = match tokio::time::timeout(CALL_TIMEOUT, release).await {
                Ok(Ok(())) => break,
                Ok(Err(SpaceError::LeaseLost { .. })) => return Outcome::LeaseLost,
                Ok(Err(error)) => error,
                Err(_) => SpaceError::unavailable("no answer"),
            };
            let unavailable = matches!(error, SpaceError::Unavailable { .. });
            let what = "release the request";
            if !unavailable || !self.try_again(claimed, what, error.clone(), cancel).await {
                tracing::warn!(request = claimed.id(), %error, "cannot release the request");
                break;
            }
        }
        Outcome::Released { reason }
    }

    fn lock_retries(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Retry>> {
        // A panic elsewhere cannot leave the map half-changed.
        self.retries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Why statements signed with `key` now would not be accepted as those of the runner
/// `identity`. `rev` is the revision they would follow; without one, any revocation counts.
fn key_trouble(
    trust: &TrustPolicy,
    key: &KeyPair,
    identity: &str,
    rev: Option<u64>,
) -> Option<String> {
    let id = key.key_id();
    let Some(entry) = trust
        .keys
        .iter()
        .find(|k| k.key_id == id && k.role == Role::Runner && k.subject == identity)
    else {
        return Some(format!(
            "it is not listed as the key of runner {identity:?}"
        ));
    };
    if let Some(end) = entry.not_after.filter(|end| chrono::Utc::now() > *end) {
        return Some(format!("it expired at {}", end.to_rfc3339()));
    }
    let revoked = trust.revoked.iter().find(|r| {
        r.key_id == id && rev.map_or(true, |rev| rev.saturating_add(1) >= r.distrust_from_rev)
    });
    revoked.map(|r| format!("it is revoked from revision {} on", r.distrust_from_rev))
}

/// The absolute path of the Python that runs the tests. A name is looked up in `PATH`, and
/// what a version manager may have put there leads to the interpreter itself: the tests get
/// less of an environment than a launcher needs. A path is taken at its word, because it may
/// lead to a wrapper that confines the tests.
pub fn interpreter(python: &Path) -> Option<PathBuf> {
    if python.components().count() > 1 {
        return std::path::absolute(python).ok().filter(|p| p.is_file());
    }
    found_in(&std::env::var_os("PATH")?, python)
}

fn found_in(path: &OsStr, name: &Path) -> Option<PathBuf> {
    let found = looked_up(path, name)?;
    Some(started_by(&found).unwrap_or(found))
}

fn looked_up(path: &OsStr, name: &Path) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_absolute() && p.is_file())
}

fn is_program(program: &Path) -> bool {
    if program.components().count() > 1 {
        return program.is_file();
    }
    std::env::var_os("PATH").is_some_and(|path| looked_up(&path, program).is_some())
}

/// Where the interpreter is that a launcher starts, asked in the environment of this process.
/// `None` if it does not say.
fn started_by(launcher: &Path) -> Option<PathBuf> {
    let asked = std::process::Command::new(launcher)
        .args(["-I", "-c", "import sys; print(sys.executable)"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let path = PathBuf::from(String::from_utf8(asked.stdout).ok()?.trim_end_matches('\n'));
    (path.is_absolute() && path.is_file()).then_some(path)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn a_version_has_to_be_missing_for_as_long_as_the_others() {
        let version = |version: &str| Missing {
            module: "example.com/dep".into(),
            version: version.into(),
            reason: None,
        };
        let (one, two) = (version("v1.0.0"), version("v1.1.0"));
        let second = Duration::from_secs(1);
        let begin = Instant::now();
        let mut retry = Retry::new();
        let mut waited = |modules: &[&Missing], after: u32| {
            let modules: Vec<Missing> = modules.iter().copied().cloned().collect();
            retry.waited_for(&modules, begin + second * after)
        };
        assert_eq!(waited(&[], 0), None);
        assert_eq!(waited(&[&one], 0), Some(Duration::ZERO));
        assert_eq!(waited(&[&one], 5), Some(second * 5));
        // The first may have been published, and the second only be noticed now.
        assert_eq!(waited(&[&two], 6), Some(Duration::ZERO));
        assert_eq!(waited(&[&two, &one], 9), Some(second * 3));
    }

    #[test]
    fn a_request_is_forgotten_some_time_after_its_turn() {
        let second = Duration::from_secs(1);
        let now = Instant::now();
        let mut retry = Retry::new();
        retry.at = now + second;
        for (keep, after, matters) in [(0, 0, true), (0, 1, false), (3, 3, true), (3, 4, false)] {
            let is = retry.matters(now + second * after, second * keep);
            assert_eq!(is, matters, "{keep} {after}");
        }
    }

    #[test]
    fn an_interpreter_behind_a_launcher_is_found() {
        let real = interpreter(Path::new("python3")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("python3");
        // Like that of a version manager, it needs something of the environment.
        let script = format!(
            "#!/bin/sh\n[ -n \"$CARGO_MANIFEST_DIR\" ] || exit 9\nexec '{}' \"$@\"\n",
            real.display()
        );
        std::fs::write(&launcher, script).unwrap();
        std::fs::set_permissions(&launcher, PermissionsExt::from_mode(0o755)).unwrap();
        let found = found_in(dir.path().as_os_str(), Path::new("python3"));
        assert_eq!(found.unwrap(), real);
        // Given by its path, it is no launcher but what is wanted.
        assert_eq!(interpreter(&launcher).unwrap(), launcher);
        assert_eq!(interpreter(&dir.path().join("python4")), None);
    }
}
