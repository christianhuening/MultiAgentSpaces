//! Copying and comparing checkouts, which hold only directories and plain files.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use mas_trust::Digest;

/// Copies a directory to `dest`, which must not exist.
pub(crate) fn copy_dir(src: &Path, dest: &Path) -> io::Result<()> {
    fs::create_dir(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// The files of a directory by relative path, with the digests of their contents. Kept in
/// memory, where the code under test cannot adjust it.
#[derive(Debug, Default)]
pub(crate) struct Contents(BTreeMap<PathBuf, Digest>);

impl Contents {
    pub(crate) fn of(root: &Path) -> io::Result<Self> {
        let mut contents = Contents::default();
        contents.add(root, Path::new(""))?;
        Ok(contents)
    }

    fn add(&mut self, root: &Path, below: &Path) -> io::Result<()> {
        for entry in fs::read_dir(root.join(below))? {
            let entry = entry?;
            let path = below.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                self.add(root, &path)?;
            } else {
                let digest = Digest::of_bytes(fs::read(entry.path())?);
                self.0.insert(path, digest);
            }
        }
        Ok(())
    }

    /// Whether all of them are in `dir`, unchanged. Further files do not matter: tests may
    /// write some.
    pub(crate) fn are_in(&self, dir: &Path) -> bool {
        self.0.iter().all(|(path, digest)| {
            let path = dir.join(path);
            fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
                && fs::read(&path).is_ok_and(|now| Digest::of_bytes(now) == *digest)
        })
    }
}

/// Removes whatever is at `path`, if anything.
pub(crate) fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_and_missing_files_are_noticed_and_new_ones_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::write(a.join("x"), "1").unwrap();
        fs::write(a.join("sub/y"), "2").unwrap();
        copy_dir(&a, &b).unwrap();
        fs::write(b.join("new"), "").unwrap();
        let contents = Contents::of(&a).unwrap();
        assert!(contents.are_in(&b));
        fs::write(b.join("sub/y"), "3").unwrap();
        assert!(!contents.are_in(&b));
        fs::remove_dir_all(b.join("sub")).unwrap();
        assert!(!contents.are_in(&b));
    }
}
