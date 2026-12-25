//! Digests and archives of test directories.
//!
//! The tree digest of section 11.1 is made concrete as follows. The files of the tree are
//! listed by path relative to its root, `/`-separated and sorted by the paths' UTF-8
//! bytes. For each, a line is hashed:
//!
//! ```text
//! <path> NUL <sha256 of the content, 64 lowercase hex digits> LF
//! ```
//!
//! Directories named `__pycache__` and files named `*.pyc` are left out. File modes and
//! empty directories do not count. Symbolic links and special files are errors, as are
//! paths that are not a valid [`RelPath`].
//!
//! Archives contain exactly what the digest covers: equal digests give equal archives, and
//! [`unpack_archive`] refuses what the digest would not notice.
//!
//! All functions block; call them from `spawn_blocking` for large trees.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use mas_trust::Digest;
use sha2::{Digest as _, Sha256};

use crate::RelPath;

/// Longest path, in bytes, accepted from an archive, and longest single name in it. What
/// file systems could not store must be refused before anything is written.
pub(crate) const MAX_PATH_BYTES: usize = 2048;
const MAX_COMPONENT_BYTES: usize = 255;

/// The name of the directories with Python's bytecode.
pub(crate) const BYTECODE_DIR: &str = "__pycache__";

/// Why a tree or an archive was refused.
#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    /// Reading or writing failed.
    #[error("{path}: {source}")]
    Io {
        /// The file or directory.
        path: String,
        /// The cause.
        source: io::Error,
    },
    /// Symbolic links, hard links, devices and the like are not allowed.
    #[error(
        "{path:?} is neither a file nor a directory. Symbolic links are not allowed there: put a \
         copy of what it leads to in its place"
    )]
    NotAFile {
        /// The entry.
        path: String,
    },
    /// Something in a checkout is a link, where files are to be put or taken away. Those would
    /// not be the checkout's own.
    #[error("{path} is a symbolic link, and nothing is put or taken away where one leads")]
    LinkInTheWay {
        /// The link.
        path: String,
    },
    /// The path is absolute, leaves the tree or is otherwise unusable.
    #[error("path {path:?} is not allowed: {why}")]
    BadPath {
        /// The path, lossily decoded.
        path: String,
        /// The rule it breaks.
        why: &'static str,
    },
    /// The archive cannot be read.
    #[error("malformed archive: {0}")]
    Archive(String),
}

pub(crate) fn io_error(path: &Path) -> impl FnOnce(io::Error) -> TreeError + '_ {
    move |source| TreeError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Whether a path is left out of tree digests: below a `__pycache__` directory, or a
/// `*.pyc` file.
pub(crate) fn is_ignored(path: &str) -> bool {
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path));
    name.ends_with(".pyc") || dirs.split('/').any(|c| c == BYTECODE_DIR)
}

