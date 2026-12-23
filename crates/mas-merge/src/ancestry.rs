use std::process::Stdio;

use mas_vocab::{CommitId, Git, GitError, RepoUrl};
use tokio::process::Command;

fn io_error(source: std::io::Error) -> GitError {
    GitError::Io {
        what: "looking for a commit in the history".into(),
        source,
    }
}

/// Whether `commit` is `head` or an ancestor of it.
pub(crate) async fn contains(
    url: &RepoUrl,
    head: &CommitId,
    commit: &CommitId,
) -> Result<bool, GitError> {
    if head == commit {
        return Ok(true);
    }
    let dir = tempfile::tempdir().map_err(io_error)?;
    let clone = dir.path().join("clone");
    Git::new().clone_at(url, head, &clone).await?;
    let mut git = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            git.env_remove(key);
        }
    }
    let status = git
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_DIR", clone.join(".git"))
        .current_dir(&clone)
        .args(["merge-base", "--is-ancestor"])
        .args([commit.as_str(), head.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
        .map_err(io_error)?;
    match status.code() {
        Some(0) => Ok(true),
        // 1: not an ancestor. 128: the complete history of `head` lacks the commit.
        Some(1 | 128) => Ok(false),
        _ => Err(GitError::Command {
            command: "merge-base".into(),
            stderr: status.to_string(),
        }),
    }
}
