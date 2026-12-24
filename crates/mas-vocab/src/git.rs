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

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use mas_core::Timestamp;
use mas_trust::Digest;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::ident::check_name;
use crate::tree::{is_ignored, prepare_empty_dir, write_new};
use crate::{BranchName, CommitId, RelPath, RepoUrl};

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
        path: RelPath,
    },
    /// The tree holds something v0.1 does not handle: a symbolic link, a submodule or an
    /// unusable path.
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
}

/// A candidate commit that exists only locally until [`Git::publish`]ed.
#[derive(Debug)]
pub struct Candidate {
    /// The commit id.
    pub commit: CommitId,
    /// Every path added, changed or deleted, computed from the trees and not from anything
    /// the patch author claims. Hold these against `forbid_paths`.
    pub touched: Vec<String>,
    url: RepoUrl,
    repo: Scratch,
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
struct Blob {
    path: String,
    oid: String,
    executable: bool,
}

const LINK: &str = "symbolic links are not supported";
const SUBMODULE: &str = "submodules are not supported";

/// Refuses modes other than plain files. `None` stands for an absent side.
fn check_mode(path: &str, mode: &str) -> Result<(), GitError> {
    let why = match mode {
        "120000" => LINK,
        "160000" => SUBMODULE,
        _ => return Ok(()),
    };
    Err(GitError::Unsupported {
        path: path.to_owned(),
        why,
    })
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

/// Reads `--raw -z` output: the touched paths, after refusing unsupported new entries.
fn touched(command: &'static str, raw: &[u8]) -> Result<Vec<String>, GitError> {
    let mut paths = Vec::new();
    let mut parts = raw.split(|b| *b == 0).filter(|p| !p.is_empty());
    while let Some(meta) = parts.next() {
        let path = check_path(parts.next().ok_or_else(|| unexpected(command))?)?;
        let meta = std::str::from_utf8(meta).map_err(|_| unexpected(command))?;
        let new_mode = meta.split(' ').nth(1).ok_or_else(|| unexpected(command))?;
        check_mode(&path, new_mode)?;
        paths.push(path);
    }
    Ok(paths)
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
        fetch_into(scratch.command("fetch"), url, commit, shallow).await?;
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
        // Better to refuse links here than when the first export fails.
        self.list_tree(&scratch, &bare, &tree).await?;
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
        self.has_dir(&scratch, commit, path).await
    }

    async fn has_dir(
        &self,
        scratch: &Scratch,
        commit: &CommitId,
        path: &RelPath,
    ) -> Result<bool, GitError> {
        let kind = scratch
            .command("cat-file")
            .args(["-t".to_owned(), format!("{commit}:{path}")])
            .try_run()
            .await?;
        Ok(kind.is_ok_and(|k| k.trim_ascii_end() == b"tree"))
    }

    /// Writes the files of a remote commit into `dest`, which must be empty or not exist.
    /// There is no `.git` in it. Commits with symbolic links or submodules are refused.
    pub async fn export_commit(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        dest: &Path,
    ) -> Result<(), GitError> {
        let scratch = self.fetch(url, commit, true).await?;
        let blobs = self
            .list_tree(&scratch, &scratch.git_dir(), commit.as_str())
            .await?;
        prepare_empty_dir(dest).map_err(io_error(dest.display().to_string()))?;
        self.write_blobs(&scratch, blobs, dest).await
    }

    /// Replaces the directory `dir` inside `root`, an export of any commit, by the one of
    /// the given commit, as for "tests from base". Files the original had in addition
    /// disappear. Python bytecode is left out, so that everything there is covered by
    /// [`crate::tree_digest`].
    pub async fn overlay_dir(
        &self,
        url: &RepoUrl,
        commit: &CommitId,
        dir: &RelPath,
        root: &Path,
    ) -> Result<(), GitError> {
        let scratch = self.fetch(url, commit, true).await?;
        if !self.has_dir(&scratch, commit, dir).await? {
            return Err(GitError::DirNotFound {
                commit: commit.clone(),
                path: dir.clone(),
            });
        }
        let mut blobs = self
            .list_tree(&scratch, &scratch.git_dir(), &format!("{commit}:{dir}"))
            .await?;
        blobs.retain(|b| !is_ignored(&b.path));

        // Nothing above the target may lead elsewhere.
        let mut parent = root.to_owned();
        let components: Vec<&str> = dir.as_str().split('/').collect();
        for c in &components[..components.len() - 1] {
            parent.push(c);
            match fs::symlink_metadata(&parent) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => {
                    return Err(GitError::Unsupported {
                        path: parent.display().to_string(),
                        why: "is in the way of the directory to overlay",
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(io_error(parent.display().to_string())(e)),
            }
        }
        let dest = root.join(dir.as_str());
        let removed = match fs::symlink_metadata(&dest) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&dest),
            Ok(_) => fs::remove_file(&dest),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
        removed
            .and_then(|()| fs::create_dir_all(&dest))
            .map_err(io_error(dest.display().to_string()))?;
        self.write_blobs(&scratch, blobs, &dest).await
    }

    /// Lists the files of a tree, given as an object id or `<commit>:<path>`.
    async fn list_tree(
        &self,
        scratch: &Scratch,
        git_dir: &Path,
        tree: &str,
    ) -> Result<Vec<Blob>, GitError> {
        let out = scratch
            .command_on("ls-tree", git_dir)
            .args(["-r", "-z", "--full-tree", tree])
            .run()
            .await?;
        let mut blobs = Vec::new();
        for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let tab = record
                .iter()
                .position(|b| *b == b'\t')
                .ok_or_else(|| unexpected("ls-tree"))?;
            let path = check_path(&record[tab + 1..])?;
            let meta = String::from_utf8_lossy(&record[..tab]);
            let [mode, _, oid] = meta.split(' ').collect::<Vec<_>>()[..] else {
                return Err(unexpected("ls-tree"));
            };
            check_mode(&path, mode)?;
            blobs.push(Blob {
                path,
                oid: oid.to_owned(),
                executable: mode == "100755",
            });
        }
        Ok(blobs)
    }

    /// Writes blobs below `dest`, where none of them exists yet.
    async fn write_blobs(
        &self,
        scratch: &Scratch,
        blobs: Vec<Blob>,
        dest: &Path,
    ) -> Result<(), GitError> {
        let failed = || io_error("running git cat-file");
        let call = scratch.command("cat-file").arg("--batch");
        let mut child = call.command().spawn().map_err(failed())?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(unexpected("cat-file"));
        };
        let mut stdout = BufReader::new(stdout);
        for blob in blobs {
            let request = format!("{}\n", blob.oid);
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
            let path = dest.join(&blob.path);
            write_new(&path, &content, blob.executable)
                .map_err(io_error(path.display().to_string()))?;
        }
        drop(stdin);
        child.wait().await.map_err(failed())?;
        Ok(())
    }