/// The files of a tree with their relative paths, sorted.
pub(crate) fn list(root: &Path) -> Result<Vec<(String, PathBuf)>, TreeError> {
    let mut files = Vec::new();
    let mut dirs = vec![(String::new(), root.to_owned())];
    while let Some((prefix, dir)) = dirs.pop() {
        // The root is looked at as well: it may come from a repository.
        let meta = fs::symlink_metadata(&dir).map_err(io_error(&dir))?;
        if !meta.is_dir() {
            return Err(TreeError::NotAFile {
                path: dir.display().to_string(),
            });
        }
        for entry in fs::read_dir(&dir).map_err(io_error(&dir))? {
            let entry = entry.map_err(io_error(&dir))?;
            let name = entry.file_name();
            let bad = |why| TreeError::BadPath {
                path: format!("{prefix}{}", name.to_string_lossy()),
                why,
            };
            let rel = format!("{prefix}{}", name.to_str().ok_or(bad("not UTF-8"))?);
            RelPath::new(rel.as_str()).map_err(|e| bad(e.why))?;
            let file_type = entry.file_type().map_err(io_error(&entry.path()))?;
            if file_type.is_dir() {
                if name != BYTECODE_DIR {
                    dirs.push((format!("{rel}/"), entry.path()));
                }
            } else if !file_type.is_file() {
                return Err(TreeError::NotAFile { path: rel });
            } else if !is_ignored(&rel) {
                files.push((rel, entry.path()));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// The digest of a directory's content: sha256 over a line
/// `<path> NUL <hex sha256 of content> LF` per file, sorted by path, leaving out
/// `__pycache__/` and `*.pyc`. Symbolic links and special files are errors. File modes and
/// empty directories do not count. Blocks; use `spawn_blocking` for large trees.
pub fn tree_digest(dir: &Path) -> Result<Digest, TreeError> {
    let mut lines = Vec::new();
    for (rel, path) in list(dir)? {
        let mut hasher = Sha256::new();
        let mut file = File::open(&path).map_err(io_error(&path))?;
        io::copy(&mut file, &mut hasher).map_err(io_error(&path))?;
        lines.extend_from_slice(rel.as_bytes());
        lines.push(0);
        lines.extend_from_slice(hex::encode(hasher.finalize()).as_bytes());
        lines.push(b'\n');
    }
    Ok(Digest::of_bytes(lines))
}

/// Packs a directory into a tar archive that depends only on what [`tree_digest`] covers:
/// sorted files with mode 0644, no owners, no times.
pub fn pack_dir(dir: &Path) -> Result<Vec<u8>, TreeError> {
    let mut builder = tar::Builder::new(Vec::new());
    for (rel, path) in list(dir)? {
        let content = fs::read(&path).map_err(io_error(&path))?;
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_size(content.len() as u64);
        builder
            .append_data(&mut header, &rel, content.as_slice())
            .map_err(io_error(&path))?;
    }
    builder.into_inner().map_err(io_error(dir))
}

/// Unpacks an archive into `dest`, which must be empty or not exist. The whole archive is
/// checked first, so nothing is written if any entry is refused: links, devices, absolute
/// paths, paths with `..`, duplicates, files below other files, names over 255 and paths
/// over 2048 bytes, and files [`tree_digest`] would not notice. Modes, owners and times in
/// the archive are disregarded. [`TreeError::Io`] is about `dest`, never about the
/// archive.
pub fn unpack_archive(archive: &[u8], dest: &Path) -> Result<(), TreeError> {
    let malformed = |e: io::Error| TreeError::Archive(e.to_string());
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen = BTreeSet::new();

    for entry in tar::Archive::new(archive).entries().map_err(malformed)? {
        let mut entry = entry.map_err(malformed)?;
        let raw = entry.path_bytes().into_owned();
        let path = String::from_utf8_lossy(&raw).into_owned();
        let bad = |why| TreeError::BadPath {
            path: path.clone(),
            why,
        };
        let is_dir = match entry.header().entry_type() {
            tar::EntryType::Regular => false,
            tar::EntryType::Directory => true,
            _ => return Err(TreeError::NotAFile { path }),
        };
        let rel = std::str::from_utf8(&raw).map_err(|_| bad("not UTF-8"))?;
        let rel = if is_dir {
            rel.strip_suffix('/').unwrap_or(rel)
        } else {
            rel
        };
        RelPath::new(rel).map_err(|e| bad(e.why))?;
        if rel.len() > MAX_PATH_BYTES || rel.split('/').any(|c| c.len() > MAX_COMPONENT_BYTES) {
            return Err(bad("is too long"));
        }
        if is_dir {
            continue;
        }
        if is_ignored(rel) {
            return Err(bad("tree digests do not cover it"));
        }
        if !seen.insert(rel.to_owned()) {
            return Err(bad("occurs twice"));
        }
        let mut content = Vec::new();
        entry.read_to_end(&mut content).map_err(malformed)?;
        if content.len() as u64 != entry.size() {
            return Err(TreeError::Archive("is truncated".into()));
        }
        files.push((rel.to_owned(), content));
    }
    for path in &seen {
        if path
            .match_indices('/')
            .any(|(i, _)| seen.contains(&path[..i]))
        {
            return Err(TreeError::BadPath {
                path: path.clone(),
                why: "is below another file",
            });
        }
    }

    prepare_empty_dir(dest).map_err(io_error(dest))?;
    for (rel, content) in files {
        write_new(dest, &rel, &content, false)?;
    }
    Ok(())
}

/// Creates `dir`, or accepts it if it is an empty directory.
pub(crate) fn prepare_empty_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    if fs::read_dir(dir)?.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "directory is not empty",
        ));
    }
    Ok(())
}

