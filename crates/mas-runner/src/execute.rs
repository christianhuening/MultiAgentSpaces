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
use mas_go::{Missing, Settings, OWN_GO_MOD};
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

use crate::adapter::{
    interrupted, still_missing, AdapterError, Broken, Lack, Listing, Outcome, Run, Target,
    GIVE_ACCESS,
};
use crate::files::Contents;
use crate::named::Named;
use crate::runner::{Runner, CALL_TIMEOUT};
use crate::suite::{self, blocking, temp_dir, time_left, Files, Suite, Workspace};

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

/// Where it comes from that a run needs what this machine does not have.
enum Source {
    /// The patch names a version that does not exist.
    NoSuchVersion,
    /// Only the patch names it, in whatever version.
    Patch,
    /// It is not the patch's fault, or nobody can tell.
    Elsewhere,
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
    suite: Suite,
    tree: mas_trust::Digest,
    source_commit: Option<String>,
    minted: Option<TestKit>,
    /// For a `control` run, what is wrong if the subject does not even compile with the old
    /// behaviour.
    broken: Option<Broken>,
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
    /// The checkout of the provider, if it is another.
    fn provider(&self) -> Option<PathBuf> {
        self.has_fixture.then(|| self.fixture())
    }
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

    /// Carries out the request whose tuple is `id`. `attempt` counts from 1.
    pub(crate) async fn execute(
        &self,
        id: u64,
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
        let (pristine, kit, missing, rev) = self
            .bounded("preparing the checkouts", self.prepare(request, until))
            .await?;
        // Without a fixture the setting has no meaning, except to a provider's switch.
        let old_path = request.fixture.as_ref().map_or(OnOff::On, |f| f.old_path);

        let started_at = Utc::now();
        let mut runs = Vec::new();
        if let Some(broken) = &kit.broken {
            runs.push(Run::of_broken(broken));
        }
        while kit.broken.is_none() && runs.len() < request.runs as usize {
            let (subject, fixture) = (pristine.subject(), pristine.provider());
            let workspace = Workspace::new(&self.config.work_dir, subject, fixture).await?;
            let mut run = kit.suite.run(&self.sandbox, &workspace, old_path).await?;
            if let Some(lack) = run.lack.take() {
                let lack = lack.explained_by(&missing);
                let has_failed = runs.iter().chain([&run]).any(Run::has_failed);
                if lack.test == OWN_GO_MOD && has_failed {
                    run.does_not_tell();
                } else {
                    let provider = pristine.provider();
                    self.settle(id, request, &kit, provider, &lack, &mut run)
                        .await?;
                }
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

    /// Decides what a run shows without something that this machine does not have. As a rule that is
    /// nothing. But a patch cannot wait for ever for a version that does not exist, nor for what only
    /// the patch asks for and nobody has: an agent may have made it up.
    async fn settle(
        &self,
        id: u64,
        request: &VerifyRequest,
        kit: &Kit,
        provider: Option<PathBuf>,
        lack: &Lack,
        run: &mut Run,
    ) -> Result<(), Trouble> {
        // What was there before a change is not its fault.
        let source = match request.phase == Phase::Control || lack.modules.is_empty() {
            true => Source::Elsewhere,
            false => self.source(request, kit, provider, lack).await,
        };
        let within = in_words(self.config.version_patience);
        let without_it = |asks: &str| match request.fixture {
            Some(_) => format!("Neither the realm's branch nor the provider {asks}s"),
            None => format!("The realm's branch does not {asks}"),
        };
        let (yet, at_last) = match source {
            Source::Elsewhere => return Err(refused(format!("no result: {lack}"))),
            Source::NoSuchVersion => (
                format!("{lack} If that does not turn up within {within}, the run counts as failed."),
                format!("It has not turned up within {within}. go.mod has to name one that exists."),
            ),
            Source::Patch if lack.is_of_go() => (
                format!(
                    "the patch needs a newer Go than this runner has. {}. go.mod has to do with an \
                     older one, or whoever runs the runner has to install a newer one. If neither is \
                     done within {within}, the run counts as failed.",
                    lack.named()
                ),
                format!(
                    "{} for it, but the patch does. The \
                     runner has waited {within} for a newer Go.\nThe go directive in go.mod, or the \
                     module that needs this, has to be one that does with the runner's Go. If the \
                     patch cannot do without it, whoever runs the runner has to install a newer one \
                     first.",
                    without_it("ask")
                ),
            ),
            Source::Patch => (
                format!(
                    "the patch brings in modules that this runner cannot get: {}. If there is no such \
                     module, the patch has to do without it. If there is, this is for whoever runs the \
                     runner. {GIVE_ACCESS} If nothing of that is done within {within}, the run counts \
                     as failed.",
                    lack.named()
                ),
                format!(
                    "{} this, but the patch does. The \
                     runner has tried to get it for {within}.\nIf it does not exist, take it out of \
                     the code and of go.mod. If it does, whoever runs the runner has to give it access \
                     first.",
                    without_it("name")
                ),
            ),
        };
        if !self.has_waited_for(id, &lack.modules) {
            return Err(refused(format!("no result yet: {yet}")));
        }
        run.lacks(lack, &at_last);
        Ok(())
    }

    /// Where it comes from that a run needs what this machine does not have.
    async fn source(
        &self,
        request: &VerifyRequest,
        kit: &Kit,
        provider: Option<PathBuf>,
        lack: &Lack,
    ) -> Source {
        let known = self.bounded("reading the base commit", async {
            let (realm, _) = self.realm(&request.realm).await?;
            let dir = temp_dir(&self.config.work_dir, "mas-base-")?;
            let to = dir.path();
            let git = Git::new();
            git.export_commit(&realm.repo_url, &request.base, to)
                .await?;
            let module = kit.suite.tests.dir().in_checkout(to);
            blocking(move || {
                let _dir = dir;
                let provider = provider.as_deref().map(Named::in_checkout);
                Ok([
                    Named::in_module(&module)?,
                    provider.transpose()?.unwrap_or_default(),
                ])
            })
            .await
        });
        let known = match known.await {
            Ok(known) => Some(known),
            Err(error) => {
                tracing::warn!(%error, "nobody knows whether a patch has brought in {}", lack.named());
                None
            }
        };
        let any = |is: &dyn Fn(&Named, &Missing) -> bool| {
            let known = known.iter().flatten();
            lack.modules.iter().any(|m| known.clone().any(|k| is(k, m)))
        };
        if lack.is_nowhere() && !any(&Named::has_version) {
            Source::NoSuchVersion
        } else if known.is_some() && !any(&Named::has) {
            Source::Patch
        } else {
            Source::Elsewhere
        }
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

    /// Downloads what a target's tests need, and returns what could not be had. What is said about
    /// it is for this runner's operator: the space must not learn it from a runner that has
    /// credentials.
    async fn fetch(
        &self,
        target: Target<'_>,
        until: Instant,
    ) -> Result<Vec<Missing>, AdapterError> {
        let fetched = match self.sandbox.fetch(target, time_left(until)).await {
            Ok(fetched) => fetched,
            Err(AdapterError::Fetching {
                limit,
                missing,
                output,
            }) => {
                let seconds = limit.as_secs();
                let named = still_missing(&missing);
                tracing::warn!("fetching modules was not done within {seconds} s; {named}{output}");
                return Err(AdapterError::Fetching {
                    limit,
                    missing,
                    output,
                });
            }
            Err(other) => return Err(other),
        };
        if !fetched.said.is_empty() {
            let said = &fetched.said;
            tracing::warn!("not everything that the tests need could be fetched: {said}");
        }
        Ok(fetched.missing)
    }

    /// Lists the tests of a checkout. That may execute code, hence it is done in a copy.
    async fn list(
        &self,
        (checkout, provider): (&Path, Option<&Path>),
        tests: &TestFiles,
        settings: &Settings,
        asks: bool,
        until: Instant,
    ) -> Result<Listing, AdapterError> {
        let copies = (checkout.to_owned(), provider.map(Path::to_owned));
        let workspace = Workspace::new(&self.config.work_dir, copies.0, copies.1).await?;
        // With the old behaviour, so that what goes with it is missed in `control`.
        let target = workspace.to_list(tests, settings, OnOff::On, asks);
        let missing = self.fetch(target, until).await?;
        let listing = self.sandbox.list(target, time_left(until), &missing);
        listing.await
    }

    async fn prepare(
        &self,
        request: &VerifyRequest,
        until: Instant,
    ) -> Result<(Pristine, Kit, Vec<Missing>, u64), Trouble> {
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
                let (kit, seen) = self.published(request, digest, &realm, &pristine).await?;
                rev = rev.max(seen);
                kit
            }
        };
        let mut missing = Vec::new();
        if kit.broken.is_none() {
            let (subject, fixture) = (pristine.subject(), pristine.provider());
            let target = kit.suite.to_fetch(&subject, fixture.as_deref());
            missing = match self.fetch(target, until).await {
                // The run shows whether they matter, and it is told apart who has asked for them.
                Err(AdapterError::Fetching { missing, .. }) if !missing.is_empty() => missing,
                fetched => fetched?,
            };
        }
        Ok((pristine, kit, missing, rev))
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
        // Listed next to the code of the commit that they come from. For a ticket that has the
        // change already. Tests in Go are read from their source, which does not take the code:
        // next to the one without the change, a go.mod with a module that does not exist keeps
        // no test from being listed, and fails the runs instead.
        let beside = match tests.framework() {
            Framework::GoTest if request.role.is_for_ticket() => &request.base,
            _ => source,
        };
        let plain = pristine.dir.path().join("listing");
        git.export_commit(url, beside, &plain).await?;
        let (tree, archive, contents) = blocking({
            let (tests, subject, plain) = (tests.clone(), pristine.subject(), plain.clone());
            move || {
                tests.replace(&subject, &staged)?;
                tests.replace(&plain, &staged)?;
                let contents = Contents::of(&tests, &staged)?;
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
            _ => pristine.provider(),
        };
        // Only where a consumer's change is what is being judged.
        let judged = matches!(request.phase, Phase::Green | Phase::Regression);
        let settings = suite::settings(&realm.go);
        let list = |asks| {
            let places = (plain.as_path(), fixture.as_deref());
            self.list(places, &tests, &settings, asks, until)
        };
        let listing = list(judged && fixture.is_some()).await;
        let mut listing = listing.map_err(|e| match e {
            AdapterError::Lacking { lack, .. } if lack.is_nowhere() => refused(format!(
                "no test can be run: {lack} Realm {:?} names it without the change too, so its \
                 owner has to publish it, or name another.",
                request.realm
            )),
            other => other.into(),
        })?;
        // The tests for a ticket can use what the change is to add. So they are run, and those
        // that do not compile without it have failed.
        let can_be_broken = request.phase == Phase::Control && !request.role.is_for_ticket();
        listing.broken.take_if(|_| !can_be_broken);
        if let (Some(broken), Some(_)) = (&mut listing.broken, &fixture) {
            // Only now, as it takes long, it matters whether that is the provider's fault.
            match list(true).await {
                Ok(again) => broken.alone = again.broken.and_then(|b| b.alone),
                Err(e) => tracing::info!("nobody knows whether it builds with its own go.mod: {e}"),
            }
        }
        let declared = listing.tests;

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
            suite: Suite {
                tests,
                settings,
                files: Files::Own(Arc::new(contents)),
                declared: declared.into_iter().collect(),
                alone: listing.alone,
            },
            tree,
            source_commit: Some(source.to_string()),
            minted: Some(kit),
            broken: listing.broken,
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
        realm: &Realm,
        pristine: &Pristine,
    ) -> Result<(Kit, u64), Trouble> {
        let template = TestKit::template_in(&self.config.space).digest(digest.clone());
        let found = scan_pages(&*self.space, &template, PAGE).await?;
        let mut trouble = None;
        for kit in &found.items {
            match self.unpack(request, kit, realm, pristine).await {
                Ok((kit, seen)) => return Ok((kit, found.rev.max(seen))),
                Err(e) => trouble = trouble.or(Some(e)),
            }
        }
        let malformed = found.malformed.into_iter().next().map(|m| m.error.into());
        Err(trouble
            .or(malformed)
            .unwrap_or_else(|| refused(format!("kit {digest} is not published"))))
    }

    /// Checks a kit and puts it in place of the tests of the subject, which is of `realm`.
    async fn unpack(
        &self,
        request: &VerifyRequest,
        kit: &Typed<TestKit>,
        realm: &Realm,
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
        let tree = blocking(move || {
            unpack_archive(&archive, &staged)?;
            Ok::<_, Trouble>(tree_digest(&staged)?)
        })
        .await?;
        if tree != manifest.tree_digest {
            return Err(refused(format!(
                "the archive of kit {digest} has tree digest {tree}, its manifest says {}",
                manifest.tree_digest
            )));
        }
        let files = blocking({
            let (tests, subject) = (tests.clone(), pristine.subject());
            move || Ok::<_, Trouble>(tests.put_kit(&subject, staging.path())?)
        })
        .await?;
        let kit = Kit {
            reference: KitRef {
                manifest_digest: digest.clone(),
                role: manifest.role.clone(),
                oracle: manifest.oracle,
                author: kit.author.clone(),
            },
            suite: Suite {
                tests,
                settings: suite::settings(&realm.go),
                files: Files::Kit(Arc::new(files)),
                declared: manifest.declared_tests.iter().cloned().collect(),
                alone: None,
            },
            tree,
            source_commit: None,
            minted: None,
            broken: None,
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
                declared: count(
                    kit.suite.declared.len()
                        + usize::from(tally.own_go_mod)
                        + usize::from(tally.first_package)
                        + usize::from(tally.uses_gone),
                ),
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
    /// Whether there was a test besides the declared ones, see [`Run::own_go_mod`] and
    /// [`Run::first_package`].
    own_go_mod: bool,
    first_package: bool,
    /// Whether the reason for others is listed as one more, see [`Run::uses_gone`].
    uses_gone: bool,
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
        let uses_gone = runs.iter().any(|r| r.uses_gone.is_some());
        if uses_gone {
            failed.insert(TestExecution::TESTS_USE_WHAT_IS_GONE.into());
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
            own_go_mod: runs.iter().any(|r| r.own_go_mod),
            first_package: runs.iter().any(|r| r.first_package),
            uses_gone,
        }
    }
}

fn in_words(time: Duration) -> String {
    match time.as_secs() {
        s if s < 120 => format!("{s} s"),
        s => format!("{} min", s / 60),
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
        for remark in &run.remarks {
            log.extend_from_slice(remark.as_bytes());
            log.push(b'\n');
        }
    }
    log
}
