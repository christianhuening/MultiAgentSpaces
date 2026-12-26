//! One claimed task from preparation to patch or report.

use std::collections::HashSet;
use std::convert::Infallible;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use mas_core::{Commit, Constraint, MetaKey, OutOpts, SpaceError, Step, Template};
use mas_harness::{Brief, ContextDoc, HarnessEvent, Limits, Work};
use mas_trust::{sign_statement, Delegation, FixtureRef, Statement, TaskRole};
use mas_vocab::kinds::{
    self, Found, IssueState, JobState, Patch, Problem, Realm, Report, ReportOutcome, Usage,
};
use mas_vocab::{
    keeps_tests, newest_policy, realm_by_owner, roles, scan_pages, CommitId, Git, GitError, Kind,
    NothingToAdapt, StepExt, TestsUseWhatIsGone, Typed, VocabError,
};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::framework::{Tests, FIXTURE, NOTHING_TESTED, WORKSPACE};
use crate::secrets::{clip, Secrets};
use crate::ticket::{self, ReportFile, REPORT_FILE};
use crate::worker::{mode, Claim, Outcome};
use crate::workspace::{self, LeftOut};
use crate::{Worker, COULD_NOT_WORK};

/// How long a harness may take to end after it was cancelled. The ones in `mas-harness`
/// give their child two seconds.
const HARNESS_GRACE: Duration = Duration::from_secs(10);
/// Begin of the progress messages of a harness that a person should see.
const WARNING: &str = "warning: ";
/// Tuples read by one scan. All are looked at.
const PAGE: usize = 1_000;
/// Pause after an operation that failed for a passing reason.
const RETRY: Duration = Duration::from_millis(500);
/// How long the space is asked at a time whether the work is still wanted.
const WATCH: Duration = Duration::from_secs(30);
/// How long the writes that end a run may take together once the worker is cancelled. A
/// space that hangs would otherwise keep it from stopping.
const LAST_WRITES: Duration = Duration::from_secs(5);
/// Longest agent's summary put into a tuple.
const MAX_SUMMARY: usize = 16 * 1024;
/// Longest one written to the log.
const MAX_SAID: usize = 1024;
/// Of the files that are left out of a patch, how many git is asked about, how many are named, and
/// how much of the path of each.
const MAX_CANDIDATES: usize = 200;
const MAX_NAMED: usize = 20;
const MAX_PATH: usize = 200;
/// How long git may take to say which of them it leaves out anyway.
const GIT_ANSWERS: Duration = Duration::from_secs(10);
/// What is being done for longest before the agent begins.
const CLONING: &str = "cloning the realm";
/// How many of the compiler's lines a problem has, and how much of each.
const MAX_LINES: usize = 10;
const MAX_LINE: usize = 300;

/// Why the task was not done.
enum End {
    /// The worker is cancelled or the lease lost.
    Stopped,
    Failed(String),
    /// No agent has run, as the repository would have made its work worthless. That stays so
    /// however often it is tried, so the attempt counts: in the end the space gives the task up,
    /// and people get to know.
    InVain(String),
    /// The model did nothing, which is not the task's fault.
    Unavailable(String),
    Limit(Option<chrono::DateTime<chrono::Utc>>),
    Refused(String),
    /// No agent can do anything about the task, but people can: they are told with a problem.
    ForPeople {
        reason: String,
        problem: Problem,
    },
}

impl End {
    fn failed(what: &str, why: impl std::fmt::Display) -> Self {
        End::Failed(format!("{what}: {why}"))
    }
}

/// Whether an operation may succeed if it is simply repeated.
fn is_passing(error: &SpaceError) -> bool {
    matches!(
        error,
        SpaceError::Unavailable { .. } | SpaceError::Internal { .. }
    )
}

/// What a consumer's tests do without its provider's old behaviour if nobody has changed anything.
enum Unchanged {
    /// None fails. Whether any has passed.
    ShowsNothing { tested: bool },
    /// The code compiles, but not the tests, as they use what is gone. With what the compiler says.
    UsesGone(String),
    /// They fail, as they should.
    Fails,
}

pub(crate) struct Job<'a> {
    worker: &'a Worker,
    claim: Claim,
    key: String,
    /// Ends the work: a child of the worker's token that a lost lease and the end of the job cancel
    /// as well.
    stop: CancellationToken,
    /// The worker's token.
    cancel: CancellationToken,
    lost: AtomicBool,
    /// How the job has ended while the work went on.
    ended: OnceLock<JobState>,
    /// When to give up the writes that end the run, once the worker is cancelled.
    last_writes: OnceLock<Instant>,
    progress: Notify,
    secrets: Arc<Secrets>,
}

impl<'a> Job<'a> {
    pub(crate) fn new(worker: &'a Worker, claim: Claim, cancel: &CancellationToken) -> Self {
        Job {
            key: claim.task.key(),
            stop: cancel.child_token(),
            cancel: cancel.clone(),
            secrets: Arc::new(Secrets::collect(
                &worker.config.key,
                &worker.config.test_env,
                &worker.config.secrets,
            )),
            worker,
            claim,
            lost: AtomicBool::new(false),
            ended: OnceLock::new(),
            last_writes: OnceLock::new(),
            progress: Notify::new(),
        }
    }