/// The directory `below` of the one at `root`, made if it is not there. Fails if one on the way is a
/// link: that could lead anywhere.
pub(crate) fn make_dirs(root: &Path, below: &str) -> Result<PathBuf, TreeError> {
    let mut dir = root.to_owned();
    for name in below.split('/').filter(|name| !name.is_empty()) {
        dir.push(name);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(meta) if meta.is_symlink() => {
                let path = dir.display().to_string();
                return Err(TreeError::LinkInTheWay { path });
            }
            // This fails if something else is there.
            _ => fs::create_dir(&dir).map_err(io_error(&dir))?,
        }
    }
    Ok(dir)
}

/// Writes a file at `path` below `root`, where nothing must be yet, and makes the directories above
/// it.
pub(crate) fn write_new(
    root: &Path,
    path: &str,
    content: &[u8],
    executable: bool,
) -> Result<(), TreeError> {
    let (above, name) = path.rsplit_once('/').unwrap_or(("", path));
    let path = make_dirs(root, above)?.join(name);
    let mut options = File::options();
    // Does not follow a link either.
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, if executable { 0o755 } else { 0o644 });
    #[cfg(not(unix))]
    let _ = executable;
    let file = options.open(&path);
    file.and_then(|mut file| io::Write::write_all(&mut file, content))
        .map_err(io_error(&path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (rel, content) in files {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), files);
        dir
    }

    #[test]
    fn digest_has_the_documented_form() {
        let dir = tree(&[("b.py", "B"), ("a/x.py", "X"), ("a.py", "A")]);
        let line = |p: &str, c: &str| format!("{p}\0{}\n", Digest::of_bytes(c).hex());
        // "a.py" sorts before "a/x.py": '.' is below '/'.
        let want = line("a.py", "A") + &line("a/x.py", "X") + &line("b.py", "B");
        assert_eq!(tree_digest(dir.path()).unwrap(), Digest::of_bytes(want));
    }

    #[test]
    fn digest_and_archive_ignore_creation_order_modes_and_bytecode() {
        let a = tree(&[("t/one.py", "1"), ("two.py", "2")]);
        let b = tree(&[
            ("two.py", "2"),
            ("__pycache__/two.cpython.pyc", "x"),
            ("t/__pycache__/deep/any", "x"),
            ("t/stale.pyc", "x"),
            ("t/one.py", "1"),
        ]);
        fs::create_dir(b.path().join("empty")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = b.path().join("two.py");
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            tree_digest(a.path()).unwrap(),
            tree_digest(b.path()).unwrap()
        );
        assert_eq!(pack_dir(a.path()).unwrap(), pack_dir(b.path()).unwrap());

        for change in [
            ("two.py", "3"),
            ("new.py", ""),
            ("dir.pyc/x.py", "a directory named *.pyc is not bytecode"),
        ] {
            let c = tree(&[("t/one.py", "1"), ("two.py", "2")]);
            write(c.path(), &[change]);
            assert_ne!(
                tree_digest(a.path()).unwrap(),
                tree_digest(c.path()).unwrap(),
                "{change:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_rejected_not_followed() {
        use std::os::unix::fs::symlink;
        let target = tree(&[("x.py", "x")]);
        for name in ["link", "link.pyc", "__pycache__"] {
            let dir = tree(&[("a.py", "a")]);
            symlink(target.path(), dir.path().join(name)).unwrap();
            assert!(matches!(
                tree_digest(dir.path()),
                Err(TreeError::NotAFile { .. })
            ));
            assert!(pack_dir(dir.path()).is_err());
        }
        // The root itself.
        let dir = tree(&[]);
        let root = dir.path().join("tests");
        symlink(target.path(), &root).unwrap();
        assert!(tree_digest(&root).is_err());
    }

    #[test]
    fn archives_round_trip() {
        let long = format!("{}/{}.py", "d".repeat(120), "f".repeat(120));
        let src = tree(&[("a.py", "A"), (&long, "L"), ("ü/empty", "")]);
        let archive = pack_dir(src.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("kit");
        unpack_archive(&archive, &dest).unwrap();
        assert_eq!(
            tree_digest(src.path()).unwrap(),
            tree_digest(&dest).unwrap()
        );
        assert_eq!(pack_dir(&dest).unwrap(), archive);
        // Not into a directory that has something in it.
        assert!(unpack_archive(&archive, &dest).is_err());
    }

    /// An archive with one harmless entry followed by a raw one; `set_path` would refuse
    /// the names wanted here.
    fn hostile(kind: tar::EntryType, name: &str, link: &str) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        let mut ok = tar::Header::new_gnu();
        ok.set_size(0);
        b.append_data(&mut ok, "ok.py", io::empty()).unwrap();
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        h.set_entry_type(kind);
        h.set_size(0);
        h.set_cksum();
        b.append(&h, io::empty()).unwrap();
        b.into_inner().unwrap()
    }

    #[test]
    fn unpack_refusals() {
        use tar::EntryType::*;
        let cases = [
            (Regular, "/etc/evil", ""),
            (Regular, "../evil", ""),
            (Regular, "a/../../evil", ""),
            (Directory, "../evil/", ""),
            (Directory, "/evil/", ""),
            (Regular, "./a", ""),
            (Regular, ".git/config", ""),
            (Regular, "a\nb", ""),
            (Regular, "ok.py", ""),
            (Regular, "evil.pyc", ""),
            (Regular, "__pycache__/evil", ""),
            (Symlink, "link", "/etc"),
            (Link, "hard", "ok.py"),
            (Char, "null", ""),
            (Block, "disk", ""),
            (Fifo, "pipe", ""),
            (XGlobalHeader, "g", ""),
        ];
        for (kind, name, link) in cases {
            let out = tempfile::tempdir().unwrap();
            let dest = out.path().join("kit");
            let result = unpack_archive(&hostile(kind, name, link), &dest);
            assert!(result.is_err(), "{kind:?} {name:?}");
            assert!(!dest.exists(), "{kind:?} {name:?} wrote something");
        }
        let out = tempfile::tempdir().unwrap();
        unpack_archive(&hostile(Regular, "fine", ""), out.path()).unwrap();
    }

    #[test]
    fn nothing_is_written_of_an_archive_that_cannot_be_written_whole() {
        let archive = |names: &[&str]| {
            let mut b = tar::Builder::new(Vec::new());
            for name in names {
                let mut h = tar::Header::new_gnu();
                h.set_size(0);
                b.append_data(&mut h, name, io::empty()).unwrap();
            }
            b.into_inner().unwrap()
        };
        let long_name = "n".repeat(256);
        let long_path = "d/".repeat(3000) + "f";
        for names in [
            &["ok", "a", "a/b"][..],
            &["ok", "a/b", "a"],
            &["ok", "a/b/c/d", "a.x", "a/b"],
            &["ok", &long_name],
            &["ok", &long_path],
        ] {
            let out = tempfile::tempdir().unwrap();
            let dest = out.path().join("kit");
            let result = unpack_archive(&archive(names), &dest);
            assert!(
                matches!(result, Err(TreeError::BadPath { .. })),
                "{result:?}"
            );
            assert!(!dest.exists(), "wrote something");
        }
        // Names that merely start alike do not conflict.
        let out = tempfile::tempdir().unwrap();
        unpack_archive(&archive(&["a", "a.b/c", "ab/c", "b/a", "b/ab"]), out.path()).unwrap();
    }

    #[test]
    fn damaged_archives_are_refused() {
        let src = tree(&[("a.py", &"A".repeat(2000))]);
        let archive = pack_dir(src.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        assert!(unpack_archive(&archive[..1024], out.path()).is_err());
        let mut flipped = archive;
        flipped[0] ^= 1;
        assert!(unpack_archive(&flipped, out.path()).is_err());
    }
}
