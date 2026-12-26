//! Git operations over the system git binary (section 11.3).
//!
//! Every call runs git without a shell, without the user's and the system's configuration
//! and with an environment of its own. The repository is always named, so git never searches
//! the surroundings for one whose settings it would obey. What reaches a command line is a
//! validated type ([`RepoUrl`], [`CommitId`], [`BranchName`], [`RelPath`]), never a raw
//! string, so nothing from a tuple can be taken for an option.
//!
//! Attributes in a repository (`export-ignore`, `text`, `eol`, `ident`, filters) have no
//! effect: exports and candidates bypass them, and where git copies between files and
//! objects by itself they are overridden. Contents are the same bytes everywhere.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use mas_core::Timestamp;
use mas_trust::{Digest, TaskRole};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::ident::check_name;
use crate::links::{join, Missing, Node, Nodes, MAX_TARGET};
use crate::test_files::{Found, NotFound};
use crate::tree::{prepare_empty_dir, write_new, TreeError};
use crate::{BranchName, CommitId, RelPath, RepoDir, RepoUrl, TestFiles};

/// Candidates are published as `refs/mas/candidates/<commit>`.
pub const CANDIDATE_REF_PREFIX: &str = "refs/mas/candidates/";

/// Date of the first commit made by [`Git::init_bare_from_dir`].
const INIT_DATE: &str = "@946684800 +0000";

/// Overrides, as `info/attributes` of the repository in use, every attribute that converts
/// contents or shapes a diff.
const RAW_CONTENT: &str = "* -text -eol -ident -filter -working-tree-encoding !diff\n";

/// What tree digests ignore as well. A directory may be called `*.pyc`; only files of that
/// name are bytecode.
const BYTECODE: &str = "__pycache__/\n*.pyc\n!*.pyc/\n";

/// Why a git operation failed.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// git could not be run, or files could not be read or written.
    #[error("{what}: {source}")]
    Io {
        /// What was being done.
        what: String,
        /// The cause.
        source: io::Error,
    },
    /// git failed for a reason not covered below; often the repository cannot be reached.
    #[error("git {command} failed: {stderr}")]
    Command {
        /// The subcommand.
        command: String,
        /// The end of git's error output.
        stderr: String,
    },
    /// The repository has no such commit.
    #[error("commit {0} not found")]
    CommitNotFound(CommitId),
    /// The commit has no such directory.
    #[error("commit {commit} has no directory {path}")]
    DirNotFound {
        /// The commit.
        commit: CommitId,
        /// The directory.
        path: RepoDir,
    },
    /// There is something v0.1 does not handle: an unusable path, or a patch that does more to a
    /// symbolic link or a submodule than to leave it alone or, if it is a link, to delete it.
    #[error("{path:?} is not supported: {why}")]
    Unsupported {
        /// The entry.
        path: String,
        /// What is wrong with it.
        why: &'static str,
    },
    /// The diff does not apply to its base.
    #[error("the diff does not apply: {0}")]
    DoesNotApply(String),
    /// The diff changes nothing.
    #[error("the diff changes nothing")]
    EmptyDiff,
    /// The branch is not at the commit it was expected at. Nothing was changed.
    #[error("branch {branch} is at {}, expected {expected}", .actual.as_ref().map_or("no commit", |c| c.as_str()))]
    BranchMoved {
        /// The branch.
        branch: BranchName,
        /// Where it should have been.
        expected: CommitId,
        /// Where it is; `None` if it does not exist.
        actual: Option<CommitId>,
    },
    /// An argument makes no sense.
    #[error("{0}")]
    Invalid(String),
}

/// Of writing a checkout.
impl From<TreeError> for GitError {
    fn from(e: TreeError) -> Self {
        match e {
            TreeError::Io { path, source } => GitError::Io { what: path, source },
            other => GitError::Invalid(other.to_string()),
        }
    }
}

fn io_error(what: impl Into<String>) -> impl FnOnce(io::Error) -> GitError {
    let what = what.into();
    move |source| GitError::Io { what, source }
}

/// The changes of a workspace relative to a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceDiff {
    /// Output of `git diff --binary <base>`, untracked files included. Empty if nothing
    /// changed.
    pub diff: Vec<u8>,
    /// Every path added, changed or deleted, both sides of a rename included.
    pub touched: Vec<String>,
    /// Those of them that the commit has: all but the new ones.
    pub existing: Vec<String>,
}

/// A candidate commit that exists only locally until [`Git::publish`]ed.
#[derive(Debug)]
pub struct Candidate {
    /// The commit id.
    pub commit: CommitId,
    /// Every path added, changed or deleted, computed from the trees and not from anything
    /// the patch author claims. Hold these against `forbid_paths`.
    pub touched: Vec<String>,
    /// Those of them that the base has: all but the new ones.
    pub existing: Vec<String>,
    url: RepoUrl,
    repo: Scratch,
    /// The base and the candidate.
    before: Nodes<Blob>,
    after: Nodes<Blob>,
}

/// The work for a ticket that a commit has, for its message. The message has no text of the
/// ticket or of an agent: where the branch is hosted, that could close other tickets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TicketWork<'a> {
    /// Id of the ticket.
    pub ticket: &'a str,
    /// The job.
    pub job: &'a str,
    /// `test` or `code`; nothing is committed for other roles.
    pub role: TaskRole,
}

impl TicketWork<'_> {
    /// First line of the commit's message.
    fn title(&self) -> Result<String, GitError> {
        let what = match self.role {
            TaskRole::Test => "tests",
            TaskRole::Code => "code",
            other => return Err(GitError::Invalid(format!("no commit for role {other:?}"))),
        };
        for name in [self.ticket, self.job] {
            check_name(name).map_err(|why| GitError::Invalid(format!("name {name:?}: {why}")))?;
        }
        Ok(format!("{} job {}: {what}", self.ticket, self.job))
    }
}

