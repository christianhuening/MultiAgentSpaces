//! A seeded demo world over an in-memory kernel, with the merge actor played by hand.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mas_core::{Space, Step, Timestamp};
use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld, CONTRACT, PROVIDER};
use mas_kernel::{Clock, Handle, Kernel, Location, SystemClock};
use mas_runner::{Outcome, Processed, Runner, RunnerConfig};
use mas_trust::{
    sign_statement, Audience, Digest, DsseEnvelope, FixtureRun, Lineage, OnOff, Phase, Statement,
    TaskRole, TestExecution, TestResult, TrustPolicy, VerifiedStatement,
};
use mas_vocab::kinds::{Evidence, GoSettings, MergeRecord, Realm, TestKit, VerifyRequest};
use mas_vocab::{
    obligation_key, out_kind, scan_kind, CommitId, Framework, Git, Kind, KitSelector, RepoDir,
    RepoUrl, StepExt, Typed, DEFAULT_SPACE,
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tracing::level_filters::LevelFilter;

pub struct Setup {
    pub dir: TempDir,
    pub world: DemoWorld,
    pub kernel: Kernel,
    /// The realms that have moved to another repository, with its first commit.
    moved: BTreeMap<String, (Realm, CommitId)>,
}

/// Whether tests that need Go are to be left out, which has to be asked for. Fails if there is
/// none otherwise.
pub fn without_go() -> bool {
    if std::env::var_os("MAS_TEST_WITHOUT_GO").is_some() {
        eprintln!("left out: MAS_TEST_WITHOUT_GO is set");
        return true;
    }
    let found = Command::new("go").arg("version").output();
    assert!(
        found.is_ok_and(|o| o.status.success()),
        "there is no go command. These tests need Go; set MAS_TEST_WITHOUT_GO to leave them out"
    );
    false
}

/// What is logged for whoever runs a runner without asking for more than warnings.
#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    /// Takes what this thread logs from now on.
    pub fn catch(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(LevelFilter::WARN)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    pub fn said(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Log {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(text);
        Ok(text.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes files given in one text, each after a line `-- its/path --`.
pub fn write(root: &Path, files: &str) {
    let mut open: Option<std::fs::File> = None;
    for line in files.lines() {
        let name = line.strip_prefix("-- ").and_then(|l| l.strip_suffix(" --"));
        if let Some(name) = name {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            open = Some(std::fs::File::create(path).unwrap());
        } else if let Some(open) = &mut open {
            writeln!(open, "{line}").unwrap();
        }
    }
}

/// A test that listens on a socket in its own directory, and says which that is in a file. The
/// system allows a path of 107 characters.
pub const SERVES: &str = r#"
-- serves/a_test.go --
package serves

import (
	"net"
	"os"
	"path/filepath"
	"testing"
)

func TestServesOnASocket(t *testing.T) {
	path := filepath.Join(t.TempDir(), "server.sock")
	os.WriteFile(os.Getenv("SEEN_IN"), []byte(path), 0o600)
	l, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	l.Close()
}
"#;

/// Holds the path that the test in [`SERVES`] had for its socket against that of `go test` alone,
/// and sees that nothing is left of it.
pub fn served_in(file: &Path) {
    let path = std::fs::read_to_string(file).unwrap();
    let (dir, _) = path.split_once("/TestServesOnASocket").unwrap();
    let usual = std::env::temp_dir().as_os_str().len();
    assert!(dir.len() <= usual + 40, "{path}");
    assert!(!Path::new(dir).exists(), "{path}");
}

/// Evidence as a merge actor sees it: read from the space and verified.
pub struct Seen {
    pub tuple: Typed<Evidence>,
    pub verified: VerifiedStatement,
}

impl Seen {
    pub fn run(&self) -> &TestExecution {
        self.verified.get().unwrap()
    }
    pub fn result(&self) -> TestResult {
        self.run().result
    }
}

impl Setup {
    pub async fn new() -> Self {
        Self::with_clock(Arc::new(SystemClock::new())).await
    }

    pub async fn with_clock(clock: Arc<dyn Clock>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let world = DemoWorld::create(
            &repo_fixtures_dir(),
            &dir.path().join("world"),
            DemoOptions::default(),
        )
        .await
        .unwrap();
        std::fs::create_dir(dir.path().join("work")).unwrap();
        let config = world.kernel_config();
        let kernel = Kernel::open_with_clock(&Location::Memory, config, clock).unwrap();
        world.seed(|p| kernel.handle(p)).await.unwrap();
        Setup {
            dir,
            world,
            kernel,
            moved: BTreeMap::new(),
        }
    }

    /// Has the owner of a realm declare that it is a repository with a Go module in `dir`,
    /// made of `files` as [`write`] takes them.
    pub async fn move_to_go(&mut self, realm: &str, owner: &str, dir: &str, files: &str) {
        let source = tempfile::tempdir().unwrap();
        write(source.path(), files);
        let bare = self.dir.path().join(format!("{realm}-go.git"));
        let old = self.world.realm(realm).unwrap().tuple.clone();
        let git = Git::new();
        let head = git.init_bare_from_dir(source.path(), &bare, &old.branch);
        let head = head.await.unwrap();
        let new = Realm {
            repo_url: RepoUrl::new(bare.to_str().unwrap()).unwrap(),
            framework: Framework::GoTest.to_string(),
            test_dir: RepoDir::new(dir).unwrap(),
            ..old
        };
        self.declare(owner, &new).await;
        self.moved.insert(realm.into(), (new, head));
    }

    /// Has the owner of a realm that has moved to Go say how it is built.
    pub async fn build_with(&mut self, realm: &str, owner: &str, go: GoSettings) {
        let (new, head) = self.moved.remove(realm).unwrap();
        let new = Realm { go, ..new };
        self.declare(owner, &new).await;
        self.moved.insert(realm.into(), (new, head));
    }

    /// Adds to the repository of a realm that has moved what no patch can: symbolic links, each
    /// with what it leads to, and submodules.
    pub fn add_links(&mut self, realm: &str, links: &[(&str, &str)], submodules: &[&str]) {
        let (new, head) = self.moved.get_mut(realm).unwrap();
        let work = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let who = ["-c", "user.name=t", "-c", "user.email=t@localhost"];
            let out = Command::new("git")
                .current_dir(work.path())
                .args(who)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["clone", "-q", new.repo_url.as_str(), "."]);
        for (link, target) in links {
            let link = work.path().join(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        git(&["add", "-A"]);
        for dir in submodules {
            let entry = format!("160000,{},{dir}", "1".repeat(40));
            git(&["update-index", "--add", "--cacheinfo", &entry]);
        }
        git(&["commit", "-qm", "links"]);
        git(&["push", "-q", "origin", "HEAD"]);
        *head = CommitId::new(git(&["rev-parse", "HEAD"])).unwrap();
    }

    async fn declare(&self, owner: &str, new: &Realm) {
        let owner = self.handle(&names::owner(owner));
        let declared = Realm::template_in(DEFAULT_SPACE).realm(&new.realm);
        let declared = scan_kind(&owner, &declared, 10).await.unwrap().items;
        let step = Step::new().replace(&declared[0], new).unwrap();
        let done = owner.step(&step, Duration::ZERO).await.unwrap();
        assert!(done.is_some());
    }

    pub fn handle(&self, name: &str) -> Handle {
        self.kernel.handle(name).unwrap()
    }

    pub fn config(&self) -> RunnerConfig {
        RunnerConfig {
            claim_wait: Duration::from_millis(50),
            run_timeout: Duration::from_secs(20),
            retry_base: Duration::from_millis(300),
            work_dir: self.dir.path().join("work"),
            ..RunnerConfig::new(self.world.space_id())
        }
    }

    pub fn runner(&self) -> Runner {
        self.runner_with(Arc::new(self.handle(names::RUNNER)), self.config())
    }

    pub fn runner_with(&self, space: Arc<dyn Space>, config: RunnerConfig) -> Runner {
        Runner::new(
            space,
            self.world.blobs().clone(),
            self.world.key(names::RUNNER).unwrap().clone(),
            self.world.verifier().clone(),
            config,
        )
        .unwrap()
    }

    pub fn head(&self, realm: &str) -> CommitId {
        match self.moved.get(realm) {
            Some((_, head)) => head.clone(),
            None => self.world.realm(realm).unwrap().head.clone(),
        }
    }

    fn url(&self, realm: &str) -> &RepoUrl {
        match self.moved.get(realm) {
            Some((moved, _)) => &moved.repo_url,
            None => &self.world.realm(realm).unwrap().tuple.repo_url,
        }
    }

    /// Commits what `edit` does to a workspace, as a merge actor would, without moving the
    /// branch.
    pub async fn commit(&self, realm: &str, base: &CommitId, edit: impl FnOnce(&Path)) -> CommitId {
        let url = self.url(realm);
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let git = Git::new();
        git.clone_at(url, base, &ws).await.unwrap();
        edit(&ws);
        let diff = git.diff_workspace(&ws, base).await.unwrap().diff;
        let at = Timestamp(1_700_000_000_000);
        let candidate = git
            .build_candidate(url, realm, base, &diff, at)
            .await
            .unwrap();
        git.publish(&candidate).await.unwrap();
        candidate.commit
    }

    pub async fn agent(&self, realm: &str, base: &CommitId, program: &Path) -> CommitId {
        self.commit(realm, base, |ws| {
            assert!(Command::new(program)
                .current_dir(ws)
                .status()
                .unwrap()
                .success());
        })
        .await
    }

    pub async fn expanded(&self) -> CommitId {
        let base = self.head(PROVIDER);
        self.agent(PROVIDER, &base, &self.world.agents().expand)
            .await
    }

    pub async fn contracted(&self) -> CommitId {
        let base = self.expanded().await;
        self.agent(PROVIDER, &base, &self.world.agents().contract)
            .await
    }

    /// The provider with this `prov.py`.
    pub async fn provider(&self, base: &CommitId, prov: &str) -> CommitId {
        self.commit(PROVIDER, base, |ws| {
            std::fs::write(ws.join("prov.py"), prov).unwrap();
        })
        .await
    }

    /// Records that the provider's merge actor merged its expand patch.
    pub async fn merge_expand(&self, candidate: &CommitId) {
        let name = names::merge_actor(PROVIDER);
        let record = self.expand_record(&name, candidate);
        let merge = self.handle(&name);
        out_kind(&merge, DEFAULT_SPACE, &record).await.unwrap();
    }

    /// A merge record of the provider's expand patch, signed by `signer`.
    pub fn expand_record(&self, signer: &str, candidate: &CommitId) -> MergeRecord {
        self.expand_record_for(self.world.space_id(), signer, candidate)
    }

    /// The same as `signer` would sign it in the space `space_id`.
    pub fn expand_record_for(
        &self,
        space_id: &str,
        signer: &str,
        candidate: &CommitId,
    ) -> MergeRecord {
        let base = self.head(PROVIDER);
        let statement = Statement::new(mas_trust::MergeRecord {
            audience: Audience::new(space_id),
            realm: PROVIDER.into(),
            base: base.to_string(),
            candidate: candidate.to_string(),
            observed_ref: "refs/heads/main".into(),
            role: TaskRole::Expand,
            lineage: Lineage {
                contract: CONTRACT.into(),
                target: self.world.d1().into(),
            },
        });
        let key = self.world.key(signer).unwrap();
        MergeRecord {
            realm: PROVIDER.into(),
            contract: CONTRACT.into(),
            target: self.world.d1().into(),
            base,
            candidate: candidate.clone(),
            role: TaskRole::Expand,
            envelope: sign_statement(&statement.unwrap(), key).unwrap(),
            patch: 1,
            task: "a/expand".into(),
        }
    }

    /// The next version of the trust policy, signed by the root.
    pub fn trust_policy(&self, edit: impl FnOnce(&mut TrustPolicy)) -> DsseEnvelope {
        let mut policy = self.world.verifier().trust_policy().clone();
        policy.version += 1;
        edit(&mut policy);
        let root = self.world.key(names::ROOT).unwrap();
        sign_statement(&Statement::new(policy).unwrap(), root).unwrap()
    }

    /// A commit of realm b with these files in `tests/` instead of its own, and its tests
    /// taken from there.
    pub async fn with_tests(&self, files: &[(&str, &str)]) -> VerifyRequest {
        let base = self.head("b");
        let commit = self
            .commit("b", &base, |ws| {
                std::fs::remove_dir_all(ws.join("tests")).unwrap();
                std::fs::create_dir(ws.join("tests")).unwrap();
                for (name, content) in files {
                    std::fs::write(ws.join(name), content).unwrap();
                }
            })
            .await;
        VerifyRequest {
            tests_from: commit.clone(),
            fixture: None,
            ..self.request("b", &commit, Phase::Regression, None)
        }
    }

    /// A request about a consumer with its own tests from its first commit.
    pub fn request(
        &self,
        realm: &str,
        subject: &CommitId,
        phase: Phase,
        fixture: Option<(&CommitId, OnOff)>,
    ) -> VerifyRequest {
        let base = self.head(realm);
        VerifyRequest {
            realm: realm.into(),
            subject: subject.clone(),
            phase,
            kit: KitSelector::PreExisting,
            tests_from: base.clone(),
            base,
            fixture: fixture.map(|(commit, old_path)| FixtureRun {
                realm: PROVIDER.into(),
                commit: commit.to_string(),
                old_path,
            }),
            contract: CONTRACT.into(),
            target: self.world.d1().into(),
            role: TaskRole::Adapt,
            obligation: Some(obligation_key(CONTRACT, realm)),
            runs: 1,
            policy: Some(
                self.world
                    .realm(realm)
                    .unwrap()
                    .signed_policy
                    .digest
                    .clone(),
            ),
        }
    }

    /// A request to run a provider kit against a commit of the provider.
    pub fn kit_request(
        &self,
        kit: &Digest,
        subject: &CommitId,
        old_path: Option<OnOff>,
    ) -> VerifyRequest {
        VerifyRequest {
            kit: KitSelector::Manifest(kit.clone()),
            role: TaskRole::Expand,
            obligation: None,
            ..self.request(
                PROVIDER,
                subject,
                Phase::Green,
                old_path.map(|o| (subject, o)),
            )
        }
    }

    /// Outs a request and returns the id of its tuple.
    pub async fn ask(&self, request: &VerifyRequest) -> u64 {
        let merge = self.handle(&names::merge_actor(&request.realm));
        let out = out_kind(&merge, DEFAULT_SPACE, request).await.unwrap();
        assert!(out.created);
        out.tuple.id()
    }

    /// Has a request carried out and returns the evidence.
    pub async fn verify(&self, request: &VerifyRequest) -> Seen {
        self.verify_with(&self.runner(), request).await
    }

    pub async fn verify_with(&self, runner: &Runner, request: &VerifyRequest) -> Seen {
        let id = self.ask(request).await;
        let done = runner.run_once(&CancellationToken::new()).await.unwrap();
        let Some(Processed {
            request: processed,
            outcome: Outcome::Evidence { result, statement },
        }) = done
        else {
            panic!("no evidence: {done:?}");
        };
        assert_eq!(processed, id);
        assert!(self.requests().await.is_empty(), "the request is consumed");
        let merge = self.handle(names::FLOW);
        let template = request.evidence(DEFAULT_SPACE).unwrap();
        let mut found = scan_kind(&merge, &template, 10).await.unwrap().items;
        assert_eq!(found.len(), 1);
        let tuple = found.remove(0);
        assert_eq!((tuple.result, &tuple.statement), (result, &statement));
        let verified = tuple.verify(self.world.verifier()).unwrap();
        // Nothing of the checkouts is left behind. A runner keeps its adapter for Go.
        let left = std::fs::read_dir(self.dir.path().join("work")).unwrap();
        let left = left.map(|e| e.unwrap().file_name().into_string().unwrap());
        let left: Vec<_> = left.filter(|n| !n.starts_with("mas-go-adapter-")).collect();
        assert_eq!(left, [""; 0]);
        Seen { tuple, verified }
    }

    pub async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let flow = self.handle(names::FLOW);
        let found = scan_kind(&flow, &T::template(), 100).await.unwrap();
        assert!(found.malformed.is_empty());
        found.items
    }

    pub async fn requests(&self) -> Vec<Typed<VerifyRequest>> {
        self.all().await
    }

    /// The runner has published nothing.
    pub async fn assert_nothing_signed(&self) {
        assert!(self.all::<Evidence>().await.is_empty());
        for kit in self.all::<TestKit>().await {
            assert_ne!(kit.envelope.author, names::RUNNER);
        }
    }

    pub async fn log(&self, seen: &Seen) -> String {
        use mas_vocab::BlobStore;
        let log = self.world.blobs().get(&seen.tuple.log).await.unwrap();
        String::from_utf8(log).unwrap()
    }
}
