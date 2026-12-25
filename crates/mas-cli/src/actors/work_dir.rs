//! The directories in which actors and the demo work, and what becomes of them after a
//! crash.

use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg};
use tempfile::TempDir;

use crate::files::{create_private_dir, private_temp_dir};
use crate::{Error, Result};

/// Beginning of the names. Whatever is called like this and not locked is rubbish. What else the
/// name could say would only make it longer, and tests in Go need short paths for their sockets.
const PREFIX: &str = "mas-actor-";
/// A file with this name in one says that it is not rubbish.
const KEEP: &str = "keep";
/// How long to try to remove one.
const REMOVAL: Duration = Duration::from_secs(5);

/// A directory that nobody else can enter, for what one process works on. It is removed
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
    pub fn open(parent: Option<&Path>) -> Result<Self> {
        let parent = match parent {
            Some(parent) => {
                create_private_dir(parent)?;
                parent.to_owned()
            }
            None => tempfile::env::temp_dir(),
        };
        sweep(&parent);
        loop {
            let dir = private_temp_dir(Some(&parent), PREFIX)?;
            // Without the lock, somebody else is sweeping and has been faster.
            if let Some(lock) = lock(dir.path()).map_err(Error::io(dir.path()))? {
                return Ok(WorkDir { dir, _lock: lock });
            }
        }
    }

    /// How long the path of one below `parent` is.
    pub fn length_below(parent: &Path) -> usize {
        // tempfile adds six characters.
        parent.join(PREFIX).as_os_str().len() + 6
    }

    /// Where it is.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Removes it, and says so if that is impossible. Processes that were killed a moment
    /// ago may still put something into it, so this is tried for a while.
    pub async fn remove(self) -> Result<()> {
        let begun = Instant::now();
        loop {
            match fs::remove_dir_all(self.path()) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) if begun.elapsed() > REMOVAL => return Err(Error::io(self.path())(e)),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }

    /// Leaves it where it is, also when others clean up.
    pub fn keep(self) -> Result<()> {
        let WorkDir { dir, _lock } = self;
        let path = dir.keep();
        // Before the lock is given up.
        fs::write(path.join(KEEP), "").map_err(Error::io(&path))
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
            Ok(Some(_)) if path.join(KEEP).exists() => {}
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
    use std::os::unix::fs::PermissionsExt;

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
        let dir = WorkDir::open(Some(&parent)).unwrap();
        for path in [&parent, dir.path()] {
            let mode = fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let length = dir.path().as_os_str().len();
        assert_eq!(length, WorkDir::length_below(&parent));
        fs::write(dir.path().join("file"), "").unwrap();
        drop(dir);
        assert_eq!(names(&parent), Vec::<String>::new());
    }

    #[test]
    fn the_next_actor_removes_what_a_crash_has_left_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("work");
        let running = WorkDir::open(Some(&parent)).unwrap();
        // The directory of a process that was killed: there, but not locked.
        let killed = parent.join("mas-actor-abc123");
        fs::create_dir_all(killed.join("task-1/deep")).unwrap();
        fs::write(killed.join("task-1/deep/file"), "").unwrap();
        // Neither of these is one.
        let mine = temp.path().join("mine");
        fs::create_dir_all(mine.join("precious")).unwrap();
        std::os::unix::fs::symlink(&mine, parent.join("mas-actor-link")).unwrap();
        fs::write(parent.join("mas-actor-file"), "").unwrap();
        fs::create_dir(parent.join("other")).unwrap();

        let next = WorkDir::open(Some(&parent)).unwrap();
        let name = |dir: &WorkDir| dir.path().file_name().unwrap().to_str().unwrap().to_owned();
        let mut left = vec!["mas-actor-file".into(), "mas-actor-link".into()];
        left.extend([name(&next), name(&running), "other".into()]);
        left.sort();
        assert_eq!(names(&parent), left);
        assert_eq!(names(&mine), ["precious"]);
    }

    #[tokio::test]
    async fn what_is_kept_stays_and_what_is_removed_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let open = || WorkDir::open(Some(temp.path())).unwrap();
        let (kept, removed) = (open(), open());
        let path = kept.path().to_owned();
        fs::write(path.join("file"), "").unwrap();
        kept.keep().unwrap();
        fs::write(removed.path().join("file"), "").unwrap();
        removed.remove().await.unwrap();
        drop(open());
        let left = temp.path().join(names(temp.path()).remove(0));
        assert_eq!((names(temp.path()).len(), left), (1, path.clone()));
        assert_eq!(names(&path), ["file", KEEP]);
    }

    /// Many start at once and sweep while others are between creating and locking.
    #[test]
    fn nobody_loses_a_directory_in_use() {
        let temp = tempfile::tempdir().unwrap();
        std::thread::scope(|threads| {
            for _ in 0..8 {
                threads.spawn(|| {
                    for _ in 0..50 {
                        let dir = WorkDir::open(Some(temp.path())).unwrap();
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