    /// Works on the task to the end. Also tells whether the agent ran, as far as the
    /// harness could tell.
    pub(crate) async fn run(self) -> (Outcome, bool) {
        // The space counts the attempts that have ended.
        let attempt = self.claim.task.envelope.attempt + 1;
        let principal = &self.worker.config.principal;
        tracing::info!(%principal, "claimed {}, attempt {attempt}", self.key);
        let mut usage = None;
        let result = {
            let mut attempt = std::pin::pin!(self.attempt(&mut usage));
            tokio::select! {
                biased;
                result = &mut attempt => result,
                why = self.keep_lease() => {
                    let result = attempt.await;
                    // Handing in ends the lease as well, and a renewal may come right after it.
                    if matches!(result, Err(End::Stopped)) {
                        tracing::warn!(task = %self.key, %why, "lease lost");
                    }
                    result
                }
                () = self.keep_capacity() => attempt.await,
                () = self.until_withdrawn() => attempt.await,
            }
        };
        let task = self.key.clone();
        let end = match result {
            Ok(outcome) => return (outcome, true),
            Err(end) => end,
        };

        // Before the release, or another worker of the same person would run into the limit
        // as well.
        let paused = match &end {
            End::Limit(resets_at) => Some(*resets_at),
            End::Refused(_) => Some(None),
            _ => None,
        };
        let until = match paused {
            Some(resets_at) => {
                let publish = self.worker.publish_limit(resets_at);
                self.bounded(publish).await
            }
            None => None,
        };
        let until = until.unwrap_or_else(chrono::Utc::now);
        let outcome = match end {
            End::Stopped if self.lost.load(Ordering::SeqCst) => Outcome::LeaseLost { task },
            End::Stopped => match self.ended.get() {
                Some(state) => {
                    let why = match state {
                        JobState::Failed => "the job has failed meanwhile",
                        JobState::Done => "the job is done meanwhile",
                        _ => "the ticket was withdrawn",
                    };
                    self.release(why).await;
                    Outcome::Withdrawn { task }
                }
                None => {
                    self.release("the worker is stopping").await;
                    Outcome::Cancelled { task: Some(task) }
                }
            },
            End::Failed(reason) => {
                let reason = self.secrets.reason(&reason);
                if usage.is_some() {
                    self.fail(&reason).await;
                } else {
                    self.release(&reason).await;
                }
                Outcome::Failed { task, reason }
            }
            End::InVain(reason) => {
                let reason = self.secrets.reason(&reason);
                self.fail(&reason).await;
                Outcome::Failed { task, reason }
            }
            End::Unavailable(reason) => {
                // Nothing was used, so there is nothing to record or to count.
                usage = None;
                let reason = self.secrets.reason(&reason);
                self.release(&reason).await;
                Outcome::Failed { task, reason }
            }
            End::Limit(_) => {
                self.release("limit hit").await;
                Outcome::LimitHit { task, until }
            }
            End::Refused(reason) => {
                let reason = self.secrets.reason(&format!("refused: {reason}"));
                match self.claim.task.role.is_for_ticket() {
                    // Nobody else would hear of it, and the job would never end.
                    true => self.fail(&reason).await,
                    false => self.release(&reason).await,
                }
                Outcome::Refused {
                    task,
                    reason,
                    until,
                }
            }
            End::ForPeople { reason, problem } => {
                // First, as it is what keeps this person's workers off the task.
                self.raise(problem).await;
                let reason = self.secrets.reason(&reason);
                self.release(&reason).await;
                Outcome::Failed { task, reason }
            }
        };
        if let Some(usage) = &usage {
            self.record(usage).await;
        }
        (outcome, usage.is_some())
    }

    /// Gives the task back after a run that cost something: the space counts the attempt.
    async fn fail(&self, reason: &str) {
        let (id, fence) = (self.claim.task.id(), self.claim.fence);
        // Harmless to repeat: the fence is good for one failure.
        let fail = || self.worker.space.fail(id, fence, reason);
        if self.insist("report the failure", fail).await {
            tracing::info!("gave back {} as a failed attempt", self.key);
        }
    }

    /// Gives the task back as if it had not been claimed.
    async fn release(&self, reason: &str) {
        let (id, fence) = (self.claim.task.id(), self.claim.fence);
        // Harmless to repeat: the fence is good for one release.
        let release = || self.worker.space.release(id, fence, reason);
        if self.insist("release the task", release).await {
            tracing::info!("gave back {}", self.key);
        }
    }

    /// Raises the problem that the task is not for an agent.
    async fn raise(&self, problem: Problem) {
        let tuple = match problem.to_tuple(&self.worker.config.space) {
            Ok(tuple) => tuple,
            Err(error) => {
                tracing::warn!(task = %self.key, %error, "cannot raise the problem");
                return;
            }
        };
        // Not the kind's own key: a problem that was closed or that is somebody else's would
        // swallow this one.
        let opts = || OutOpts::new().dedup(self.name("problem"));
        let out = || self.worker.space.out(tuple.clone(), opts());
        self.insist("raise the problem", out).await;
    }

    /// Outs the usage of a run without a patch, or of one whose patch was not confirmed.
    async fn record(&self, usage: &Usage) {
        let tuple = match usage.to_tuple(&self.worker.config.space) {
            Ok(tuple) => tuple,
            Err(error) => {
                tracing::warn!(task = %self.key, %error, "cannot record the usage");
                return;
            }
        };
        let out = || self.worker.space.out(tuple.clone(), self.usage_opts());
        self.insist("record the usage", out).await;
    }

    /// The key makes sure that a run is not accounted for twice, whether the first record
    /// was made by an `out` or by the step that offers the patch.
    fn usage_opts(&self) -> OutOpts {
        OutOpts::new().dedup(self.name("usage"))
    }

    /// A key for something that happens once per claim.
    fn name(&self, what: &str) -> String {
        let (id, fence) = (self.claim.task.id(), self.claim.fence);
        format!("{what}/{}/{id}/{fence}", self.worker.config.principal)
    }

    /// Does one of the writes that end a run. While the space is out of reach, it is
    /// repeated until `finish_timeout` has passed or the worker is cancelled. Returns whether
    /// the space confirmed it.
    async fn insist<T, F>(&self, what: &str, write: impl Fn() -> F) -> bool
    where
        F: Future<Output = Result<T, SpaceError>>,
    {
        let mut told = false;
        let tries = async {
            loop {
                match write().await {
                    Err(error) if is_passing(&error) && !self.cancel.is_cancelled() => {
                        if !std::mem::replace(&mut told, true) {
                            let task = &self.key;
                            tracing::warn!(%task, %error, "waiting for the space, to {what}");
                        }
                        let pause = tokio::time::sleep(RETRY);
                        let _ = self.cancel.run_until_cancelled(pause).await;
                    }
                    result => return result.map(drop),
                }
            }
        };
        match self.bounded(tries).await {
            Some(Ok(())) => true,
            Some(Err(error)) => {
                tracing::warn!(task = %self.key, %error, "cannot {what}");
                false
            }
            None => false,
        }
    }

