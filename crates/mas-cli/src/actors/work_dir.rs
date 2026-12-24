//! The directories actors work in, and what becomes of them after a crash.

use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};
use tempfile::TempDir;

use crate::files::create_private_dir;
use crate::{Error, Result};

/// Beginning of the names. Whatever is called like this and not locked is rubbish.
const PREFIX: &str = "mas-actor-";

/// A directory that nobody else can enter, for the checkouts of one actor. It is removed
/// when this is dropped. If the process is killed before, the next actor that is started
/// with the same parent directory removes it.
#[derive(Debug)]
pub struct WorkDir {
    /// Declared first: the lock is held until the directory is gone.
    dir: TempDir,
    _lock: Flock<File>,
}

impl WorkDir {
    /// A new directory below `parent`, or below the usual place for temporary files.
    /// Creates `parent` if necessary.
    pub fn open(parent: Option<&Path>, actor: &str) -> Result<Self> {
        let parent = match parent {
            Some(parent) => {
                create_private_dir(parent)?;
                parent.to_owned()
            }
            None => tempfile::env::temp_dir(),
        };
        sweep(&parent);
        loop {
            let dir = tempfile::Builder::new()
                .prefix(&format!("{PREFIX}{actor}-"))
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(&parent)
                .map_err(Error::io(&parent))?;
            // Without the lock, somebody else is sweeping and has been faster.
            if let Some(lock) = lock(dir.path()).map_err(Error::io(dir.path()))? {
                return Ok(WorkDir { dir, _lock: lock });
            }
        }
    }

    /// Where it is.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

/// Locks a directory, unless somebody else has it or it is gone. The system gives the lock
/// up when the process ends, however it does.
fn lock(path: &Path) -> std::io::Result<Option<Flock<File>>> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if gone(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let lock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => lock,
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => return Ok(None),
        Err((_, e)) => return Err(e.into()),
    };
    // By now the name may be free, or that of something else, or it was a symbolic link.
    let named = match fs::symlink_metadata(path) {
        Ok(named) => named,
        Err(e) if gone(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let locked = lock.metadata()?;
    let same = (named.dev(), named.ino()) == (locked.dev(), locked.ino());
    Ok((same && named.is_dir()).then_some(lock))
}

/// Removes what actors that were killed have left below `parent`. Trouble with it is no
/// reason not to start.
fn sweep(parent: &Path) {
    for path in abandoned(parent) {
        match lock(&path) {
            Ok(Some(_lock)) => match fs::remove_dir_all(&path) {
                Ok(()) => tracing::debug!("removed {}, left by a crash", path.display()),
                Err(e) => tracing::warn!("cannot remove {}: {e}", path.display()),
            },
            Ok(None) => {}
            // For example that of another user.
            Err(e) => tracing::debug!("{}: {e}", path.display()),
        }
    }
}

fn abandoned(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let named = entries.flatten().filter(|entry| {
        let name = entry.file_name();
        name.as_encoded_bytes().starts_with(PREFIX.as_bytes())
    });
    named.map(|entry| entry.path()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap();
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.collect();
        names.sort();
        names
    }

    #[test]
    fn a_directory_is_private_and_goes_with_its_actor() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("work");
        let dir = WorkDir::open(Some(&parent), "worker").unwrap();
        for path in [&parent, dir.path()] {
            let mode = fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        fs::write(dir.path().join("file"), "").unwrap();
        drop(dir);
        assert_eq!(names(&parent), Vec::<String>::new());
    }

    #[test]
    fn the_next_actor_removes_what_a_crash_has_left_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("work");
        let running = WorkDir::open(Some(&parent), "worker").unwrap();
        // The directory of a process that was killed: there, but not locked.
        let killed = parent.join("mas-actor-runner-abc123");
        fs::create_dir_all(killed.join("task-1/deep")).unwrap();
        fs::write(killed.join("task-1/deep/file"), "").unwrap();
        // Neither of these is one.
        let mine = temp.path().join("mine");
        fs::create_dir_all(mine.join("precious")).unwrap();
        std::os::unix::fs::symlink(&mine, parent.join("mas-actor-link")).unwrap();
        fs::write(parent.join("mas-actor-file"), "").unwrap();
        fs::create_dir(parent.join("other")).unwrap();

        let next = WorkDir::open(Some(&parent), "merge").unwrap();
        let name = |dir: &WorkDir| dir.path().file_name().unwrap().to_str().unwrap().to_owned();
        let mut left = vec!["mas-actor-file".into(), "mas-actor-link".into()];
        left.extend([name(&next), name(&running), "other".into()]);
        left.sort();
        assert_eq!(names(&parent), left);
        assert_eq!(names(&mine), ["precious"]);
    }

    /// Many start at once and sweep while others are between creating and locking.
    #[test]
    fn nobody_loses_a_directory_in_use() {
        let temp = tempfile::tempdir().unwrap();
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| {
                    for _ in 0..50 {
                        let dir = WorkDir::open(Some(temp.path()), "worker").unwrap();
                        let file = dir.path().join("file");
                        fs::write(&file, "mine").unwrap();
                        std::thread::yield_now();
                        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
                    }
                });
            }
        });
        assert_eq!(names(temp.path()), Vec::<String>::new());
    }
}
