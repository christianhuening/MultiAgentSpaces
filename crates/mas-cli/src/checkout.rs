//! What a realm's repository has at the head of its branch.

use std::path::{Path, PathBuf};

use mas_vocab::{BranchName, CommitId, Git, RepoUrl};
use tempfile::TempDir;

use crate::files::private_temp_dir;
use crate::{Error, Result};

/// The files at the head of a branch, written out like for the runner, and refused where it
/// refuses them. Removed when dropped.
pub(crate) struct Checkout {
    pub(crate) head: CommitId,
    root: PathBuf,
    _scratch: TempDir,
}

impl Checkout {
    pub(crate) async fn of(url: &RepoUrl, branch: &BranchName) -> Result<Self> {
        let git = Git::new();
        let head = git.branch_head(url, branch).await?;
        let head = head.ok_or_else(|| Error::new(format!("{url} has no branch {branch}")))?;
        let scratch = private_temp_dir(None, "mas-checkout-")?;
        let root = scratch.path().join("checkout");
        git.export_commit(url, &head, &root).await?;
        Ok(Checkout {
            head,
            root,
            _scratch: scratch,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Paths of all files, relative to the root.
    pub(crate) fn files(&self) -> Result<Vec<String>> {
        files_below(&self.root)
    }
}

/// Paths of all files below a directory, relative to it and sorted. Follows no links.
pub(crate) fn files_below(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let mut left = vec![(root.to_owned(), String::new())];
    while let Some((dir, prefix)) = left.pop() {
        for entry in std::fs::read_dir(&dir).map_err(Error::io(&dir))? {
            let entry = entry.map_err(Error::io(&dir))?;
            let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                left.push((entry.path(), path + "/"));
            } else {
                files.push(path);
            }
        }
    }
    files.sort_unstable();
    Ok(files)
}