    /// For the writes that end a run and must not hold it up for ever.
    async fn bounded<T>(&self, f: impl Future<Output = T>) -> Option<T> {
        let too_late = async {
            self.cancel.cancelled().await;
            let until = || Instant::now() + LAST_WRITES;
            tokio::time::sleep_until(*self.last_writes.get_or_init(until)).await;
        };
        tokio::select! {
            biased;
            result = f => return Some(result),
            () = tokio::time::sleep(self.worker.config.finish_timeout) => {}
            () = too_late => {}
        }
        tracing::warn!(task = %self.key, "the space does not answer");
        None
    }

    /// Renews the lease until the space says that it is lost, which stops the work. Returns what
    /// it has said.
    ///
    /// As long as the space cannot be reached, the work goes on: lease clocks stand still
    /// while the kernel is down (section 3.4). If only the connection is broken, the lease
    /// may in fact run out, but then the fence keeps the patch from being offered.
    async fn keep_lease(&self) -> String {
        let config = &self.worker.config;
        let (id, fence) = (self.claim.task.id(), self.claim.fence);
        let mut next = self.claim.since + config.renew_interval;
        // Progress renews it early, but not before this.
        let mut soonest = self.claim.since + config.renew_interval / 2;
        let mut told = false;
        loop {
            let on_progress = async {
                self.progress.notified().await;
                tokio::time::sleep_until(soonest).await;
            };
            tokio::select! {
                () = tokio::time::sleep_until(next) => {}
                () = on_progress => {}
            }
            let asked = Instant::now();
            let renew = self.worker.space.renew(id, fence, config.lease_ttl);
            let trouble = match tokio::time::timeout(config.lease_ttl, renew).await {
                Ok(Ok(_)) => {
                    told = false;
                    next = asked + config.renew_interval;
                    soonest = asked + config.renew_interval / 2;
                    continue;
                }
                Ok(Err(error)) if is_passing(&error) => error.to_string(),
                Err(_) => "no answer".to_owned(),
                Ok(Err(error)) => {
                    self.lost.store(true, Ordering::SeqCst);
                    self.stop.cancel();
                    return error.to_string();
                }
            };
            if !std::mem::replace(&mut told, true) {
                tracing::warn!(task = %self.key, %trouble, "cannot renew the lease, will try again");
            }
            next = Instant::now() + RETRY.min(config.renew_interval);
            soonest = next;
        }
    }

    /// Waits until nobody wants the work any more, and stops it: the flow rules have dropped the
    /// job, as its ticket was withdrawn, or given it up, or it is done. They cannot take the task
    /// away while it is leased, so the agent would go on to its end, at the person's expense.
    async fn until_withdrawn(&self) {
        let (task, space) = (&self.claim.task, &self.worker.space);
        if !task.role.is_for_ticket() {
            return std::future::pending().await;
        }
        // Only the flow rules may write jobs.
        let over = [JobState::Dropped, JobState::Failed, JobState::Done];
        let over = over.map(|state| state.to_string().into()).to_vec();
        let over: Template = kinds::Job::template_in(&self.worker.config.space)
            .ticket(&*task.contract)
            .job(&*task.target)
            .state(Constraint::In(over))
            .meta(MetaKey::Role, roles::FLOW)
            .into();
        let state = loop {
            match space.rd(&over, WATCH).await {
                Ok(Some(job)) => {
                    let job = Typed::<kinds::Job>::try_from(job);
                    break job.map_or(JobState::Dropped, |job| job.state);
                }
                Ok(None) => {}
                // That it is out of reach, the renewal of the lease says.
                Err(_) => tokio::time::sleep(RETRY).await,
            }
        };
        self.ended.get_or_init(|| state);
        self.stop.cancel();
    }

    /// Shows presence for as long as the work goes on. Never returns.
    async fn keep_capacity(&self) {
        loop {
            tokio::time::sleep(self.worker.config.capacity_ttl / 3).await;
            if let Err(error) = self.worker.publish_available().await {
                tracing::warn!(%error, "cannot refresh the capacity");
            }
        }
    }

    /// Runs `f` unless the work is stopped or the time is up.
    async fn step<T, E: std::fmt::Display>(
        &self,
        what: &str,
        until: Instant,
        f: impl Future<Output = Result<T, E>>,
    ) -> Result<T, End> {
        tokio::select! {
            biased;
            () = self.stop.cancelled() => Err(End::Stopped),
            result = tokio::time::timeout_at(until, f) => match result {
                Ok(result) => result.map_err(|e| End::failed(what, e)),
                Err(_) => Err(End::failed(what, "took too long")),
            },
        }
    }

    async fn attempt(&self, usage: &mut Option<Usage>) -> Result<Outcome, End> {
        let dir = self.run_dir()?;
        let result = self.work_in(dir.path(), usage).await;
        self.clear(dir).await;
        result
    }

    /// Makes a run directory. Its name is short because tests make sockets somewhere below it, whose
    /// paths must be. It is a new one each time: at the same path, Go's build cache would give the
    /// agent for this task what it has compiled for the last, if only a C header has changed.
    fn run_dir(&self) -> Result<TempDir, End> {
        let root = &self.worker.config.workspace_root;
        std::fs::create_dir_all(root)
            // Absolute, because the brief names the fixture's path.
            .and_then(|()| std::fs::canonicalize(root))
            .and_then(|root| {
                let mut dir = tempfile::Builder::new();
                dir.prefix("").rand_bytes(3).tempdir_in(root)
            })
            .map_err(|e| End::failed("creating a workspace", e))
    }

    async fn clear(&self, dir: TempDir) {
        let removed = tokio::task::spawn_blocking(move || workspace::remove(dir)).await;
        if let Err(error) = removed.unwrap_or_else(|e| Err(std::io::Error::other(e))) {
            tracing::warn!(task = %self.key, %error, "cannot remove the workspace");
        }
    }

