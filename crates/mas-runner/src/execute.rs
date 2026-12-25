//! From a request to signed evidence, without touching the request's tuple.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use mas_core::SpaceError;
use mas_trust::{
    sign_statement, Audience, BaseRef, Discharges, FixtureRun, KitManifest, KitRef, Lineage,
    LogRef, NonVacuityCounts, Observed, OnOff, OracleClass, Phase, PolicyRef, RunCounts,
    RunnerIdentity, Statement, TaskRole, TestExecution, TestResult, TestsRef, TrustError,
};
use mas_vocab::kinds::{Evidence, MergeRecord, Realm, TestKit, VerifyRequest};
use mas_vocab::{
    pack_dir, realm_by_owner, scan_pages, tree_digest, unpack_archive, BlobError, CommitId,
    Framework, Git, GitError, Kind, KitSelector, Merges, RepoDir, TestFiles, TreeError, Typed,
    VocabError, PRE_EXISTING,
};
use tempfile::TempDir;
use tokio::time::Instant;

use crate::adapter::{interrupted, AdapterError, Outcome, Problem, Run, Target};
use crate::files::{self, Contents};
use crate::runner::{Runner, CALL_TIMEOUT};

/// Tuples read by one scan. All are looked at, however many somebody has forged.
const PAGE: usize = 1_000;

