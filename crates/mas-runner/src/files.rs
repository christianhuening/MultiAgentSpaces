//! Copying and comparing checkouts. Links in them are never followed.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use mas_trust::Digest;
use mas_vocab::TestFiles;

/// Copies a checkout to `dest`, which must not exist. A link stays the same link.
pub(crate) fn copy_dir(src: &Path, dest: &Path) -> io::Result<()> {
    fs::create_dir(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let (from, to) = (entry.path(), dest.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir(&from, &to)?;
        } else if kind.is_symlink() {
            symlink(fs::read_link(&from)?, to)?;
        } else if kind.is_file() {
            fs::copy(from, to)?;
        } else {
            let why = format!("{} is neither a file nor a directory", from.display());
            return Err(io::Error::other(why));
        }
    }
    Ok(())
}

/// A short text that is another one if a checkout differs in something else than files in Go, which
/// Go's build cache may not notice: it looks at a package's Go files and at what is beside them, but
/// not at the headers and libraries that C takes from other directories. If the path depends on this,
/// a package is never taken for the one of another commit.
pub(crate) fn besides_go(dir: &Path) -> io::Result<String> {
    let mut found = Vec::new();
    add_besides_go(dir, Path::new(""), &mut found)?;
    found.sort();
    Ok(Digest::of_bytes(found.concat()).hex()[..6].to_owned())
}

fn add_besides_go(root: &Path, below: &Path, found: &mut Vec<Vec<u8>>) -> io::Result<()> {
    for entry in fs::read_dir(root.join(below))? {
        let entry = entry?;
        let (path, kind) = (below.join(entry.file_name()), entry.file_type()?);
        let is = |name: &str| path.file_name().is_some_and(|n| n == name);
        let content = if kind.is_dir() {
            add_besides_go(root, &path, found)?;
            continue;
        } else if kind.is_symlink() {
            Digest::of_bytes(fs::read_link(entry.path())?.as_os_str().as_bytes())
        } else if kind.is_file()
            && path.extension().map_or(true, |e| e != "go")
            // The go command reads these each time. They change with most changes.
            && !["go.mod", "go.sum", "modules.txt"].into_iter().any(is)
        {
            Digest::of_bytes(fs::read(entry.path())?)
        } else {
            continue;
        };
        let mut line = path.into_os_string().into_vec();
        line.push(0);
        line.extend_from_slice(content.as_str().as_bytes());
        found.push(line);
    }
    Ok(())
}

/// The tests in a directory by relative path, with the digests of their contents. Kept in
/// memory, where the code under test cannot adjust it.
#[derive(Debug, Default)]
pub(crate) struct Contents(BTreeMap<PathBuf, Digest>);

impl Contents {
    /// Those of `tests` that are below `dir`, whether or not that has other files, too.
    pub(crate) fn of(tests: &TestFiles, dir: &Path) -> io::Result<Self> {
        let mut contents = Contents::default();
        contents.add(tests, dir, Path::new(""))?;
        Ok(contents)
    }

    fn add(&mut self, tests: &TestFiles, root: &Path, below: &Path) -> io::Result<()> {
        for entry in fs::read_dir(root.join(below))? {
            let entry = entry?;
            let path = below.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                self.add(tests, root, &path)?;
            } else if tests.selects(&path.to_string_lossy()) {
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

#[cfg(test)]
mod tests {
    use mas_vocab::{Framework, RepoDir};

    use super::*;

    /// As it is, so that a link within a checkout leads to something within the copy. What it leads
    /// to is not copied in its place, wherever that is.
    #[test]
    fn links_are_copied_as_links() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(a.join("sub/empty")).unwrap();
        fs::write(a.join("sub/file"), "1").unwrap();
        let links = [
            ("file", "sub/file"),
            ("dir", "sub"),
            ("sub/up", ".."),
            ("gone", "nothing"),
            ("sub/device", "/dev/zero"),
        ];
        for (link, target) in links {
            symlink(target, a.join(link)).unwrap();
        }
        copy_dir(&a, &b).unwrap();
        for (link, target) in links {
            assert_eq!(fs::read_link(b.join(link)).unwrap(), Path::new(target));
        }
        assert!(b.join("sub/empty").is_dir());
        fs::write(b.join("file"), "2").unwrap();
        assert_eq!(fs::read(a.join("sub/file")).unwrap(), b"1");
        assert_eq!(fs::read(b.join("sub/file")).unwrap(), b"2");

        // Nobody writes to the other end of a FIFO.
        let fifo = std::process::Command::new("mkfifo")
            .arg(a.join("fifo"))
            .status();
        assert!(fifo.unwrap().success());
        assert!(copy_dir(&a, &dir.path().join("c")).is_err());
    }

    #[test]
    fn changed_and_missing_files_are_noticed_and_new_ones_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::write(a.join("x"), "1").unwrap();
        fs::write(a.join("sub/y"), "2").unwrap();
        copy_dir(&a, &b).unwrap();
        fs::write(b.join("new"), "").unwrap();
        let tests = RepoDir::new("tests").unwrap();
        let tests = TestFiles::new(Framework::PythonUnittest, tests).unwrap();
        let contents = Contents::of(&tests, &a).unwrap();
        assert!(contents.are_in(&b));
        fs::write(b.join("sub/y"), "3").unwrap();
        assert!(!contents.are_in(&b));
        fs::remove_dir_all(b.join("sub")).unwrap();
        assert!(!contents.are_in(&b));

        // Those that are no tests do not matter either.
        let tests = TestFiles::new(Framework::GoTest, RepoDir::new(".").unwrap()).unwrap();
        fs::write(a.join("sub/y_test.go"), "").unwrap();
        let contents = Contents::of(&tests, &a).unwrap();
        fs::remove_file(a.join("x")).unwrap();
        assert!(contents.are_in(&a));
        fs::remove_file(a.join("sub/y_test.go")).unwrap();
        assert!(!contents.are_in(&a));
    }
}