    async fn work_in(&self, dir: &Path, usage: &mut Option<Usage>) -> Result<Outcome, End> {
        let config = &self.worker.config;
        let deadline = self.claim.since + config.max_wall_clock;
        let task = &self.claim.task;
        let checkout = dir.join(WORKSPACE);

        let realm = self.realm(&task.realm, deadline).await?;
        let tests = Tests::of(&realm, task.role);
        let runs_programs = config.harness_for(task.role).caps().runs_programs;
        let git = Git::new();
        let base = match self.clone(&git, &realm, &checkout, deadline).await? {
            Ok(base) => base,
            Err(why) => {
                let outcome = Some(ReportOutcome::TestsDoNotApply);
                let summary = Some(why);
                let report = self.report_with(ReportFile {
                    outcome,
                    summary,
                    ..ReportFile::default()
                })?;
                return self.tell(&report, None, deadline).await;
            }
        };
        let mut seconds = None;
        if let Some(tests) = tests.as_ref().filter(|_| runs_programs) {
            // The rest would be in vain without the framework on this machine.
            let leave = self.leave_check(tests, &base, dir, deadline).await;
            seconds = leave.map_err(|end| match end {
                End::Failed(why) => End::Unavailable(format!("{COULD_NOT_WORK}: {why}")),
                end => end,
            })?;
        }
        let before = {
            let checkout = checkout.clone();
            let in_go = tests.as_ref().is_some_and(Tests::are_in_go);
            let list = blocking(move || {
                let before = workspace::contents(&checkout)?;
                let known = in_go.then(|| workspace::go_leftovers(&checkout, &before));
                Ok((before, known))
            });
            Arc::new(self.step("listing the workspace", deadline, list).await?)
        };

        let is_for_ticket = task.role.is_for_ticket();
        if is_for_ticket && before.0.has(REPORT_FILE) {
            return Err(End::InVain(format!(
                "the repository has {REPORT_FILE} of its own, where agents leave their report"
            )));
        }

        let mut brief = self.brief();
        let only_new = task.role == TaskRole::Test && self.keeps_tests(deadline).await?;
        if is_for_ticket {
            let files = tests.as_ref().and_then(Tests::files);
            let told = ticket::instructions(task.role, files.as_ref(), only_new);
            brief.constraints.extend(told);
        }
        brief.constraints.extend(before.0.about());
        let delegation = self.claim.delegation.as_ref();
        brief.constraints.extend(delegation.map(allowed_paths));
        if let Some(fixture) = &task.fixture {
            let dest = dir.join(FIXTURE);
            self.export_fixture(fixture, &dest, deadline).await?;
            let how = tests.as_ref().and_then(Tests::about_fixture);
            brief.context.push(fixture_doc(fixture, &dest, how));
        }
        if let Some(tests) = &tests {
            if runs_programs {
                brief.constraints.push(tests.how_to_test(seconds));
            }
            let (tests, dir, fixture) = (tests.clone(), dir.to_owned(), task.fixture.clone());
            let delegation = delegation.cloned();
            let read = blocking(move || {
                Ok(tests.how_to_change(&dir, fixture.as_ref(), delegation.as_ref()))
            });
            let more = self.step("reading the checkouts", deadline, read).await?;
            brief.constraints.extend(more);
        }

        let summary = self.drive(brief, &checkout, deadline, usage).await?;

        let until = Instant::now() + config.finish_timeout;
        let (left_out, misplaced) = {
            let (checkout, before) = (checkout.clone(), before.clone());
            let clean = blocking(move || {
                let (before, known) = &*before;
                let left_out = workspace::remove_junk(&checkout, before, known.as_ref())?;
                let misplaced = match is_for_ticket {
                    true => ticket::misplaced(before, &workspace::contents(&checkout)?),
                    false => None,
                };
                Ok((left_out, misplaced))
            });
            self.step("cleaning up", until, clean).await?
        };
        if let Some(why) = misplaced {
            return Err(End::Failed(why));
        }
        let report = match is_for_ticket {
            true => Some(self.report(&checkout, &summary, until).await?),
            false => None,
        };
        if let Some(report) = report.as_ref().filter(|r| !may_offer(r)) {
            return self.tell(report, usage.as_ref(), until).await;
        }
        let left_out = self.about(left_out, dir, &checkout).await;
        let diff = git.diff_workspace(&checkout, &base);
        let diff = self.step("computing the diff", until, diff).await?;
        if let Some(report) = &report {
            if diff.diff.is_empty() {
                // Perhaps because others have done the work: the flow rules know that.
                return self.tell(report, usage.as_ref(), until).await;
            }
            let files = tests.as_ref().and_then(Tests::files);
            let wrong = ticket::out_of_place(task.role, files.as_ref(), only_new, &diff);
            if let Some(why) = wrong {
                return Err(End::Failed(why));
            }
        }
        if diff.diff.is_empty() {
            // For the person alone: the space gets what an agent says only with a patch.
            tracing::warn!(
                task = %self.key,
                "the agent changed nothing and said: {}",
                clip(&self.secrets.mask(&summary), MAX_SAID)
            );
            // An agent that cannot run programs was denied that by its person, so the worker
            // does not run any either.
            if let Some(tests) = tests.filter(|_| runs_programs) {
                let found = self.is_there_anything(&realm, &tests, &base, deadline);
                match found.await {
                    Err(End::Failed(why)) => {
                        tracing::warn!(task = %self.key, %why, "cannot tell whether that is right");
                    }
                    result => result?,
                }
            }
            return Err(End::Failed("the agent changed nothing".into()));
        }
        let diff = Arc::new(diff);
        let scan = {
            let (diff, secrets) = (diff.clone(), self.secrets.clone());
            blocking(move || {
                let found =
                    secrets.find_in_diff(&diff.diff, &checkout, &diff.touched, &before.0)?;
                Ok(found.map(str::to_owned))
            })
        };
        if let Some(what) = self.step("looking for secrets", until, scan).await? {
            return Err(End::Failed(format!(
                "not published: the diff contains {what}"
            )));
        }

        let digest = self.store(&diff.diff, until).await?;
        let report = report.map(|report| Report {
            offers: true,
            ..report
        });
        let summary = match &report {
            Some(report) => report.summary.clone(),
            None => self.secrets.mask(&summary),
        };
        let patch = self
            .sign(
                &base,
                digest,
                with_note(&summary, &left_out),
                diff.touched.clone(),
            )
            .map_err(|e| End::failed("signing the patch", e))?;
        self.offer(&patch, report.as_ref(), usage.as_ref(), until)
            .await
    }