/// Why a request could not be carried out. Says nothing about the subject.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Trouble {
    #[error(transparent)]
    Space(#[from] SpaceError),
    #[error(transparent)]
    Vocab(#[from] VocabError),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error(transparent)]
    Blob(#[from] BlobError),
    #[error("test tree: {0}")]
    Tree(#[from] TreeError),
    #[error(transparent)]
    Trust(#[from] TrustError),
    #[error(transparent)]
    Adapter(#[from] AdapterError),
    #[error("file system: {0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Refused(String),
}

fn refused(why: impl Into<String>) -> Trouble {
    Trouble::Refused(why.into())
}

/// What a carried-out request leads to.
pub(crate) struct Product {
    pub(crate) evidence: Evidence,
    /// The kit minted for the run, if it was a `pre-existing` one.
    pub(crate) kit: Option<TestKit>,
}

/// The kit to run, established and unpacked.
struct Kit {
    reference: KitRef,
    tests: TestFiles,
    tree: mas_trust::Digest,
    /// What `tree` stands for, file by file.
    contents: Arc<Contents>,
    declared: BTreeSet<String>,
    source_commit: Option<String>,
    minted: Option<TestKit>,
}

impl Kit {
    /// Whether one of its tests is that the subject builds without the provider's checkout.
    fn checks_own_go_mod(&self) -> bool {
        self.declared.contains(mas_go::OWN_GO_MOD)
    }

    /// Whether the workspace has the kit's tests.
    async fn is_intact(&self, workspace: &Workspace) -> io::Result<bool> {
        let contents = self.contents.clone();
        let tests = self.tests.dir().in_checkout(&workspace.subject);
        blocking(move || Ok(contents.are_in(&tests))).await
    }
}

/// Directories nothing is ever executed in; runs get copies.
struct Pristine {
    dir: TempDir,
    /// Whether the provider is another checkout than the subject.
    has_fixture: bool,
}

impl Pristine {
    fn subject(&self) -> PathBuf {
        self.dir.path().join("subject")
    }
    fn fixture(&self) -> PathBuf {
        self.dir.path().join("fixture")
    }
    /// For a tree of tests, before it is put into a checkout.
    fn staging(&self) -> io::Result<TempDir> {
        temp_dir(self.dir.path(), "tests-")
    }
    fn target<'a>(&self, places: &'a (PathBuf, PathBuf), kit: &'a Kit) -> Target<'a> {
        Target {
            tests: &kit.tests,
            subject: &places.0,
            fixture: &places.1,
            old_path: OnOff::On,
            own_go_mod: kit.checks_own_go_mod(),
        }
    }
    /// The checkouts of the subject and of its provider.
    fn places(&self) -> (PathBuf, PathBuf) {
        let subject = self.subject();
        let provider = match self.has_fixture {
            true => self.fixture(),
            false => subject.clone(),
        };
        (subject, provider)
    }
}

/// A copy of a checkout and its provider for one process.
struct Workspace {
    _dir: TempDir,
    subject: PathBuf,
    fixture: PathBuf,
}

impl Workspace {
    async fn new(work_dir: &Path, subject: PathBuf, fixture: Option<PathBuf>) -> io::Result<Self> {
        let dir = temp_dir(work_dir, "mas-run-")?;
        let to = dir.path().join("subject");
        let other = dir.path().join("fixture");
        blocking(move || {
            files::copy_dir(&subject, &to)?;
            let fixture = match fixture {
                Some(from) => {
                    files::copy_dir(&from, &other)?;
                    other
                }
                None => to.clone(),
            };
            Ok(Workspace {
                _dir: dir,
                subject: to,
                fixture,
            })
        })
        .await
    }

    fn target<'a>(&'a self, tests: &'a TestFiles, old_path: OnOff, own_go_mod: bool) -> Target<'a> {
        Target {
            tests,
            subject: &self.subject,
            fixture: &self.fixture,
            old_path,
            own_go_mod,
        }
    }
}

fn temp_dir(parent: &Path, prefix: &str) -> io::Result<TempDir> {
    tempfile::Builder::new().prefix(prefix).tempdir_in(parent)
}

async fn blocking<T: Send + 'static, E: From<io::Error> + Send + 'static>(
    f: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, E> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(io::Error::other)?
}

/// How long a step may take that has to end before `until`. A little less than there is, so
/// that it can still be said what took too long.
fn time_left(until: Instant) -> Duration {
    until.saturating_duration_since(Instant::now()).mul_f32(0.9)
}

fn test_files(framework: &str, dir: RepoDir) -> Result<TestFiles, Trouble> {
    let known = Framework::named(framework)
        .ok_or_else(|| refused(format!("no adapter for framework {framework:?}")))?;
    TestFiles::new(known, dir).map_err(refused)
}

impl Runner {
    /// Bounds steps that depend on repositories, blobs and the space.
    async fn bounded<T>(
        &self,
        what: &str,
        work: impl Future<Output = Result<T, Trouble>>,
    ) -> Result<T, Trouble> {
        match tokio::time::timeout(self.config.prepare_timeout, work).await {
            Ok(result) => result,
            Err(_) => Err(refused(format!("{what} took too long"))),
        }
    }

    /// Carries out a request. `attempt` counts from 1.
    pub(crate) async fn execute(
        &self,
        request: &VerifyRequest,
        attempt: u32,
    ) -> Result<Product, Trouble> {
        if request.runs > self.config.max_runs {
            let max = self.config.max_runs;
            return Err(refused(format!(
                "{} runs asked for, at most {max} done",
                request.runs
            )));
        }
        self.check_key(self.refresh_trust().await?)?;
        let until = Instant::now() + self.config.prepare_timeout;
        let (pristine, kit, rev) = self
            .bounded("preparing the checkouts", self.prepare(request, until))
            .await?;
        // Without a fixture the setting has no meaning, except to a provider's switch.
        let old_path = request.fixture.as_ref().map_or(OnOff::On, |f| f.old_path);

        let started_at = Utc::now();
        let mut runs = Vec::new();
        for _ in 0..request.runs {
            let fixture = pristine.has_fixture.then(|| pristine.fixture());
            let workspace =
                Workspace::new(&self.config.work_dir, pristine.subject(), fixture).await?;
            // Before the run as well: an earlier one may have changed what was copied.
            let mut intact = kit.is_intact(&workspace).await?;
            let target = workspace.target(&kit.tests, old_path, kit.checks_own_go_mod());
            let mut run = self.sandbox.run(target, &kit.declared).await?;
            intact &= kit.is_intact(&workspace).await?;
            if !intact {
                run.fail(Problem::TestTree);
            }
            runs.push(run);
        }
        let finished_at = Utc::now();

        let text = render_log(&runs);
        let log = self
            .bounded("storing the log", async {
                Ok(self.blobs.put(&text).await?)
            })
            .await?;
        let tally = Tally::of(&runs);
        let statement = self.statement(
            request,
            attempt,
            rev,
            &kit,
            tally,
            (started_at, finished_at),
        );
        let envelope = sign_statement(&statement, &self.key)?;
        // Evidence nobody accepts would use up the request, so it is held to what its readers
        // will. The key may have expired or been revoked since the start. If the space does
        // not answer now, the policy known so far has to do.
        let now = tokio::time::timeout(CALL_TIMEOUT, self.refresh_trust()).await;
        let now = now.ok().and_then(Result::ok).unwrap_or(rev);
        self.check_key(now)?;
        let observed = Observed::at(now.saturating_add(1), Utc::now());
        self.verifier().verify(&envelope, observed)?;
        Ok(Product {
            evidence: Evidence {
                request: request.clone(),
                result: statement.predicate.result,
                statement: envelope.statement_digest()?,
                kit_manifest: kit.reference.manifest_digest,
                envelope,
                log,
            },
            kit: kit.minted,
        })
    }

    /// The realm as its owner declared it, and the revision it was seen at.
    async fn realm(&self, name: &str) -> Result<(Realm, u64), Trouble> {
        let template = Realm::template_in(&self.config.space).realm(name);
        let found = scan_pages(&*self.space, &template, PAGE).await?;
        match realm_by_owner(&self.verifier(), &found.items, name) {
            Some(realm) => Ok((realm.item.clone(), found.rev)),
            None => Err(refused(format!(
                "no realm {name:?} was declared by its owner"
            ))),
        }
    }

    /// Downloads what a target's tests need. What is said about it is for this runner's
    /// operator: the space must not learn it from a runner that has credentials.
    async fn fetch(&self, target: Target<'_>, until: Instant) -> Result<(), AdapterError> {
        let said = match self.sandbox.fetch(target, time_left(until)).await {
            Ok(said) => said,
            Err(AdapterError::Fetching { limit, output }) => {
                tracing::warn!("fetching modules took more than {limit:?}: {output}");
                return Err(AdapterError::Fetching { limit, output });
            }
            Err(other) => return Err(other),
        };
        if !said.is_empty() {
            tracing::warn!("not everything that the tests need could be fetched: {said}");
        }
        Ok(())
    }

    async fn prepare(
        &self,
        request: &VerifyRequest,
        until: Instant,
    ) -> Result<(Pristine, Kit, u64), Trouble> {
        let git = Git::new();
        let (realm, mut rev) = self.realm(&request.realm).await?;
        let mut pristine = Pristine {
            dir: temp_dir(&self.config.work_dir, "mas-checkout-")?,
            has_fixture: false,
        };
        git.export_commit(&realm.repo_url, &request.subject, &pristine.subject())
            .await?;
        // A provider tested as its own fixture is not needed twice.
        let itself =
            |f: &FixtureRun| f.realm == request.realm && f.commit == request.subject.as_str();
        if let Some(fixture) = request.fixture.as_ref().filter(|f| !itself(f)) {
            let (provider, seen) = self.realm(&fixture.realm).await?;
            rev = rev.max(seen);
            let commit = fixture
                .commit
                .parse()
                .map_err(|e: mas_vocab::IdentError| refused(e.to_string()))?;
            git.export_commit(&provider.repo_url, &commit, &pristine.fixture())
                .await?;
            pristine.has_fixture = true;
        }
        let kit = match &request.kit {
            KitSelector::PreExisting => {
                self.pre_existing(request, &realm, &pristine, until).await?
            }
            KitSelector::Manifest(digest) => {
                let (kit, seen) = self.published(request, digest, &pristine).await?;
                rev = rev.max(seen);
                kit
            }
        };
        let places = pristine.places();
        self.fetch(pristine.target(&places, &kit), until).await?;
        Ok((pristine, kit, rev))
    }

    /// The provider's expand commit for the request's contract and target, as its merge
    /// actor signed it: the provider version consumers adapt to. If there are several, the
    /// newest counts, as it does for the flow rules and the merge actors ([`Merges`]).
    async fn expanded(&self, request: &VerifyRequest, provider: &str) -> Result<CommitId, Trouble> {
        let template = MergeRecord::template_in(&self.config.space)
            .realm(provider)
            .role(TaskRole::Expand)
            .contract(&request.contract)
            .target(&request.target);
        let found = scan_pages(&*self.space, &template, PAGE).await?;
        let merges = Merges::sift(&self.verifier(), found.items);
        let (role, target) = (TaskRole::Expand, &request.target);
        match merges.newest(provider, role, &request.contract, target) {
            Some(record) => Ok(record.candidate.clone()),
            None => Err(refused(format!(
                "there is no merge record of an expand patch of realm {provider:?} for {:?}, \
                 so the tests to expect are unknown",
                request.contract
            ))),
        }
    }

    /// Overlays the realm's own tests and mints the manifest for them.
    async fn pre_existing(
        &self,
        request: &VerifyRequest,
        realm: &Realm,
        pristine: &Pristine,
        until: Instant,
    ) -> Result<Kit, Trouble> {
        let git = Git::new();
        let tests = test_files(&realm.framework, realm.test_dir.clone())?;
        // A merged consumer is judged by the tests it was merged with.
        let source = match request.phase {
            Phase::ProviderVerify => &request.subject,
            Phase::Control | Phase::Green | Phase::Regression => &request.tests_from,
        };
        let url = &realm.repo_url;
        let staging = pristine.staging()?;
        let staged = staging.path().to_owned();
        git.export_tests(url, source, &tests, &staged).await?;
        // The listing may execute code, hence in a checkout of its own.
        let plain = pristine.dir.path().join("listing");
        git.export_commit(url, source, &plain).await?;
        let (tree, archive, contents) = blocking({
            let (tests, subject, plain) = (tests.clone(), pristine.subject(), plain.clone());
            move || {
                tests.replace(&subject, &staged)?;
                tests.replace(&plain, &staged)?;
                let contents = Contents::of(&staged)?;
                Ok::<_, Trouble>((tree_digest(&staged)?, pack_dir(&staged)?, contents))
            }
        })
        .await?;
        let fixture = match (&request.fixture, request.phase) {
            // Here the fixture is what is being judged. It must not have a say in which tests
            // there are, nor keep them from being listed.
            (Some(fixture), Phase::ProviderVerify) => {
                let commit = self.expanded(request, &fixture.realm).await?;
                let (provider, _) = self.realm(&fixture.realm).await?;
                let to = pristine.dir.path().join("listing-fixture");
                git.export_commit(&provider.repo_url, &commit, &to).await?;
                Some(to)
            }
            _ => pristine.has_fixture.then(|| pristine.fixture()),
        };
        // Only where the subject is what is being judged.
        let own_go_mod = fixture.is_some() && request.phase != Phase::ProviderVerify;
        let workspace = Workspace::new(&self.config.work_dir, plain, fixture).await?;
        let target = workspace.target(&tests, OnOff::On, own_go_mod);
        self.fetch(target, until).await?;
        let declared = self.sandbox.list(target, time_left(until)).await?;

        let manifest = KitManifest {
            name: format!("{PRE_EXISTING}:{}", realm.realm),
            role: PRE_EXISTING.into(),
            oracle: OracleClass::PreExisting,
            realm: None,
            framework: realm.framework.clone(),
            test_dir: realm.test_dir.to_string(),
            tree_digest: tree.clone(),
            declared_tests: declared.clone(),
            network: "none".into(),
        };
        let archive = self.blobs.put(&archive).await?;
        let kit = TestKit::sign(&manifest, &realm.realm, &self.identity, archive, &self.key)?;
        Ok(Kit {
            reference: KitRef {
                manifest_digest: kit.digest.clone(),
                role: kit.role.clone(),
                oracle: kit.oracle,
                author: kit.author.clone(),
            },
            tests,
            tree,
            contents: Arc::new(contents),
            declared: declared.into_iter().collect(),
            source_commit: Some(source.to_string()),
            minted: Some(kit),
        })
    }

    /// Puts a published kit in place of the subject's tests.
    ///
    /// Any owner can publish a tuple about any kit, and where its archive is stands outside
    /// what is signed. So one that is no good says nothing about the others.
    async fn published(
        &self,
        request: &VerifyRequest,
        digest: &mas_trust::Digest,
        pristine: &Pristine,
    ) -> Result<(Kit, u64), Trouble> {
        let template = TestKit::template_in(&self.config.space).digest(digest.clone());
        let found = scan_pages(&*self.space, &template, PAGE).await?;
        let mut trouble = None;
        for kit in &found.items {
            match self.unpack(request, kit, pristine).await {
                Ok((kit, seen)) => return Ok((kit, found.rev.max(seen))),
                Err(e) => trouble = trouble.or(Some(e)),
            }
        }
        let malformed = found.malformed.into_iter().next().map(|m| m.error.into());
        Err(trouble
            .or(malformed)
            .unwrap_or_else(|| refused(format!("kit {digest} is not published"))))
    }

    /// Checks a kit and puts it in place of the subject's tests.
    async fn unpack(
        &self,
        request: &VerifyRequest,
        kit: &Typed<TestKit>,
        pristine: &Pristine,
    ) -> Result<(Kit, u64), Trouble> {
        let digest = &kit.digest;
        let verified = kit.verify(&self.verifier())?;
        let manifest = verified
            .get::<KitManifest>()
            .ok_or_else(|| refused("the kit has no manifest"))?;
        // For a provider kit the verifier has established that the signer is an owner of the
        // realm the manifest names. No other class names one.
        let owner = manifest
            .realm
            .as_ref()
            .filter(|_| manifest.oracle == OracleClass::Provider)
            .ok_or_else(|| {
                refused(format!(
                    "kit {digest} is not a provider kit; its author's authority cannot be judged"
                ))
            })?;
        let (provider, seen) = self.realm(owner).await?;
        if !provider.provides.contains(&request.contract) {
            return Err(refused(format!(
                "kit {digest} is by realm {owner:?}, which does not provide {:?}",
                request.contract
            )));
        }
        let test_dir = RepoDir::new(manifest.test_dir.as_str())
            .map_err(|e| refused(format!("the kit's test directory: {e}")))?;
        let tests = test_files(&manifest.framework, test_dir)?;
        let archive = self.blobs.get(&kit.archive).await?;
        let staging = pristine.staging()?;
        let staged = staging.path().to_owned();
        let (tree, contents) = blocking(move || {
            unpack_archive(&archive, &staged)?;
            Ok::<_, Trouble>((tree_digest(&staged)?, Contents::of(&staged)?))
        })
        .await?;
        if tree != manifest.tree_digest {
            return Err(refused(format!(
                "the archive of kit {digest} has tree digest {tree}, its manifest says {}",
                manifest.tree_digest
            )));
        }
        blocking({
            let (tests, subject) = (tests.clone(), pristine.subject());
            move || Ok::<_, Trouble>(tests.replace(&subject, staging.path())?)
        })
        .await?;
        let kit = Kit {
            reference: KitRef {
                manifest_digest: digest.clone(),
                role: manifest.role.clone(),
                oracle: manifest.oracle,
                author: kit.author.clone(),
            },
            tests,
            tree,
            contents: Arc::new(contents),
            declared: manifest.declared_tests.iter().cloned().collect(),
            source_commit: None,
            minted: None,
        };
        Ok((kit, seen))
    }

    /// Section 4.3: everything is from the request or observed by the runner.
    fn statement(
        &self,
        request: &VerifyRequest,
        attempt: u32,
        rev: u64,
        kit: &Kit,
        tally: Tally,
        (started_at, finished_at): (DateTime<Utc>, DateTime<Utc>),
    ) -> Statement<TestExecution> {
        let predicate = TestExecution {
            result: tally.result,
            audience: Audience {
                space_id: self.config.space_id.clone(),
            },
            runner: RunnerIdentity {
                identity: self.identity.clone(),
                trust_domain: self.verifier().trust_policy().trust_domain.clone(),
            },
            phase: request.phase,
            kit: kit.reference.clone(),
            tests: TestsRef {
                tree_digest: kit.tree.clone(),
                source_commit: kit.source_commit.clone(),
            },
            fixture: request.fixture.clone(),
            lineage: Lineage {
                contract: request.contract.clone(),
                target: request.target.clone(),
            },
            discharges: request.obligation.as_ref().map(|key| Discharges {
                obligation: key.clone(),
                attempt,
            }),
            base: BaseRef {
                commit: request.base.to_string(),
            },
            runs: tally.runs,
            non_vacuity: NonVacuityCounts {
                declared: count(kit.declared.len()),
                executed: count(tally.passed.len() + tally.failed.len()),
                skipped: tally.skipped,
            },
            passed_tests: tally.passed,
            failed_tests: tally.failed,
            policy: request.policy.clone().map(|digest| PolicyRef { digest }),
            log: LogRef { rev },
            started_at,
            finished_at,
        };
        Statement::test_execution(&request.realm, request.subject.as_str(), predicate)
    }
}

/// All runs taken together.
struct Tally {
    result: TestResult,
    runs: RunCounts,
    passed: Vec<String>,
    failed: Vec<String>,
    skipped: u32,
}

impl Tally {
    /// A test counts with its worst outcome. One that passed in some runs but is missing in
    /// others has failed, or was interrupted if those were cut short, so that everything
    /// executed is in one of the lists.
    /// A run's problem is listed as a failed test, too, and counts as executed: readers hold
    /// `executed` against the length of the lists.
    fn of(runs: &[Run]) -> Self {
        let mut worst: BTreeMap<&str, (Outcome, usize)> = BTreeMap::new();
        for (id, outcome) in runs.iter().flat_map(|r| &r.outcomes) {
            let entry = worst.entry(id).or_insert((*outcome, 0));
            entry.0 = entry.0.max(*outcome);
            entry.1 += 1;
        }
        let (mut passed, mut failed, mut skipped) = (Vec::new(), BTreeSet::new(), 0);
        for (id, (outcome, seen)) in worst {
            let missing = || runs.iter().filter(|r| !r.outcomes.contains_key(id));
            match outcome {
                Outcome::Passed if seen == runs.len() => passed.push(id.to_owned()),
                Outcome::Passed if missing().all(Run::was_cut_short) => {
                    failed.insert(interrupted(id));
                }
                Outcome::Passed | Outcome::Failed => {
                    failed.insert(id.to_owned());
                }
                Outcome::Skipped => skipped += 1,
            }
        }
        let good = runs.iter().filter(|r| r.passed()).count();
        Tally {
            result: if good == runs.len() {
                TestResult::Passed
            } else {
                TestResult::Failed
            },
            runs: RunCounts {
                n: count(runs.len()),
                passed: count(good),
            },
            passed,
            failed: failed.into_iter().collect(),
            skipped,
        }
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn render_log(runs: &[Run]) -> Vec<u8> {
    let mut log = Vec::new();
    for (i, run) in runs.iter().enumerate() {
        let mut head = format!(
            "== run {} of {}: {} passed, {} failed, {} skipped",
            i + 1,
            runs.len(),
            run.count(Outcome::Passed),
            run.count(Outcome::Failed),
            run.count(Outcome::Skipped),
        );
        if let Some(problem) = &run.problem {
            let _ = write!(head, "; {problem}");
        }
        log.extend_from_slice(head.as_bytes());
        log.push(b'\n');
        log.extend_from_slice(&run.output.bytes);
        if run.output.truncated {
            log.extend_from_slice(b"\n[output truncated]");
        }
        log.push(b'\n');
    }
    log
}
