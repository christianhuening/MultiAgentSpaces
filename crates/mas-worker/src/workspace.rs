//! What an agent leaves in its workspace, and getting rid of it. All functions block.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

/// Editor swap files: vim's `.name.swp` (`.swo`, ... down to `.swa`), emacs' lock `.#name`
/// and auto-save `#name#`.
fn is_swap(name: &str) -> bool {
    let vim = name.starts_with('.')
        && name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| matches!(ext.as_bytes(), [b's', b'w', b'a'..=b'p']));
    let emacs =
        name.starts_with(".#") || (name.len() > 2 && name.starts_with('#') && name.ends_with('#'));
    vim || emacs
}

/// What is in a workspace.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Contents {
    /// Swap files and nested `.git` entries. Bytecode is left out by `diff_workspace`
    /// already, and so is the workspace's own `.git`.
    junk: BTreeSet<PathBuf>,
    /// Files and directories, relative to the workspace and with `/`.
    paths: HashSet<String>,
}

impl Contents {
    /// The part of a path that does not exist here: without the directories that do, and
    /// `None` if all of it does.
    pub(crate) fn new_part<'a>(&self, path: &'a str) -> Option<&'a str> {
        if self.paths.contains(path) {
            return None;
        }
        let known = path
            .rmatch_indices('/')
            .find(|(at, _)| self.paths.contains(&path[..*at]));
        Some(known.map_or(path, |(at, _)| &path[at + 1..]))
    }
}

/// Lists a workspace.
pub(crate) fn contents(workspace: &Path) -> io::Result<Contents> {
    let mut found = Contents::default();
    let mut dirs = vec![workspace.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Does not follow symbolic links.
            let is_dir = entry.file_type()?.is_dir();
            let path = entry.path();
            if name == ".git" {
                if dir != workspace {
                    found.junk.insert(path);
                }
                continue;
            }
            // Patches with other paths are refused.
            if let Some(relative) = path.strip_prefix(workspace).ok().and_then(Path::to_str) {
                found.paths.insert(relative.to_owned());
            }
            if is_dir {
                dirs.push(path);
            } else if is_swap(&name) {
                found.junk.insert(path);
            }
        }
    }
    Ok(found)
}

/// Deletes the junk that was not there at the beginning.
pub(crate) fn remove_junk(workspace: &Path, before: &Contents) -> io::Result<()> {
    if !fs::symlink_metadata(workspace)?.is_dir() {
        return Err(io::Error::other("the workspace is no directory any more"));
    }
    for path in contents(workspace)?.junk.difference(&before.junk) {
        if fs::symlink_metadata(path)?.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Removes a run's directory, also if the agent took away its own write permission.
pub(crate) fn remove(dir: TempDir) -> io::Result<()> {
    if fs::remove_dir_all(dir.path()).is_ok() {
        return Ok(());
    }
    make_removable(dir.path());
    dir.close()
}

fn make_removable(root: &Path) {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // `dir` is a real directory, not a link. Failure shows when removing.
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_names() {
        for name in [".x.py.swp", ".swp", ".x.swo", ".#x", "#x#"] {
            assert!(is_swap(name), "{name}");
        }
        for name in [
            "x.swp", ".x.swz", ".x.swift", "#x", "##", "x~", ".sw", ".env",
        ] {
            assert!(!is_swap(name), "{name}");
        }
    }

    #[test]
    fn removes_new_junk_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = |p: &str| dir.path().join(p);
        fs::create_dir_all(path(".git")).unwrap();
        fs::write(path(".old.swp"), "").unwrap();
        let before = contents(dir.path()).unwrap();

        fs::create_dir_all(path("sub/.git/objects")).unwrap();
        fs::write(path("sub/file"), "").unwrap();
        fs::write(path("sub/.file.swp"), "").unwrap();
        remove_junk(dir.path(), &before).unwrap();
        assert_eq!(contents(dir.path()).unwrap().junk, before.junk);
        assert!(path(".git").exists() && path("sub/file").exists());
        assert!(!path("sub/.git").exists());
    }

    #[test]
    fn tells_what_is_new_of_a_path() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::write(dir.path().join("a/b/c"), "").unwrap();
        let found = contents(dir.path()).unwrap();
        assert_eq!(found.new_part("a/b/c"), None);
        assert_eq!(found.new_part("a/b/d/e"), Some("d/e"));
        assert_eq!(found.new_part("a/x"), Some("x"));
        assert_eq!(found.new_part("x/y"), Some("x/y"));
    }

    #[cfg(unix)]
    #[test]
    fn removes_read_only_directories() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        let sub = path.join("a/b");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("f"), "").unwrap();
        for d in [&sub, &path.join("a")] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o500)).unwrap();
        }
        remove(dir).unwrap();
        assert!(!path.exists());
    }
}