    /// Clones what the agent begins with, and returns the commit: the head of the branch, and if
    /// it is to write code for a ticket, the tests for that on top. The commit that the task names
    /// has them, and is on no branch. The merge actor puts them on the head as well, so whatever
    /// was merged since the task was put out is there. The inner error is why they do not apply to
    /// the head any more.
    async fn clone(
        &self,
        git: &Git,
        realm: &Realm,
        checkout: &Path,
        until: Instant,
    ) -> Result<Result<CommitId, String>, End> {
        let (task, url) = (&self.claim.task, &realm.repo_url);
        let head = git.branch_head(url, &realm.branch);
        let head = self.step("reading the branch", until, head).await?;
        let head =
            head.ok_or_else(|| End::failed("realm", format!("no branch {}", realm.branch)))?;
        let tests = task.base_hint.as_ref();
        let Some(tests) = tests.filter(|_| task.role == TaskRole::Code) else {
            let clone = git.clone_at(url, &head, checkout);
            self.step(CLONING, until, clone).await?;
            return Ok(Ok(head));
        };
        let clone = async { Ok::<_, Infallible>(git.clone_on(url, tests, &head, checkout).await) };
        match self.step(CLONING, until, clone).await? {
            // That is not what is said of a repository out of reach. No other time will be better, as
            // the merge actor publishes a commit before it names it.
            Err(GitError::CommitNotFound(gone)) if gone == *tests => Err(End::InVain(format!(
                "the repository does not have commit {tests} any more, on top of which this work \
                 was to be done"
            ))),
            Err(
                e
                @ (GitError::DoesNotApply(_) | GitError::EmptyDiff | GitError::Unsupported { .. }),
            ) => Ok(Err(format!(
                "the tests, which are in commit {tests}, do not apply to {head}, the head of the \
                 branch: {e}"
            ))),
            result => result.map(Ok).map_err(|e| End::failed(CLONING, e)),
        }
    }

    /// Takes the agent's report on work for a ticket out of its workspace. What it does not say
    /// is in `said`, the agent's last message. As yet, the report offers nothing.
    async fn report(&self, checkout: &Path, said: &str, until: Instant) -> Result<Report, End> {
        let workspace = checkout.to_owned();
        let read = blocking(move || Ok(ReportFile::take(&workspace)));
        let read = self.step("reading the report", until, read).await?;
        let mut read = read.map_err(End::Failed)?;
        let summary = read.summary.filter(|text| !text.trim().is_empty());
        // The last message is not written as a report, so it need not have the size of one.
        let said = || clip(&self.secrets.mask_report(said), Report::MAX_TEXT_BYTES);
        read.summary = Some(summary.unwrap_or_else(said));
        self.report_with(read)
    }

    /// The report that is handed in, with these contents but for secrets.
    fn report_with(&self, contents: ReportFile) -> Result<Report, End> {
        let ReportFile {
            outcome,
            summary,
            needs,
            found,
        } = contents;
        let mask = |text: String| self.secrets.mask_report(&text);
        let summary = mask(summary.unwrap_or_default());
        let found = found.into_iter().map(|found| Found {
            title: mask(found.title),
            description: mask(found.description),
            realm: found.realm.map(mask),
            ..found
        });
        let task = &self.claim.task;
        let report = Report {
            ticket: task.contract.clone(),
            job: task.target.clone(),
            realm: task.realm.clone(),
            author: self.worker.config.person.clone(),
            role: task.role,
            round: task.round,
            task: self.key.clone(),
            outcome: outcome.unwrap_or(ReportOutcome::Done),
            offers: false,
            summary,
            needs: needs.into_iter().map(mask).collect(),
            found: found.collect(),
        };
        // Refuses what is too long or too much, which the space would not take later either.
        report
            .to_tuple(&self.worker.config.space)
            .map_err(|e| End::failed("the agent's report cannot be used", e))?;
        let is_answer = report.role == TaskRole::Answer && report.outcome == ReportOutcome::Done;
        if is_answer && report.summary.trim().is_empty() {
            return Err(End::Failed("the agent gave no answer".into()));
        }
        Ok(report)
    }

    /// Puts the program that runs the tests into a run directory. Returns how many seconds each step
    /// may take, if there is a limit to that.
    async fn leave_check(
        &self,
        tests: &Tests,
        base: &CommitId,
        dir: &Path,
        until: Instant,
    ) -> Result<Option<u64>, End> {
        let left = until.saturating_duration_since(Instant::now());
        let leave = tests.leave_check(dir, &self.worker.config, base, left);
        self.step("preparing the tests", until, leave).await
    }