/// A test that a patch changes without touching the test's own path. See
/// [`Candidate::tests_behind_links`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestBehindLink {
    /// The path of the test, which is a symbolic link or below one.
    pub test: String,
    /// What the link leads to, by its path in the repository: before the patch, or with it if there
    /// was nothing before.
    pub file: String,
}

impl Candidate {
    /// The tests that this changes, adds or takes away although their own paths are not among
    /// [`Self::touched`]: a symbolic link leads to them. Hold [`TestBehindLink::test`] against
    /// `forbid_paths` as well. The runs are with the tests of the base, so they do not show that
    /// the branch would have others.
    ///
    /// Only code counts: in Go `*_test.go` files that are compiled, in Python `*.py` files. What
    /// tests merely read, such as `testdata/crds` that leads to `config/crds`, a patch may have to
    /// change, but it may not take away a link that is itself called testdata.
    ///
    /// Fails if nobody could have the tests of this, while those of the base can be had.
    pub fn tests_behind_links(&self, tests: &TestFiles) -> Result<Vec<TestBehindLink>, GitError> {
        let find = |nodes| tests.find(nodes, |blob: &Blob| blob.bytes);
        // Without those of the base, there will be no runs.
        let Ok(before) = find(&self.before) else {
            return Ok(Vec::new());
        };
        let after = match find(&self.after) {
            Ok(after) => after,
            Err(NotFound::NoDirectory) => Vec::new(),
            Err(NotFound::Refused { path, why }) => {
                return Err(GitError::Unsupported { path, why })
            }
        };
        let dir = tests.dir().below_root().unwrap_or_default();
        let lost_links: Vec<String> = self
            .before
            .below(dir)
            .filter(|(path, node)| {
                let was_link = matches!(node, Node::Link(_));
                let is_link = matches!(self.after.get(&join(dir, path)), Some(Node::Link(_)));
                was_link && !is_link && tests.is_linked_testdata(path)
            })
            .map(|(path, _)| format!("{path}/"))
            .collect();
        let by_path = |found: Vec<Found<'_, Blob>>| -> BTreeMap<String, (String, String)> {
            let counts = |path: &str| {
                tests.is_source(path) || lost_links.iter().any(|link| path.starts_with(link))
            };
            let found = found.into_iter();
            found
                .filter(|test| test.is_linked && counts(&test.path))
                .map(|test| (test.path, (test.real, test.file.oid.clone())))
                .collect()
        };
        let (before, after) = (by_path(before), by_path(after));
        let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        let changed = paths.into_iter().filter_map(|path| {
            let (old, new) = (before.get(path), after.get(path));
            let is_same = old.map(|(_, oid)| oid) == new.map(|(_, oid)| oid);
            let (file, _) = old.or(new).filter(|_| !is_same)?;
            Some(TestBehindLink {
                test: join(dir, path),
                file: file.clone(),
            })
        });
        Ok(changed.collect())
    }
}

/// Outcome of a successful [`Git::advance_branch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    /// The branch was moved.
    Moved,
    /// The branch was at the new commit already, for example from an attempt whose answer
    /// was lost.
    AlreadyThere,
}

/// Subcommands that talk to a remote.
const REMOTE: [&str; 3] = ["fetch", "ls-remote", "push"];

