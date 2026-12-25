//! What an agent leaves in its workspace, and getting rid of it. All functions block.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{self, BufRead, Read};
use std::path::{Component, Path, PathBuf};

use tempfile::TempDir;

use crate::secrets::contains;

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

/// Whether a file is what the go command leaves where it is run: a program it has built, or a
/// record of what the tests cover. Such files have any name, so the content decides.
fn is_go_output(path: &Path) -> io::Result<bool> {
    // Opening something else could take for ever.
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(false);
    }
    let mut file = io::BufReader::new(fs::File::open(path)?);
    let head = file.fill_buf()?;
    if !is_program(head) {
        return Ok(is_coverage(head));
    }
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    // In front of what "go version" tells about a program.
    Ok(contains(&content, b"\xff Go buildinf:"))
}

/// Of Linux and most others, of macOS, or of Windows.
fn is_program(head: &[u8]) -> bool {
    let magic: [&[u8]; 4] = [b"\x7fELF", b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe", b"MZ"];
    magic.iter().any(|m| head.starts_with(m))
}

/// `mode: set` or the like, and then lines like `example.com/x/y.go:12.3,14.5 2 1`.
fn is_coverage(head: &[u8]) -> bool {
    let mut lines = head.split(|b| *b == b'\n').map(String::from_utf8_lossy);
    let mode = lines.next().unwrap_or_default();
    let block = lines.next().unwrap_or_default();
    let is_block = block.rsplit_once(".go:").is_some_and(|(_, at)| {
        let numbers: Vec<&str> = at.split(['.', ',', ' ']).collect();
        numbers.len() == 6 && numbers.iter().all(|n| n.parse::<u32>().is_ok())
    });
    is_block && ["mode: set", "mode: count", "mode: atomic"].contains(&&*mode)
}

/// Whether a go.work in the directory `dir` of the workspace uses something outside, such as
/// the provider's checkout. Nobody else could build a repository that has it, and the tests
/// would not show that, since they are run without it.
fn leads_out(go_work: &str, dir: &Path) -> bool {
    let code = go_work.lines().map(|l| l.split("//").next().unwrap_or(l));
    let mut words = code.flat_map(str::split_whitespace);
    words.any(|word| {
        let path = dir.join(word.trim_matches(['"', '`']));
        let depth = path
            .components()
            .try_fold(0usize, |depth, part| match part {
                Component::Normal(_) => Some(depth + 1),
                Component::CurDir => Some(depth),
                Component::ParentDir => depth.checked_sub(1),
                Component::RootDir | Component::Prefix(_) => None,
            });
        depth.is_none()
    })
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

/// Deletes the junk that was not there at the beginning. Of what Go leaves behind, that is
/// only what cannot be meant for others: anything else that is new stays.
pub(crate) fn remove_junk(workspace: &Path, before: &Contents) -> io::Result<()> {
    if !fs::symlink_metadata(workspace)?.is_dir() {
        return Err(io::Error::other("the workspace is no directory any more"));
    }
    let now = contents(workspace)?;
    for path in now.junk.difference(&before.junk) {
        if fs::symlink_metadata(path)?.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    let is_new = |path: &str| now.paths.contains(path) && !before.paths.contains(path);
    for relative in now.paths.iter().filter(|p| is_new(p)) {
        let path = workspace.join(relative);
        // What cannot be read stays, for git to complain about.
        if is_go_output(&path).unwrap_or(false) {
            fs::remove_file(&path)?;
        }
        let (dir, name) = relative.rsplit_once('/').unwrap_or(("", relative));
        if name == "go.work" {
            let text = fs::read_to_string(&path).unwrap_or_default();
            if leads_out(&text, Path::new(dir)) {
                fs::remove_file(&path)?;
                let sum = format!("{relative}.sum");
                if is_new(&sum) {
                    fs::remove_file(workspace.join(sum))?;
                }
            }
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

    /// Whatever the names say. The programs themselves are made by the tests with an agent.
    #[test]
    fn knows_what_go_leaves_behind() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, content: &[u8]| {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        let program = b"\x7fELF...\xff Go buildinf:\x08\x02...";
        let coverage = b"mode: set\nexample.com/x/y.go:3.24,5.2 1 0\n";
        let outside = b"go 1.24\n\nuse (\n\t.\n\t../../fixture\n)\n";
        let old: [(&str, &[u8]); 3] = [
            ("old", program),
            ("old.out", coverage),
            ("go.work", b"use ../x"),
        ];
        for (path, content) in old {
            write(path, content);
        }
        let before = contents(dir.path()).unwrap();
        let junk: [(&str, &[u8]); 5] = [
            ("main", program),
            ("bin/main.exe", b"MZ...\xff Go buildinf:"),
            ("c.txt", coverage),
            ("op/go.work", outside),
            ("op/go.work.sum", b"example.com/x v1.0.0 h1:x=\n"),
        ];
        let kept: [(&str, &[u8]); 7] = [
            ("tool", b"\x7fELF from C"),
            ("notes", b"\xff Go buildinf: is what programs contain"),
            ("mode.yaml", b"mode: set\n"),
            ("list", b"mode: set\nx.go:1\n"),
            ("a/go.work", b"use (\n\t.\n\t./x/../y // not ../../z\n)\n"),
            ("a/b/go.work", b"use ..\n"),
            ("a/go.work.sum", b""),
        ];
        for (path, content) in junk.iter().chain(&kept) {
            write(path, content);
        }
        remove_junk(dir.path(), &before).unwrap();
        for (path, _) in junk {
            assert!(!dir.path().join(path).exists(), "{path}");
        }
        for (path, _) in old.into_iter().chain(kept) {
            assert!(dir.path().join(path).exists(), "{path}");
        }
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
