//! Copying and comparing checkouts. Links in them are never followed.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, PermissionsExt};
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

/// A short text that is another one if there is any difference between checkouts. A path that has it
/// is used again only for the same content. That matters for what is kept from one run to the next:
/// Go's build cache knows packages by their path, but does not notice all that has changed below it,
/// such as C headers in other directories, or files that are left out on this system, which vet reads.
pub(crate) fn content(dirs: &[&Path]) -> io::Result<String> {
    let mut found = Vec::new();
    for dir in dirs {
        let mut entries = Vec::new();
        add_content(dir, Path::new(""), &mut entries)?;
        entries.sort();
        found.push(Digest::of_bytes(entries.concat()));
    }
    let all: String = found.iter().map(Digest::as_str).collect();
    Ok(Digest::of_bytes(all).hex()[..10].to_owned())
}

fn add_content(root: &Path, below: &Path, found: &mut Vec<Vec<u8>>) -> io::Result<()> {
    for entry in fs::read_dir(root.join(below))? {
        let entry = entry?;
        let (path, kind) = (below.join(entry.file_name()), entry.file_type()?);
        let (kind, content) = if kind.is_dir() {
            add_content(root, &path, found)?;
            ("dir", Digest::of_bytes(""))
        } else if kind.is_symlink() {
            let target = fs::read_link(entry.path())?;
            ("link", Digest::of_bytes(target.as_os_str().as_bytes()))
        } else {
            let runs = entry.metadata()?.permissions().mode() & 0o111 != 0;
            let content = Digest::of_bytes(fs::read(entry.path())?);
            (if runs { "program" } else { "file" }, content)
        };
        let mut line = path.into_os_string().into_vec();
        line.push(0);
        line.extend_from_slice(kind.as_bytes());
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
    fn whatever_is_different_makes_another_content() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(a.join("sub")).unwrap();
        for file in ["go.mod", "a.go", "a_windows.go", "sub/a.h"] {
            fs::write(a.join(file), "1").unwrap();
        }
        symlink("a.go", a.join("link")).unwrap();
        let of = |dir: &Path| content(&[dir]).unwrap();
        copy_dir(&a, &b).unwrap();
        assert_eq!(of(&a), of(&b));
        let mode =
            |mode| move |path: &Path| fs::set_permissions(path, PermissionsExt::from_mode(mode));
        type Change<'a> = &'a dyn Fn(&Path) -> io::Result<()>;
        let changes: [(&str, Change<'_>); 8] = [
            ("go.mod", &|path| fs::write(path, "2")),
            ("a.go", &|path| fs::write(path, "2")),
            ("a_windows.go", &|path| fs::write(path, "2")),
            ("sub/a.h", &|path| fs::write(path, "2")),
            ("a.go", &mode(0o755)),
            ("a.go", &|path| {
                fs::rename(path, path.with_file_name("b.go"))
            }),
            ("empty", &|path| fs::create_dir(path)),
            ("link", &|path| {
                fs::remove_file(path).and_then(|()| symlink("sub", path))
            }),
        ];
        for (n, (path, change)) in changes.iter().enumerate() {
            let c = dir.path().join(n.to_string());
            copy_dir(&a, &c).unwrap();
            change(&c.join(path)).unwrap();
            assert_ne!(of(&a), of(&c), "{n} {path}");
        }
        // Which is which counts as well.
        fs::write(b.join("a.go"), "2").unwrap();
        assert_ne!(content(&[&a, &b]).unwrap(), content(&[&b, &a]).unwrap());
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