/// What the transports need from the environment; see [`Git`].
const TRANSPORT_ENV: [&str; 9] = [
    "SSH_AUTH_SOCK",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// Actors run unattended, so ssh fails where it would ask for a passphrase, a password or
/// whether to trust an unknown host, and does not wait long for a host that does not answer.
const SSH: &str = "ssh -o BatchMode=yes -o ConnectTimeout=15";

/// Runs git. Dropping a future returned by one of the methods kills the git process.
///
/// # Environment
///
/// git inherits nothing but `PATH`: not the tokens the hosting process may hold, no `GIT_*`
/// variable and no `HOME`. Commands that talk to a remote also get, if set,
///
/// * for ssh URLs `SSH_AUTH_SOCK`, the socket of the user's agent;
/// * for https URLs the proxy variables `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY`, in upper
///   or lower case, and `SSL_CERT_FILE` and `SSL_CERT_DIR`.
///
/// Without `HOME`, ssh and git's HTTP client still find the home directory of the user the
/// process runs as in the password database. So keys, `known_hosts` and `config` in
/// `~/.ssh` work, and so does `~/.netrc`. These are the ways to give git access to a remote;
/// credential helpers, being configuration, are not, and neither git nor ssh ever asks for
/// anything: a key needs an agent or no passphrase, and the host has to be in `known_hosts`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Git;

/// A temporary bare repository with an index and an exclude file beside it.
#[derive(Debug)]
struct Scratch {
    dir: TempDir,
}

impl Scratch {
    fn git_dir(&self) -> PathBuf {
        self.dir.path().join("repo.git")
    }
    fn index(&self) -> PathBuf {
        self.dir.path().join("index")
    }
    /// Keeps bytecode, which tree digests ignore, out of `git add`.
    fn exclude(&self) -> PathBuf {
        self.dir.path().join("exclude")
    }
    fn command(&self, subcommand: &'static str) -> Call {
        self.command_on(subcommand, &self.git_dir())
    }
    fn command_on(&self, subcommand: &'static str, git_dir: &Path) -> Call {
        Call::new(subcommand, git_dir, self.dir.path())
            .config("core.excludesFile", self.exclude())
            .env("GIT_INDEX_FILE", self.index())
    }
}

/// One git invocation.
struct Call {
    subcommand: &'static str,
    configs: Vec<OsString>,
    args: Vec<OsString>,
    envs: Vec<(&'static str, OsString)>,
    cwd: PathBuf,
    stdin: Vec<u8>,
}

impl Call {
    /// The repository is mandatory even for subcommands that can do without: left to
    /// itself, git looks for one from the working directory upwards and applies its
    /// configuration, which can redirect URLs and name programs to run.
    fn new(subcommand: &'static str, git_dir: &Path, cwd: &Path) -> Self {
        let call = Call {
            subcommand,
            configs: Vec::new(),
            args: Vec::new(),
            envs: vec![("GIT_DIR", git_dir.into())],
            cwd: cwd.to_owned(),
            stdin: Vec::new(),
        };
        // The first two have defaults outside the configuration files; hooks and the file
        // monitor would run code.
        call.config("core.attributesFile", "/dev/null")
            .config("core.excludesFile", "/dev/null")
            .config("core.hooksPath", "/dev/null")
            .config("core.fsmonitor", "false")
            .config("gc.auto", "0")
            .config("maintenance.auto", "false")
            .config("protocol.version", "2")
    }
    fn config(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        let mut setting = OsString::from(key);
        setting.push("=");
        setting.push(value);
        self.configs.push(setting);
        self
    }
    fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }
    fn args<S: AsRef<OsStr>>(mut self, args: impl IntoIterator<Item = S>) -> Self {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }
    fn env(mut self, key: &'static str, value: impl AsRef<OsStr>) -> Self {
        self.envs.push((key, value.as_ref().to_owned()));
        self
    }
    fn cwd(mut self, dir: &Path) -> Self {
        self.cwd = dir.to_owned();
        self
    }
    fn stdin(mut self, bytes: &[u8]) -> Self {
        self.stdin = bytes.to_vec();
        self
    }

    fn command(&self) -> Command {
        let mut c = Command::new("git");
        c.env_clear();
        let transport = TRANSPORT_ENV.iter();
        let transport = transport.filter(|_| REMOTE.contains(&self.subcommand));
        for name in transport.chain(&["PATH"]) {
            if let Some(value) = std::env::var_os(name) {
                c.env(name, value);
            }
        }
        c.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "file:https:ssh")
            .env("GIT_SSH_COMMAND", SSH)
            .env("LC_ALL", "C");
        for setting in &self.configs {
            c.arg("-c").arg(setting);
        }
        c.arg(self.subcommand).args(&self.args);
        c.envs(self.envs.iter().map(|(k, v)| (k, v)));
        c.current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        c
    }

    /// Runs git to the end, whatever its exit status.
    async fn output(self) -> Result<Output, GitError> {
        let what = format!("running git {}", self.subcommand);
        let mut child = self.command().spawn().map_err(io_error(&what))?;
        let stdin = child.stdin.take();
        let feed = async {
            if let Some(mut pipe) = stdin {
                // If git stops reading early, its exit status says why.
                let _ = pipe.write_all(&self.stdin).await;
                let _ = pipe.shutdown().await;
            }
        };
        let (output, ()) = tokio::join!(child.wait_with_output(), feed);
        output.map_err(io_error(&what))
    }

    /// Runs git to the end. The inner error is git's own failure.
    async fn try_run(self) -> Result<Result<Vec<u8>, String>, GitError> {
        let output = self.output().await?;
        if output.status.success() {
            return Ok(Ok(output.stdout));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let skip = stderr.chars().count().saturating_sub(2000);
        let tail: String = stderr.trim_end().chars().skip(skip).collect();
        Ok(Err(if tail.is_empty() {
            output.status.to_string()
        } else {
            tail
        }))
    }

    async fn run(self) -> Result<Vec<u8>, GitError> {
        let command = self.subcommand.to_owned();
        self.try_run()
            .await?
            .map_err(|stderr| GitError::Command { command, stderr })
    }

    /// Runs git and reads one object id from its output.
    async fn run_id(self) -> Result<String, GitError> {
        let command = self.subcommand;
        let out = self.run().await?;
        String::from_utf8(out)
            .map(|s| s.trim_end().to_owned())
            .map_err(|_| unexpected(command))
    }
}

fn unexpected(command: &str) -> GitError {
    GitError::Command {
        command: command.to_owned(),
        stderr: "unexpected output".into(),
    }
}

fn commit_id(command: &'static str, s: String) -> Result<CommitId, GitError> {
    CommitId::new(s).map_err(|_| unexpected(command))
}

/// A file of a commit.
#[derive(Debug)]
struct Blob {
    oid: String,
    bytes: u64,
    executable: bool,
}

const LINK: &str = "120000";
const SUBMODULE: &str = "160000";
/// The mode of what is not there.
const NOTHING: &str = "000000";

fn unsupported(path: &str, why: &'static str) -> GitError {
    GitError::Unsupported {
        path: path.to_owned(),
        why,
    }
}

/// Refuses what a patch must not do to links and submodules: those that a checkout has were all
/// there when the owner of the repository looked.
fn check_modes(path: &str, old: &str, new: &str) -> Result<(), GitError> {
    match (old, new) {
        (_, LINK) => Err(unsupported(
            path,
            "a patch cannot add or change a symbolic link",
        )),
        (_, SUBMODULE) => Err(unsupported(
            path,
            "a patch cannot add or change a submodule",
        )),
        (SUBMODULE, _) => Err(unsupported(path, "a patch cannot take away a submodule")),
        _ => Ok(()),
    }
}

/// Whether there is nothing at `path` in a workspace, nor anything but directories on the way there.
fn is_gone(workspace: &Path, path: &str) -> bool {
    let mut at = workspace.to_owned();
    for name in path.split('/') {
        at.push(name);
        match fs::symlink_metadata(&at) {
            Ok(there) if there.is_dir() => {}
            Ok(_) => return false,
            Err(e) => return e.kind() == io::ErrorKind::NotFound,
        }
    }
    false
}

/// Refuses a patch that leaves a link without what it leads to. Its tests would not show it: they
/// have what the link has led to before.
fn check_links(before: &Nodes<Blob>, after: &Nodes<Blob>) -> Result<(), GitError> {
    const WHY: &str =
        "it is a symbolic link, and the patch takes away what it leads to; the patch \
                       has to leave that, or delete the link as well";
    match before.cut_off_in(after) {
        None => Ok(()),
        Some(link) => Err(unsupported(link, WHY)),
    }
}

fn check_path(raw: &[u8]) -> Result<String, GitError> {
    let bad = |why| GitError::Unsupported {
        path: String::from_utf8_lossy(raw).into_owned(),
        why,
    };
    let path = std::str::from_utf8(raw).map_err(|_| bad("the path is not UTF-8"))?;
    RelPath::new(path).map_err(|e| bad(e.why))?;
    Ok(path.to_owned())
}

/// Reads `--raw -z` output: the touched paths, and those of them that were there before, after
/// refusing what is unsupported.
fn touched(command: &'static str, raw: &[u8]) -> Result<(Vec<String>, Vec<String>), GitError> {
    let (mut paths, mut existing) = (Vec::new(), Vec::new());
    let mut parts = raw.split(|b| *b == 0).filter(|p| !p.is_empty());
    while let Some(meta) = parts.next() {
        let path = check_path(parts.next().ok_or_else(|| unexpected(command))?)?;
        let meta = std::str::from_utf8(meta).map_err(|_| unexpected(command))?;
        let mut modes = meta.trim_start_matches(':').split(' ');
        let (Some(old), Some(new)) = (modes.next(), modes.next()) else {
            return Err(unexpected(command));
        };
        check_modes(&path, old, new)?;
        if old != NOTHING {
            existing.push(path.clone());
        }
        paths.push(path);
    }
    Ok((paths, existing))
}

impl Git {
    /// A handle; there is no state.
    pub fn new() -> Self {
        Git
    }

    async fn scratch(&self) -> Result<Scratch, GitError> {
        let mut place = tempfile::Builder::new();
        // It gets the contents of private repositories.
        #[cfg(unix)]
        place.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let dir = place
            .prefix("mas-git-")
            .tempdir()
            .map_err(io_error("creating a temporary directory"))?;
        let scratch = Scratch { dir };
        fs::write(scratch.exclude(), BYTECODE).map_err(io_error("writing a temporary file"))?;
        let git_dir = scratch.git_dir();
        fs::create_dir(&git_dir).map_err(io_error("creating a temporary directory"))?;
        init_bare(&git_dir, "main").await?;
        override_attributes(&git_dir)?;
        Ok(scratch)
    }

    /// Fetches a commit into a fresh scratch repository.
    async fn fetch(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        shallow: bool,
    ) -> Result<Scratch, GitError> {
        let scratch = self.scratch().await?;
        let from = url.as_str().as_ref();
        fetch_into(scratch.command("fetch"), from, commit, shallow).await?;
        // An id can also name a tag or a tree.
        let peeled = scratch
            .command("rev-parse")
            .args(["--verify", "--quiet", "--end-of-options"])
            .arg(format!("{commit}^{{commit}}"))
            .try_run()
            .await?;
        match peeled {
            Ok(out) if out.trim_ascii_end() == commit.as_str().as_bytes() => Ok(scratch),
            _ => Err(GitError::CommitNotFound(commit.clone())),
        }
    }

    /// Creates a bare repository at `bare`, which must be empty or not exist, whose
    /// `branch` has one commit with the content of `dir`. What `dir`'s own `.gitignore`
    /// files exclude is left out, as is Python bytecode. Equal content gives the same
    /// commit id.
    pub async fn init_bare_from_dir(
        &self,
        dir: &Path,
        bare: &Path,
        branch: &BranchName,
    ) -> Result<CommitId, GitError> {
        let what = || format!("preparing {}", bare.display());
        prepare_empty_dir(bare).map_err(io_error(what()))?;
        let dir = fs::canonicalize(dir).map_err(io_error(dir.display().to_string()))?;
        let bare = fs::canonicalize(bare).map_err(io_error(what()))?;
        let scratch = self.scratch().await?;
        init_bare(&bare, branch.as_str()).await?;
        // Through the scratch repository, whose settings keep the content as it is.
        scratch
            .command("add")
            .env("GIT_OBJECT_DIRECTORY", bare.join("objects"))
            .env("GIT_WORK_TREE", &dir)
            .cwd(&dir)
            .args(["--all", "--", "."])
            .run()
            .await?;
        let tree = scratch.command_on("write-tree", &bare).run_id().await?;
        // Better to refuse here what an export would. A directory with a repository of its own ends
        // up as a submodule that nobody could get.
        let nodes = self.nodes(&scratch, &bare, &tree).await?;
        let mut submodules = nodes.iter().filter(|(_, n)| matches!(n, Node::Submodule));
        if let Some((path, _)) = submodules.next() {
            return Err(unsupported(path, "it has a repository of its own"));
        }
        let who = "mas";
        let call =
            scratch
                .command_on("commit-tree", &bare)
                .args([tree.as_str(), "-m", "Initial import"]);
        let commit = commit_id(
            "commit-tree",
            identity(call, who, INIT_DATE).run_id().await?,
        )?;
        scratch
            .command_on("update-ref", &bare)
            .arg(format!("refs/heads/{branch}"))
            .arg(commit.as_str())
            .run()
            .await?;
        Ok(commit)
    }

    /// The commit a remote branch is at; `None` if there is no such branch.
    pub async fn branch_head(
        &self,
        url: &RepoUrl,
        branch: &BranchName,
    ) -> Result<Option<CommitId>, GitError> {
        let name = format!("refs/heads/{branch}");
        let scratch = self.scratch().await?;
        let out = scratch
            .command("ls-remote")
            .args(["--quiet", "--", url.as_str(), &name])
            .run()
            .await?;
        // The pattern also matches refs that merely end in it.
        String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, r)| *r == name)
            .map(|(id, _)| commit_id("ls-remote", id.to_owned()))
            .transpose()
    }

    /// Whether the remote has this commit. An unreachable remote is an error.
    pub async fn commit_exists(&self, url: &RepoUrl, commit: &CommitId) -> Result<bool, GitError> {
        match self.fetch(url, commit, true).await {
            Ok(_) => Ok(true),
            Err(GitError::CommitNotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether `commit` is `head`, a commit of the remote, or an ancestor of it.
    pub async fn contains(
        &self,
        url: &RepoUrl,
        head: &CommitId,
        commit: &CommitId,
    ) -> Result<bool, GitError> {
        if head == commit {
            return Ok(true);
        }
        let scratch = self.fetch(url, head, false).await?;
        let output = scratch
            .command("merge-base")
            .args(["--is-ancestor", commit.as_str(), head.as_str()])
            .output()
            .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            // 1: not an ancestor. 128: the complete history of `head` lacks the commit.
            Some(1 | 128) => Ok(false),
            _ => Err(GitError::Command {
                command: "merge-base".into(),
                stderr: output.status.to_string(),
            }),
        }
    }

    /// Whether a commit of the remote has a directory at `path`.
    pub async fn dir_exists(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        path: &RelPath,
    ) -> Result<bool, GitError> {
        let scratch = self.fetch(url, commit, true).await?;
        self.is_dir(&scratch, &format!("{commit}:{path}")).await
    }

    async fn is_dir(&self, scratch: &Scratch, object: &str) -> Result<bool, GitError> {
        let kind = scratch
            .command("cat-file")
            .args(["-t", object])
            .try_run()
            .await?;
        Ok(kind.is_ok_and(|k| k.trim_ascii_end() == b"tree"))
    }

    /// Writes the files of a remote commit into `dest`, which must be empty or not exist.
    /// There is no `.git` in it.
    ///
    /// The directory of a submodule is empty, as `git clone` leaves it. A symbolic link is there if
    /// it is relative and leads, through others or not, to something in the same commit. So whoever
    /// follows one does not get out of the checkout. Returns what is missing.
    pub async fn export_commit(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        dest: &Path,
    ) -> Result<Missing, GitError> {
        let scratch = self.fetch(url, commit, true).await?;
        let git_dir = scratch.git_dir();
        let nodes = self.nodes(&scratch, &git_dir, commit.as_str()).await?;
        prepare_empty_dir(dest).map_err(io_error(dest.display().to_string()))?;
        let files = nodes.iter().filter_map(|(path, node)| match node {
            Node::File(blob) => Some((path, blob)),
            _ => None,
        });
        self.write_blobs(&scratch, files.collect(), dest).await?;
        Ok(nodes.complete(dest)?)
    }

    /// Writes the tests that a remote commit has into `dest`, which must be empty or not
    /// exist, with paths relative to their directory. [`TestFiles::replace`] puts them into a
    /// checkout, as for "tests from base". Python bytecode is left out, so that everything
    /// there is covered by [`crate::tree_digest`]. There are only plain files: where tests are
    /// symbolic links, there is what these lead to in that commit.
    pub async fn export_tests(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        tests: &TestFiles,
        dest: &Path,
    ) -> Result<(), GitError> {
        let scratch = self.fetch(url, commit, true).await?;
        let git_dir = scratch.git_dir();
        // All of it: links can lead out of the directory of the tests.
        let nodes = self.nodes(&scratch, &git_dir, commit.as_str()).await?;
        let found = tests.find(&nodes, |blob| blob.bytes);
        let found = found.map_err(|e| match e {
            NotFound::NoDirectory => GitError::DirNotFound {
                commit: commit.clone(),
                path: tests.dir().clone(),
            },
            NotFound::Refused { path, why } => GitError::Unsupported { path, why },
        })?;
        prepare_empty_dir(dest).map_err(io_error(dest.display().to_string()))?;
        let files = found.iter().map(|test| (test.path.as_str(), test.file));
        self.write_blobs(&scratch, files.collect(), dest).await
    }

    /// Lists what is in a tree or commit.
    async fn nodes(
        &self,
        scratch: &Scratch,
        git_dir: &Path,
        tree: &str,
    ) -> Result<Nodes<Blob>, GitError> {
        let out = scratch
            .command_on("ls-tree", git_dir)
            .args(["-r", "-z", "--long", "--full-tree", tree])
            .run()
            .await?;
        let mut nodes = Nodes::default();
        let mut links = Vec::new();
        for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let tab = record
                .iter()
                .position(|b| *b == b'\t')
                .ok_or_else(|| unexpected("ls-tree"))?;
            let path = check_path(&record[tab + 1..])?;
            let meta = String::from_utf8_lossy(&record[..tab]);
            let [mode, _, oid, bytes] = meta.split_ascii_whitespace().collect::<Vec<_>>()[..]
            else {
                return Err(unexpected("ls-tree"));
            };
            let node = match mode {
                SUBMODULE => Node::Submodule,
                LINK => {
                    links.push((path, oid.to_owned(), bytes.parse()));
                    continue;
                }
                _ => Node::File(Blob {
                    oid: oid.to_owned(),
                    bytes: bytes.parse().map_err(|_| unexpected("ls-tree"))?,
                    executable: mode == "100755",
                }),
            };
            let twice = |why| unsupported(&path, why);
            nodes.insert(path.clone(), node).map_err(twice)?;
        }
        // Nobody reads a target that is too long to be one.
        let is_readable = |bytes: &Result<usize, _>| bytes.as_ref().is_ok_and(|b| *b <= MAX_TARGET);
        let to_read = links.iter().filter(|(_, _, bytes)| is_readable(bytes));
        let to_read = to_read.map(|(path, oid, _)| (path.clone(), oid.as_str()));
        let mut targets = BTreeMap::new();
        let cat_file = scratch.command_on("cat-file", git_dir);
        self.read_blobs(cat_file, to_read.collect(), |path, content| {
            targets.insert(path, content);
            Ok(())
        })
        .await?;
        for (path, ..) in links {
            let target = targets.remove(&path).unwrap_or_default();
            let twice = |why| unsupported(&path, why);
            nodes
                .insert(path.clone(), Node::Link(target))
                .map_err(twice)?;
        }
        Ok(nodes)
    }

    /// Reads blobs and hands their contents to `take`, in the order given, with what stands beside
    /// their ids. `call` is an empty `cat-file`.
    async fn read_blobs<T>(
        &self,
        call: Call,
        blobs: Vec<(T, &str)>,
        mut take: impl FnMut(T, Vec<u8>) -> Result<(), GitError>,
    ) -> Result<(), GitError> {
        if blobs.is_empty() {
            return Ok(());
        }
        let failed = || io_error("running git cat-file");
        let mut child = call.arg("--batch").command().spawn().map_err(failed())?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(unexpected("cat-file"));
        };
        let mut stdout = BufReader::new(stdout);
        for (what, oid) in blobs {
            let request = format!("{oid}\n");
            stdin
                .write_all(request.as_bytes())
                .await
                .map_err(failed())?;
            let mut header = String::new();
            stdout.read_line(&mut header).await.map_err(failed())?;
            let size = match header.trim_end().split(' ').collect::<Vec<_>>()[..] {
                [_, "blob", size] => size.parse::<usize>().ok(),
                _ => None,
            }
            .ok_or_else(|| unexpected("cat-file"))?;
            let mut content = Vec::new();
            // One more for the line feed after the content.
            let mut limited = (&mut stdout).take(size as u64 + 1);
            limited.read_to_end(&mut content).await.map_err(failed())?;
            if content.len() != size + 1 {
                return Err(unexpected("cat-file"));
            }
            content.truncate(size);
            take(what, content)?;
        }
        drop(stdin);
        child.wait().await.map_err(failed())?;
        Ok(())
    }

    /// Writes files to paths below `dest`, where none of them exists yet.
    async fn write_blobs(
        &self,
        scratch: &Scratch,
        files: Vec<(&str, &Blob)>,
        dest: &Path,
    ) -> Result<(), GitError> {
        let files = files.into_iter();
        let blobs = files.map(|(path, blob)| ((path, blob.executable), blob.oid.as_str()));
        let write = |(path, executable), content: Vec<u8>| {
            write_new(dest, path, &content, executable).map_err(GitError::from)
        };
        let cat_file = scratch.command("cat-file");
        self.read_blobs(cat_file, blobs.collect(), write).await
    }

    /// Checks a remote commit out into a new repository at `workspace`, which must be empty
    /// or not exist. The commit need not be on a branch; it can be a published candidate. The history is complete, HEAD is detached, and there is no remote:
    /// an agent working there has nothing to push to. Files have the committed bytes; the
    /// repository's `info/attributes` keeps git from converting them. The directories of
    /// submodules are empty. Unlike in an export, all symbolic links are there, wherever they
    /// lead, as in any clone: without one, the agent's own git would call it deleted.
    pub async fn clone_at(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        workspace: &Path,
    ) -> Result<(), GitError> {
        self.clone_from(url.as_str().as_ref(), commit, workspace)
            .await
    }

    async fn clone_from(
        &self,
        from: &OsStr,
        commit: &CommitId,
        workspace: &Path,
    ) -> Result<(), GitError> {
        let what = || workspace.display().to_string();
        prepare_empty_dir(workspace).map_err(io_error(what()))?;
        let workspace = fs::canonicalize(workspace).map_err(io_error(what()))?;
        let git_dir = workspace.join(".git");
        let call = |subcommand| Call::new(subcommand, &git_dir, &workspace);
        call("init")
            .args(["--quiet", "--template=", "--initial-branch=main"])
            .run()
            .await?;
        override_attributes(&git_dir)?;
        fetch_into(call("fetch"), from, commit, false).await?;
        call("checkout")
            .args(["--quiet", "--detach", commit.as_str(), "--"])
            .run()
            .await?;
        Ok(())
    }

    /// The same for `commit` as it is on top of `head`, another commit of the remote: with the
    /// same change, author, date and message. That is the commit that [`Git::build_for_ticket`]
    /// makes there, and `commit` itself if it has been made there. Returns which it is.
    ///
    /// If the change has no place on `head` any more, the error is one of those that
    /// [`Git::build_candidate`] has for the patch.
    pub async fn clone_on(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        head: &CommitId,
        workspace: &Path,
    ) -> Result<CommitId, GitError> {
        let scratch = self.fetch(url, commit, false).await?;
        let read = |what: &str| {
            let call = scratch.command("show").args(["--no-patch", "--no-color"]);
            let call = call.arg(format!("--format={what}")).arg(commit.as_str());
            call.run_id()
        };
        let git_dir = scratch.git_dir();
        let parent = read("%P").await?;
        if parent == head.as_str() {
            let from = git_dir.as_os_str();
            self.clone_from(from, commit, workspace).await?;
            return Ok(commit.clone());
        }
        let diff = scratch
            .command("diff-tree")
            .args(["-p", "--binary", "--full-index", "--no-renames"])
            .args(["--no-ext-diff", "--no-textconv", &parent, commit.as_str()])
            .run()
            .await?;
        let (who, at, message) = (read("%an"), read("%at"), read("%B"));
        let made = Made {
            who: who.await?,
            date: format!("@{} +0000", at.await?),
            message: message.await?,
        };
        let from = url.as_str().as_ref();
        fetch_into(scratch.command("fetch"), from, head, false).await?;
        let built = self.build_in(scratch, url, head, &diff, made).await?;
        let from = built.repo.git_dir();
        self.clone_from(from.as_os_str(), &built.commit, workspace)
            .await?;
        Ok(built.commit)
    }

    /// The difference between a workspace made by [`Git::clone_at`] and `base`, untracked
    /// files included unless ignored. Commits, index and configuration the agent may have
    /// left in the workspace's repository do not matter and are not changed.
    ///
    /// Files in the directory of a submodule are not part of it, as for git itself, nor is it
    /// missed if it is gone: it was empty.
    pub async fn diff_workspace(
        &self,
        workspace: &Path,
        base: &CommitId,
    ) -> Result<WorkspaceDiff, GitError> {
        let workspace =
            fs::canonicalize(workspace).map_err(io_error(workspace.display().to_string()))?;
        let objects = workspace.join(".git").join("objects");
        for dir in [objects.parent().unwrap_or(&objects), &objects] {
            if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
                return Err(GitError::Invalid(format!(
                    "{} is not a workspace with its own repository",
                    workspace.display()
                )));
            }
        }
        let scratch = self.scratch().await?;
        // Borrow the workspace's objects, but none of its settings.
        let info = scratch.git_dir().join("objects").join("info");
        let mut alternates = objects.into_os_string();
        alternates.push("\n");
        fs::create_dir_all(&info)
            .and_then(|()| fs::write(info.join("alternates"), alternates.as_encoded_bytes()))
            .map_err(io_error("writing a temporary file"))?;

        let read = scratch.command("read-tree").arg(base.as_str());
        if read.try_run().await?.is_err() {
            return Err(GitError::CommitNotFound(base.clone()));
        }
        scratch
            .command("add")
            .env("GIT_WORK_TREE", &workspace)
            .cwd(&workspace)
            .args(["--all", "--", "."])
            .run()
            .await?;
        self.keep_submodules(&scratch, &workspace, base).await?;
        let diff = |format: &[&str]| {
            scratch
                .command("diff")
                .args(["--cached", "--no-renames", "--no-ext-diff", "--no-textconv"])
                .args(["--no-color", "--ignore-submodules=none"])
                .args(format)
                .args([base.as_str(), "--"])
        };
        let (touched, existing) = touched("diff", &diff(&["--raw", "-z"]).run().await?)?;
        let tree = scratch.command("write-tree").run_id().await?;
        self.before_and_after(&scratch, base, &tree).await?;
        Ok(WorkspaceDiff {
            diff: diff(&["--binary", "--full-index"]).run().await?,
            touched,
            existing,
        })
    }

    /// Puts the submodules of `base` back into the index if there is nothing in the workspace where
    /// their directories were. Empty directories get lost easily, and nobody means anything by it.
    async fn keep_submodules(
        &self,
        scratch: &Scratch,
        workspace: &Path,
        base: &CommitId,
    ) -> Result<(), GitError> {
        let listed = scratch
            .command("ls-tree")
            .args(["-r", "-z", "--full-tree", base.as_str()])
            .run()
            .await?;
        let mut lost = Vec::new();
        for record in listed.split_inclusive(|b| *b == 0) {
            let Some(rest) = record.strip_prefix(b"160000 commit ") else {
                continue;
            };
            let path = rest.splitn(2, |b| *b == b'\t').nth(1).unwrap_or_default();
            let path = check_path(path.strip_suffix(&[0]).unwrap_or(path))?;
            if is_gone(workspace, &path) {
                lost.extend_from_slice(record);
            }
        }
        if !lost.is_empty() {
            let call = scratch.command("update-index");
            let call = call.args(["-z", "--index-info"]).stdin(&lost);
            call.run().await?;
        }
        Ok(())
    }

    /// What there is at `base` and in the tree that a patch makes of it, once it is known that all
    /// links still lead somewhere.
    async fn before_and_after(
        &self,
        scratch: &Scratch,
        base: &CommitId,
        tree: &str,
    ) -> Result<(Nodes<Blob>, Nodes<Blob>), GitError> {
        let git_dir = scratch.git_dir();
        let before = self.nodes(scratch, &git_dir, base.as_str()).await?;
        let after = self.nodes(scratch, &git_dir, tree).await?;
        check_links(&before, &after)?;
        Ok((before, after))
    }

    /// Builds the candidate commit of section 11.3: `diff` applied to `base`, by the fixed
    /// identity `mas-merge <realm>`, with `at` (whole seconds; the patch tuple's
    /// `created_at`) as author and committer date. The same arguments always give the same
    /// commit id. Nothing is published yet, so `touched` can be judged first.
    ///
    /// [`GitError::DoesNotApply`], [`GitError::EmptyDiff`] and [`GitError::Unsupported`]
    /// are the patch's fault; other errors are not.
    pub async fn build_candidate(
        &self,
        url: &RepoUrl,
        realm: &str,
        base: &CommitId,
        diff: &[u8],
        at: Timestamp,
    ) -> Result<Candidate, GitError> {
        self.build(url, realm, base, diff, at, None).await
    }

    /// The same for a ticket (section 14.6), with a message that names it and the job.
    ///
    /// `base` may be a commit that is only [`Git::publish`]ed as a candidate: code goes on top of
    /// the commit with its tests, so that one has to be published first. If the branch has moved
    /// on, both are built again from its new head. [`GitError::DoesNotApply`] is then about the
    /// diff that was given, so it shows whether the tests or the code are out of date.
    pub async fn build_for_ticket(
        &self,
        url: &RepoUrl,
        realm: &str,
        base: &CommitId,
        diff: &[u8],
        at: Timestamp,
        work: TicketWork<'_>,
    ) -> Result<Candidate, GitError> {
        let title = work.title()?;
        self.build(url, realm, base, diff, at, Some(&title)).await
    }

    async fn build(
        &self,
        url: &RepoUrl,
        realm: &str,
        base: &CommitId,
        diff: &[u8],
        at: Timestamp,
        title: Option<&str>,
    ) -> Result<Candidate, GitError> {
        // git would drop these from a name silently, letting two realms look alike.
        if check_name(realm).is_err() || realm.contains(['<', '>']) {
            return Err(GitError::Invalid(format!("unusable realm name {realm:?}")));
        }
        if at.0 < 0 {
            return Err(GitError::Invalid("the time is before 1970".into()));
        }
        if diff.is_empty() {
            return Err(GitError::EmptyDiff);
        }
        let who = format!("mas-merge {realm}");
        let mut message = format!("{who}: {}", Digest::of_bytes(diff));
        if let Some(title) = title {
            message = format!("{title}\n\n{message}");
        }
        let made = Made {
            who,
            date: format!("@{} +0000", at.0 / 1000),
            message,
        };
        let scratch = self.fetch(url, base, false).await?;
        self.build_in(scratch, url, base, diff, made).await
    }

    /// Builds a candidate in a repository that has its base already.
    async fn build_in(
        &self,
        scratch: Scratch,
        url: &RepoUrl,
        base: &CommitId,
        diff: &[u8],
        made: Made,
    ) -> Result<Candidate, GitError> {
        scratch
            .command("read-tree")
            .arg(base.as_str())
            .run()
            .await?;
        // On the index alone: the result cannot depend on a checkout or its attributes.
        scratch
            .command("apply")
            .args(["--cached", "--whitespace=nowarn", "-"])
            .stdin(diff)
            .try_run()
            .await?
            .map_err(GitError::DoesNotApply)?;
        let tree = scratch.command("write-tree").run_id().await?;
        let raw = scratch
            .command("diff-tree")
            .args(["-r", "-z", "--raw", "--no-renames", base.as_str(), &tree])
            .run()
            .await?;
        let (touched, existing) = touched("diff-tree", &raw)?;
        if touched.is_empty() {
            return Err(GitError::EmptyDiff);
        }
        let (before, after) = self.before_and_after(&scratch, base, &tree).await?;
        let call = scratch.command("commit-tree").args([
            tree.as_str(),
            "-p",
            base.as_str(),
            "-m",
            &made.message,
        ]);
        let call = identity(call, &made.who, &made.date);
        let commit = commit_id("commit-tree", call.run_id().await?)?;
        Ok(Candidate {
            commit,
            touched,
            existing,
            url: url.clone(),
            repo: scratch,
            before,
            after,
        })
    }

    /// Pushes a candidate to `refs/mas/candidates/<commit>` of the repository it was built
    /// from. Repeating this is harmless.
    pub async fn publish(&self, candidate: &Candidate) -> Result<(), GitError> {
        let commit = &candidate.commit;
        candidate
            .repo
            .command("push")
            .args(["--quiet", "--", candidate.url.as_str()])
            .arg(format!("{commit}:{CANDIDATE_REF_PREFIX}{commit}"))
            .run()
            .await?;
        Ok(())
    }

    /// Moves a remote branch from `base` to `candidate`, which the remote must have
    /// already and which must descend from `base`. Compare-and-swap: if the branch is
    /// neither at `base` nor at `candidate`, fails with [`GitError::BranchMoved`].
    pub async fn advance_branch(
        &self,
        url: &RepoUrl,
        branch: &BranchName,
        base: &CommitId,
        candidate: &CommitId,
    ) -> Result<Advance, GitError> {
        let settled = |head: Option<CommitId>| match head {
            Some(head) if head == *candidate => Ok(Some(Advance::AlreadyThere)),
            Some(head) if head == *base => Ok(None),
            actual => Err(GitError::BranchMoved {
                branch: branch.clone(),
                expected: base.clone(),
                actual,
            }),
        };
        if let Some(done) = settled(self.branch_head(url, branch).await?)? {
            return Ok(done);
        }
        let scratch = self.fetch(url, candidate, false).await?;
        let descends = scratch
            .command("merge-base")
            .args(["--is-ancestor", base.as_str(), candidate.as_str()])
            .try_run()
            .await?;
        if descends.is_err() {
            return Err(GitError::Invalid(format!(
                "candidate {candidate} does not descend from {base}"
            )));
        }
        // What was read above is only advisory; the lease is what decides.
        let pushed = scratch
            .command("push")
            .arg("--quiet")
            .arg(format!("--force-with-lease=refs/heads/{branch}:{base}"))
            .args(["--", url.as_str()])
            .arg(format!("{candidate}:refs/heads/{branch}"))
            .run()
            .await;
        match pushed {
            Ok(_) => Ok(Advance::Moved),
            Err(e) => match settled(self.branch_head(url, branch).await?)? {
                Some(done) => Ok(done),
                None => Err(e),
            },
        }
    }
}