    /// Fails with [`End::ForPeople`] if a consumer's tests show at the base, without the old
    /// behaviour of its provider, that no agent can do anything: none fails, or they use themselves
    /// what is gone. The merge actor says the same of a patch. They are run in a run directory of
    /// their own, where no agent has been.
    async fn is_there_anything(
        &self,
        realm: &Realm,
        tests: &Tests,
        base: &CommitId,
        deadline: Instant,
    ) -> Result<(), End> {
        let task = &self.claim.task;
        let is_consumer = task.role == TaskRole::Adapt;
        let Some(fixture) = task.fixture.as_ref().filter(|_| is_consumer) else {
            return Ok(());
        };
        let dir = self.run_dir()?;
        let unchanged = self.run_unchanged(realm, tests, base, fixture, dir.path(), deadline);
        let unchanged = unchanged.await;
        self.clear(dir).await;
        let (reason, key, text) = match unchanged? {
            Unchanged::ShowsNothing { tested } => {
                let nothing = NothingToAdapt {
                    contract: &task.contract,
                    target: &task.target,
                    realm: &task.realm,
                    base,
                    provider: &fixture.realm,
                    provider_commit: &fixture.commit,
                    tested,
                };
                let key = Problem::nothing_to_adapt(task);
                (nothing.reason().to_owned(), key, nothing.text())
            }
            Unchanged::UsesGone(said) => {
                let uses = TestsUseWhatIsGone {
                    contract: &task.contract,
                    realm: &task.realm,
                    owner: Some(&realm.owner),
                    branch: realm.branch.as_str(),
                    provider: &fixture.realm,
                    provider_commit: &fixture.commit,
                    only_tests: true,
                };
                let said = self.secrets.mask(&said);
                let lines = said.lines().take(MAX_LINES);
                let lines: Vec<_> = lines.map(|line| clip(line, MAX_LINE)).collect();
                let lines = lines.join("\n");
                let text = format!("{} The compiler says:\n\n{lines}", uses.text());
                let (contract, realm, target) = (&task.contract, &task.realm, &task.target);
                let key = Problem::tests_use_what_is_gone(contract, realm, target);
                (uses.reason(), key, text)
            }
            Unchanged::Fails => return Ok(()),
        };
        let state = IssueState::Open;
        let problem = Problem { key, state, text };
        Err(End::ForPeople { reason, problem })
    }

