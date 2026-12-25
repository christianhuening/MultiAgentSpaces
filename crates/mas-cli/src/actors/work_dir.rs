//! The directories in which actors and the demo work, and what becomes of them after a
//! crash.

use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::fcntl::{Flock, FlockArg};
use nix::unistd::geteuid;

use crate::files::{create_private_dir, private_temp_dir};
use crate::{Error, Result};

/// Beginning of the names. Whatever is called like this and not locked is rubbish. What else the
/// name could say would only make it longer, and tests in Go need short paths for their sockets.
const PREFIX: &str = "mas-actor-";
/// So many are numbered. If there are more at the same time, which would be strange, the names of
/// the others are random.
const NUMBERED: u32 = 100;
/// A file with this name in one says that it is not rubbish.
const KEEP: &str = "keep";
/// How long to try to remove one.
const REMOVAL: Duration = Duration::from_secs(5);

/// A directory that nobody else can enter, for what one process works on. It is removed
/// when this is dropped. If the process is killed before, the next actor that is started
/// with the same parent directory removes it.
///
/// It has the first name that is free, so that an actor which is started again usually finds itself
/// in the same place: Go's build cache knows the packages in `vendor` by their path, and would
/// otherwise have to compile, and to keep, all of them once more.
#[derive(Debug)]
pub struct WorkDir {
    path: PathBuf,
    /// Held until the directory is gone.
    lock: Flock<File>,
    keep: bool,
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
        for n in 0..NUMBERED {
            let path = parent.join(format!("{PREFIX}{n:02}"));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                // Somebody works there, or it is something else, or somebody else's.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::io(&path)(e)),
            }
            if let Some(dir) = Self::claim(path)? {
                return Ok(dir);
            }
        }
        loop {
            let path = private_temp_dir(Some(&parent), PREFIX)?.keep();
            if let Some(dir) = Self::claim(path)? {
                return Ok(dir);
            }
        }
    }

    /// Locks a directory that was just made. Without the lock, somebody else is sweeping and has
    /// been faster, and by now the name may be that of somebody else's directory.
    fn claim(path: PathBuf) -> Result<Option<Self>> {
        let lock = match lock(&path) {
            Ok(Some(lock)) => lock,
            Ok(None) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(Error::io(&path)(e)),
        };
        let own = lock.metadata().map_err(Error::io(&path))?.uid() == geteuid().as_raw();
        let mut entries = fs::read_dir(&path).map_err(Error::io(&path))?;
        Ok((own && entries.next().is_none()).then_some(WorkDir {
            path,
            lock,
            keep: false,
        }))
    }

    /// How long the path of one below `parent` can be.
    pub fn length_below(parent: &Path) -> usize {
        // tempfile adds six characters.
        parent.join(PREFIX).as_os_str().len() + 6
    }

    /// Where it is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes it, and says so if that is impossible. Processes that were killed a moment
    /// ago may still put something into it, so this is tried for a while.
    pub async fn remove(self) -> Result<()> {
        let begun = Instant::now();
        while self.is_there() {
            match fs::remove_dir_all(&self.path) {
                Err(e) if begun.elapsed() > REMOVAL => return Err(Error::io(&self.path)(e)),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                Ok(()) => {}
            }
        }
        Ok(())
    }

    /// Whether what has this name is still this directory. If somebody has removed it, an actor
    /// started since has the name.
    fn is_there(&self) -> bool {
        is_at(&self.lock, &self.path).unwrap_or(false)
    }

    /// Leaves it where it is, also when others clean up.
    pub fn keep(mut self) -> Result<()> {
        self.keep = true;
        // Before the lock is given up.
        fs::write(self.path.join(KEEP), "").map_err(Error::io(&self.path))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if !self.keep && self.is_there() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Locks a directory, unless somebody else has it or it is gone. The system gives the lock
/// up when the process ends, however it does.
fn lock(path: &Path) -> std::io::Result<Option<Flock<File>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let lock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => lock,
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => return Ok(None),
        Err((_, e)) => return Err(e.into()),
    };
    // By now the name may be free, or that of something else, or it was a symbolic link.
    Ok(is_at(&lock, path)?.then_some(lock))
}

/// Whether a file that was opened is the directory at this path.
fn is_at(file: &File, path: &Path) -> std::io::Result<bool> {
    let named = match fs::symlink_metadata(path) {
        Ok(named) => named,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let opened = file.metadata()?;
    Ok(named.is_dir() && (named.dev(), named.ino()) == (opened.dev(), opened.ino()))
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
        assert!(length <= WorkDir::length_below(&parent));
        fs::write(dir.path().join("file"), "").unwrap();
        drop(dir);
        assert_eq!(names(&parent), Vec::<String>::new());
    }

    /// Go's build cache knows what it has compiled below a directory by its path.
    #[tokio::test]
    async fn the_next_one_has_the_same_path_and_two_never_have() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path();
        let open = || WorkDir::open(Some(parent)).unwrap();
        let name = |dir: &WorkDir| dir.path().file_name().unwrap().to_str().unwrap().to_owned();
        let (first, second) = (open(), open());
        assert_eq!(
            [name(&first), name(&second)],
            ["mas-actor-00", "mas-actor-01"]
        );
        first.remove().await.unwrap();
        let again = open();
        assert_eq!(name(&again), "mas-actor-00");
        drop((again, second));
        // Whoever was killed leaves one with files in it.
        fs::create_dir(parent.join("mas-actor-00")).unwrap();
        fs::write(parent.join("mas-actor-00/file"), "").unwrap();
        let after = open();
        assert_eq!(name(&after), "mas-actor-00");
        assert_eq!(names(after.path()), Vec::<String>::new());
        drop(after);

        // What cannot be removed is left alone, and so is what is no directory.
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, parent.join("mas-actor-00")).unwrap();
        fs::write(parent.join("mas-actor-01"), "").unwrap();
        for n in 2..100 {
            fs::create_dir(parent.join(format!("mas-actor-{n:02}"))).unwrap();
            fs::write(parent.join(format!("mas-actor-{n:02}/keep")), "").unwrap();
        }
        let (one, two) = (open(), open());
        assert_ne!(one.path(), two.path());
        for dir in [&one, &two] {
            assert_eq!(dir.path().as_os_str().len(), WorkDir::length_below(parent));
            assert_eq!(names(dir.path()), Vec::<String>::new());
        }
        assert_eq!(names(&other), Vec::<String>::new());
    }

    /// Somebody has removed it by hand, and the next actor has one with the same name.
    #[tokio::test]
    async fn the_directory_of_a_successor_is_left_alone() {
        let temp = tempfile::tempdir().unwrap();
        let open = || WorkDir::open(Some(temp.path())).unwrap();
        for by_drop in [true, false] {
            let old = open();
            fs::remove_dir_all(old.path()).unwrap();
            let new = open();
            assert_eq!(old.path(), new.path());
            match by_drop {
                true => drop(old),
                false => old.remove().await.unwrap(),
            }
            assert!(new.path().is_dir());
        }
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