/// What is in a commit besides its files and its parent.
struct Made {
    who: String,
    date: String,
    message: String,
}

/// Attribute lines given here win over any `.gitattributes`.
fn override_attributes(git_dir: &Path) -> Result<(), GitError> {
    let info = git_dir.join("info");
    fs::create_dir_all(&info)
        .and_then(|()| fs::write(info.join("attributes"), RAW_CONTENT))
        .map_err(io_error(info.display().to_string()))
}

/// `date` must start with `@`; git takes small bare numbers for something else.
fn identity(call: Call, name: &str, date: &str) -> Call {
    let email = "mas-merge@mas.invalid";
    call.env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email)
        .env("GIT_COMMITTER_DATE", date)
}

/// Makes an existing empty directory a bare repository.
async fn init_bare(dir: &Path, branch: &str) -> Result<(), GitError> {
    Call::new("init", dir, dir)
        .args(["--quiet", "--bare", "--template="])
        .arg(format!("--initial-branch={branch}"))
        .run()
        .await?;
    Ok(())
}

/// Completes a `fetch` call and tells a missing commit from an unreachable repository.
async fn fetch_into(
    call: Call,
    from: &OsStr,
    commit: &CommitId,
    shallow: bool,
) -> Result<(), GitError> {
    let result = call
        .args(["--quiet", "--no-tags", "--no-recurse-submodules"])
        .args(shallow.then_some("--depth=1"))
        .arg("--")
        .arg(from)
        .arg(commit.as_str())
        .try_run()
        .await?;
    match result {
        Ok(_) => Ok(()),
        Err(stderr) if stderr.contains("not our ref") => {
            Err(GitError::CommitNotFound(commit.clone()))
        }
        Err(stderr) => Err(GitError::Command {
            command: "fetch".into(),
            stderr,
        }),
    }
}