    /// Checks a remote commit out into a new repository at `workspace`, which must be empty
    /// or not exist. The history is complete, HEAD is detached, and there is no remote:
    /// an agent working there has nothing to push to. Files have the committed bytes; the
    /// repository's `info/attributes` keeps git from converting them.
    pub async fn clone_at(
        &self,
        url: &RepoUrl,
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
        fetch_into(call("fetch"), url, commit, false).await?;
        call("checkout")
            .args(["--quiet", "--detach", commit.as_str(), "--"])
            .run()
            .await?;
        Ok(())
    }

    /// The difference between a workspace made by [`Git::clone_at`] and `base`, untracked
    /// files included unless ignored. Commits, index and configuration the agent may have
    /// left in the workspace's repository do not matter and are not changed.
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
        let diff = |format: &[&str]| {
            scratch
                .command("diff")
                .args(["--cached", "--no-renames", "--no-ext-diff", "--no-textconv"])
                .args(["--no-color", "--ignore-submodules=none"])
                .args(format)
                .args([base.as_str(), "--"])
        };
        let touched = touched("diff", &diff(&["--raw", "-z"]).run().await?)?;
        Ok(WorkspaceDiff {
            diff: diff(&["--binary", "--full-index"]).run().await?,
            touched,
        })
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
        let scratch = self.fetch(url, base, false).await?;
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
        let touched = touched("diff-tree", &raw)?;
        if touched.is_empty() {
            return Err(GitError::EmptyDiff);
        }
        let who = format!("mas-merge {realm}");
        let message = format!("{who}: {}", Digest::of_bytes(diff));
        let call = scratch.command("commit-tree").args([
            tree.as_str(),
            "-p",
            base.as_str(),
            "-m",
            &message,
        ]);
        let date = format!("@{} +0000", at.0 / 1000);
        let commit = commit_id("commit-tree", identity(call, &who, &date).run_id().await?)?;
        Ok(Candidate {
            commit,
            touched,
            url: url.clone(),
            repo: scratch,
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
    url: &RepoUrl,
    commit: &CommitId,
    shallow: bool,
) -> Result<(), GitError> {
    let result = call
        .args(["--quiet", "--no-tags", "--no-recurse-submodules"])
        .args(shallow.then_some("--depth=1"))
        .args(["--", url.as_str(), commit.as_str()])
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