    /// Runs a consumer's tests as they are at the base, without its provider's old behaviour.
    async fn run_unchanged(
        &self,
        realm: &Realm,
        tests: &Tests,
        base: &CommitId,
        fixture: &FixtureRef,
        dir: &Path,
        deadline: Instant,
    ) -> Result<Unchanged, End> {
        let git = Git::new();
        let checkout = dir.join(WORKSPACE);
        let clone = git.clone_at(&realm.repo_url, base, &checkout);
        self.step(CLONING, deadline, clone).await?;
        self.export_fixture(fixture, &dir.join(FIXTURE), deadline)
            .await?;
        self.leave_check(tests, base, dir, deadline).await?;
        let left = deadline.saturating_duration_since(Instant::now());
        let env = self.worker.config.agent_env();
        let status = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Err(End::Stopped),
            status = tests.run_check(dir, env, left) => status,
        };
        match status {
            Some(0) => return Ok(Unchanged::ShowsNothing { tested: true }),
            Some(NOTHING_TESTED) => return Ok(Unchanged::ShowsNothing { tested: false }),
            _ => {}
        }
        let (tests, dir) = (tests.clone(), dir.to_owned());
        let said = blocking(move || Ok(tests.uses_gone(&dir)));
        let said = self.step("reading what the compiler says", deadline, said);
        Ok(said.await?.map_or(Unchanged::Fails, Unchanged::UsesGone))
    }

    /// Tells the log what does not become part of the patch, and returns it as a sentence, which
    /// is empty if there is nothing. What git leaves out anyway nobody will miss. `dir` is the
    /// directory of the run.
    async fn about(&self, left_out: Vec<LeftOut>, dir: &Path, checkout: &Path) -> String {
        if left_out.is_empty() {
            return String::new();
        }
        let candidates = left_out.iter().take(MAX_CANDIDATES);
        let candidates: Vec<_> = candidates.map(|l| l.path.as_str()).collect();
        // Whatever goes wrong, the files are mentioned.
        let ask = workspace::ignored(dir, checkout, &candidates);
        let ignored = match tokio::time::timeout(GIT_ANSWERS, ask).await {
            Ok(Ok(ignored)) => ignored,
            _ => HashSet::new(),
        };
        let mut missed = left_out;
        missed.retain(|l| !ignored.contains(&l.path));
        if missed.is_empty() {
            return String::new();
        }
        let named = missed.iter().take(MAX_NAMED);
        let named = named.map(|l| {
            let path = self.secrets.mask(&l.path);
            format!("{} ({})", clip(&path, MAX_PATH), l.what)
        });
        let named = ticket::listed(named.collect(), missed.len());
        let text = format!("Left out of the patch: {named}.");
        tracing::info!(task = %self.key, "{text}");
        text
    }

    /// Stores the diff. The work is done and paid for, so a store that fails is asked
    /// again.
    async fn store(&self, diff: &[u8], until: Instant) -> Result<mas_trust::Digest, End> {
        let mut told = false;
        loop {
            let put = self.worker.blobs.put(diff);
            match self.step("storing the diff", until, put).await {
                Err(End::Failed(why)) if Instant::now() + RETRY < until => {
                    if !std::mem::replace(&mut told, true) {
                        tracing::warn!(task = %self.key, %why, "trying again");
                    }
                    tokio::time::sleep(RETRY).await;
                }
                result => return result,
            }
        }
    }

    async fn realm(&self, name: &str, until: Instant) -> Result<Realm, End> {
        let template = Realm::template_in(&self.worker.config.space).realm(name);
        let found = scan_pages(&self.worker.space, &template, PAGE);
        let found = self.step("looking up the realm", until, found).await?.items;
        let realm = match self.worker.verifier() {
            Some(verifier) => realm_by_owner(&verifier, &found, name).cloned(),
            None => found.into_iter().next(),
        };
        realm
            .map(|realm| realm.item)
            .ok_or_else(|| End::Failed(format!("no realm {name:?} was declared by its owner")))
    }

    /// Whether the realm's policy has the tests stay that are there. Without a way to read it, the
    /// agent hears of it from the merge actor.
    async fn keeps_tests(&self, until: Instant) -> Result<bool, End> {
        let Some(verifier) = self.worker.verifier() else {
            return Ok(false);
        };
        let (space, realm) = (&self.worker.config.space, &self.claim.task.realm);
        let policy = newest_policy(&self.worker.space, space, &verifier, realm);
        let policy = self.step("looking up the policy", until, policy).await?;
        Ok(policy.is_some_and(|policy| keeps_tests(&policy)))
    }

    async fn export_fixture(
        &self,
        fixture: &FixtureRef,
        dest: &Path,
        until: Instant,
    ) -> Result<(), End> {
        let realm = self.realm(&fixture.realm, until).await?;
        let commit = CommitId::new(&fixture.commit).map_err(|e| End::failed("fixture", e))?;
        let git = Git::new();
        let export = git.export_commit(&realm.repo_url, &commit, dest);
        self.step("exporting the fixture", until, export).await?;
        Ok(())
    }

    fn brief(&self) -> Brief {
        let config = &self.worker.config;
        let brief = &self.claim.task.brief;
        let context = brief.context.iter().map(|doc| ContextDoc {
            name: doc.name.clone(),
            content: doc.content.clone(),
        });
        Brief {
            objective: brief.objective.clone(),
            work: match self.claim.task.role {
                TaskRole::Expand | TaskRole::Adapt | TaskRole::Contract => Work::Change,
                TaskRole::Test | TaskRole::Code => Work::Ticket,
                TaskRole::Answer => Work::Question,
            },
            context: context.collect(),
            constraints: brief.constraints.clone(),
            expected_output: brief.expected_output.clone(),
            limits: Limits {
                max_turns: config.max_turns,
                // Set when the harness starts.
                max_wall_clock: None,
                max_budget_usd: config.max_budget_usd,
            },
            env: config.agent_env(),
        }
    }

    /// Runs the harness to its end and returns the agent's summary.
    async fn drive(
        &self,
        mut brief: Brief,
        checkout: &Path,
        deadline: Instant,
        usage: &mut Option<Usage>,
    ) -> Result<String, End> {
        let harness = self.worker.config.harness_for(self.claim.task.role);
        let caps = harness.caps();
        let started = Instant::now();
        brief.limits.max_wall_clock = Some(deadline.saturating_duration_since(started));
        let stop = self.stop.child_token();
        let run = harness.run(brief, checkout, stop.clone());
        let mut stream = self.step("starting the harness", deadline, run).await?;

        let usage = usage.insert(Usage {
            person: self.worker.config.person.clone(),
            realm: self.claim.task.realm.clone(),
            provider: caps.provider.clone(),
            mode: mode(caps.mode).into(),
            billing_path: caps.billing_path.to_string(),
            task: self.key.clone(),
            input_tokens: 0,
            output_tokens: 0,
            wall_ms: 0,
            cost_usd: None,
        });
        let mut timed_out = false;
        // Set once the harness has been told to stop.
        let mut give_up = None;
        let last = loop {
            let event = tokio::select! {
                biased;
                () = stop.cancelled(), if give_up.is_none() => {
                    give_up = Some(Instant::now() + HARNESS_GRACE);
                    continue;
                }
                () = tokio::time::sleep_until(deadline), if give_up.is_none() => {
                    timed_out = true;
                    stop.cancel();
                    continue;
                }
                () = tokio::time::sleep_until(give_up.unwrap_or(deadline)), if give_up.is_some() => {
                    break None;
                }
                event = stream.next() => event,
            };
            match event {
                None => break None,
                Some(HarnessEvent::Progress { text }) => {
                    if text.starts_with(WARNING) {
                        tracing::warn!(task = %self.key, "{}", self.secrets.mask(&text));
                    } else {
                        tracing::debug!(task = %self.key, %text, "progress");
                    }
                    self.progress.notify_one();
                }
                Some(HarnessEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cost_usd,
                    billing_path,
                }) => {
                    usage.input_tokens = usage.input_tokens.saturating_add(input_tokens);
                    usage.output_tokens = usage.output_tokens.saturating_add(output_tokens);
                    if let Some(cost) = cost_usd {
                        usage.cost_usd = Some(usage.cost_usd.unwrap_or(0.0) + cost);
                    }
                    usage.billing_path = billing_path.to_string();
                }
                Some(last) => break Some(last),
            }
        };
        // Ends what is left of a harness that did not end by itself.
        drop(stream);
        usage.wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        if self.stop.is_cancelled() {
            return Err(End::Stopped);
        }
        match last {
            Some(HarnessEvent::Done { summary }) => Ok(summary),
            Some(HarnessEvent::LimitHit { resets_at, .. }) => Err(End::Limit(resets_at)),
            Some(HarnessEvent::Refused { reason }) => Err(End::Refused(reason)),
            Some(HarnessEvent::Unavailable { error }) => {
                Err(End::Unavailable(format!("{COULD_NOT_WORK}: {error}")))
            }
            _ if timed_out => Err(End::Failed("the wall-clock limit was reached".into())),
            Some(HarnessEvent::Failed { error }) => Err(End::failed("the agent failed", error)),
            _ => Err(End::Failed("the harness ended without a result".into())),
        }
    }

    fn sign(
        &self,
        base: &CommitId,
        diff: mas_trust::Digest,
        summary: String,
        touched: Vec<String>,
    ) -> Result<Patch, VocabError> {
        let task = &self.claim.task;
        let author = &self.worker.config.person;
        let statement = mas_trust::Patch {
            realm: task.realm.clone(),
            base: base.to_string(),
            diff: diff.clone(),
            task: self.key.clone(),
            author: author.clone(),
        };
        let envelope = sign_statement(&Statement::new(statement)?, &self.worker.config.key)?;
        Ok(Patch {
            realm: task.realm.clone(),
            contract: task.contract.clone(),
            target: task.target.clone(),
            author: author.clone(),
            role: task.role,
            round: task.round,
            base: base.clone(),
            diff,
            task: self.key.clone(),
            envelope,
            summary,
            touched,
        })
    }

    /// Trades the task for the patch, and the report on it if there is one.
    async fn offer(
        &self,
        patch: &Patch,
        report: Option<&Report>,
        usage: Option<&Usage>,
        until: Instant,
    ) -> Result<Outcome, End> {
        let what = "offering the patch";
        let space = &self.worker.config.space;
        // An `out` under a taken key would be dropped silently and the task with it.
        let same = Patch::template_in(space)
            .realm(patch.realm.as_str())
            .base(&patch.base)
            .diff(&patch.diff);
        let step = self
            .consume()
            .absent(same.into())
            .out_kind(space, patch)
            .map_err(|e| End::failed(what, e))?;
        let commit = self.hand_in(what, step, report, usage, until).await?;
        let commit =
            commit.ok_or_else(|| End::Failed("the same patch is already on offer".into()))?;
        Ok(Outcome::Patched {
            task: self.key.clone(),
            patch: first_out(&commit)?,
            diff: patch.diff.clone(),
            rev: commit.rev,
        })
    }

    /// Trades the task for a report alone.
    async fn tell(
        &self,
        report: &Report,
        usage: Option<&Usage>,
        until: Instant,
    ) -> Result<Outcome, End> {
        let commit = self
            .hand_in("reporting", self.consume(), Some(report), usage, until)
            .await?
            .ok_or_else(|| End::Failed("the space took no report".into()))?;
        Ok(Outcome::Reported {
            task: self.key.clone(),
            outcome: report.outcome,
            report: first_out(&commit)?,
            rev: commit.rev,
        })
    }

    /// The beginning of the step that ends the task. The fence keeps a worker that lost its lease
    /// from making it.
    fn consume(&self) -> Step {
        Step::new().consume(self.claim.task.id(), self.claim.fence)
    }

    /// Makes the step that ends the task, with the report and the usage. Not interrupted by
    /// cancellation: it is either made or not. Returns `None` if one of its guards does not hold.
    async fn hand_in(
        &self,
        what: &str,
        mut step: Step,
        report: Option<&Report>,
        usage: Option<&Usage>,
        until: Instant,
    ) -> Result<Option<Commit>, End> {
        let failed = |e: VocabError| End::failed(what, e);
        let space = &self.worker.config.space;
        if let Some(report) = report {
            step = step.out_kind(space, report).map_err(failed)?;
        }
        if let Some(usage) = usage {
            let tuple = usage.to_tuple(space).map_err(failed)?;
            step = step.out_with(tuple, self.usage_opts());
        }
        let step = step.idem(self.name("offer"));
        let mut until = until;
        let (mut last, mut told) = (false, false);
        loop {
            let made = self.worker.space.step(&step, Duration::ZERO);
            // Whether it was made is unknown; the idempotency key makes it safe to ask.
            let why = match tokio::time::timeout_at(until, made).await {
                Ok(Ok(commit)) => return Ok(commit),
                Ok(Err(e)) if is_passing(&e) => e.to_string(),
                Err(_) => "no answer".to_owned(),
                Ok(Err(SpaceError::LeaseLost { .. })) => {
                    self.lost.store(true, Ordering::SeqCst);
                    return Err(End::Stopped);
                }
                Ok(Err(e)) => return Err(failed(e.into())),
            };
            if last {
                return Err(End::failed(&format!("{what}, with unknown result"), why));
            }
            if !std::mem::replace(&mut told, true) {
                tracing::warn!(task = %self.key, %why, "waiting for the space while {what}");
            }
            if Instant::now() + RETRY >= until {
                // One more try, with time of its own, before calling it a failure.
                last = true;
                until = Instant::now() + self.worker.config.finish_timeout;
            }
            tokio::time::sleep(RETRY).await;
        }
    }
}

/// Whether changes can go with the report. An answer has none, nor has work that is not done.
fn may_offer(report: &Report) -> bool {
    report.outcome == ReportOutcome::Done && report.role != TaskRole::Answer
}

/// Id of the tuple that a step has put out first.
fn first_out(commit: &Commit) -> Result<u64, End> {
    let first = commit.outs.first();
    first
        .map(|out| out.tuple.id())
        .ok_or_else(|| End::Failed("the step has put out nothing".into()))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(std::io::Error::other)?
}

/// What goes with the patch: the agent's summary, as much of it as there is room for, and what
/// became of its files.
fn with_note(summary: &str, left_out: &str) -> String {
    let between = if left_out.is_empty() || summary.is_empty() {
        ""
    } else {
        "\n\n"
    };
    let room = MAX_SUMMARY.saturating_sub(between.len() + left_out.len());
    format!("{}{between}{left_out}", clip(summary, room))
}

/// What somebody else's realm allows this person, for the agent, which could not know why its
/// patch was turned down.
fn allowed_paths(delegation: &Delegation) -> String {
    format!(
        "The owner of this repository allows you to change, add or delete only files that match \
         `{}` (`*` stays within a directory, `**` does not). A patch that touches any other file \
         is turned down. If the task takes more than that, say so in your summary.",
        delegation.paths.join("` or `")
    )
}

/// Where the provider is and how it is judged with. `how` says more about how it leaves its old
/// behaviour out.
fn fixture_doc(fixture: &FixtureRef, dest: &Path, how: Option<&str>) -> ContextDoc {
    let dest = dest.display();
    let how = how.map(|how| format!(" {how}")).unwrap_or_default();
    ContextDoc {
        name: "provider checkout".into(),
        content: format!(
            "The provider this work depends on (realm {}, commit {}) is checked out for \
             reading at\n\n    {dest}\n\nwhich is ../fixture seen from the workspace. Tests find \
             it through the environment variable MAS_FIXTURE_DIR, and MAS_OLD_PATH=off makes it \
             leave out its old behaviour.{how} The result is judged without the old behaviour and \
             must also work with it. Changes to that directory are discarded.",
            fixture.realm, fixture.commit
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_summary_makes_room_for_what_was_left_out() {
        assert_eq!(with_note("", ""), "");
        assert_eq!(with_note("Done.", ""), "Done.");
        assert_eq!(with_note("", "Left out."), "Left out.");
        assert_eq!(with_note("Done.", "Left out."), "Done.\n\nLeft out.");
        let long = "x".repeat(MAX_SUMMARY);
        assert_eq!(with_note(&long, ""), long);
        let text = with_note(&long, "Left out.");
        assert_eq!(text.len(), MAX_SUMMARY);
        assert!(text.ends_with("x...\n\nLeft out."));
    }
}
