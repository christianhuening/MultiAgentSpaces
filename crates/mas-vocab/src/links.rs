//! What a commit or a checkout has, and where the symbolic links in it lead.
//!
//! That is found out from the names alone, never by letting the file system follow a link: it
//! would follow one that leads out of the repository as well.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use crate::text::one_line;
use crate::tree::{io_error, make_dirs, TreeError, BYTECODE_DIR};

/// Most links on the way to one file. Linux follows no more either.
pub(crate) const MAX_LINKS: usize = 40;
/// Most names in the targets of these together. A repository can have very many links, and each is
/// followed.
const MAX_NAMES: usize = 400;
/// Longest target in bytes. Some systems store no more, and nobody needs that.
pub(crate) const MAX_TARGET: usize = 1000;

const ABSOLUTE: &str = "its target is an absolute path";
const OUTSIDE: &str = "it leads out of the repository";
const NOWHERE: &str = "there is nothing where it leads";
const IN_SUBMODULE: &str = "it leads into a submodule";
const IN_A_CIRCLE: &str = "it leads in a circle, or through too many other links";
/// Once the tests are put in, there can be a directory in the place of that other link. Going up
/// from there leads elsewhere, perhaps out of the checkout.
const UP_AGAIN: &str = "it leads through another link and up again from there";

/// What a checkout lacks of its repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Missing {
    /// The directories of submodules. They are there, but empty, as `git clone` leaves them.
    pub submodules: Vec<String>,
    /// The symbolic links that are not there.
    pub links: Vec<MissingLink>,
}

impl Missing {
    /// Whether nothing is missing.
    pub fn is_empty(&self) -> bool {
        self.submodules.is_empty() && self.links.is_empty()
    }
}

/// A symbolic link that is left out, since it does not lead to something in the same repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingLink {
    /// Its path in the repository.
    pub path: String,
    /// Where it should lead, as far as that is text.
    pub target: String,
    /// What is wrong with that, as a sentence about the link.
    pub why: &'static str,
}

/// Fit to be shown to people, whatever the repository has.
impl fmt::Display for MissingLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (path, target) = (one_line(&self.path), one_line(&self.target));
        write!(f, "{path} -> {target}: {}", self.why)
    }
}

/// What is at a path.
#[derive(Debug)]
pub(crate) enum Node<F> {
    File(F),
    /// The target can be anything.
    Link(Vec<u8>),
    Submodule,
    /// Commits have none.
    EmptyDir,
}

/// Where a link leads, by its path in the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    File(String),
    /// The root is the empty path.
    Dir(String),
}

/// What there is, by path. Directories are only named if they are empty.
#[derive(Debug)]
pub(crate) struct Nodes<F>(BTreeMap<String, Node<F>>);

impl<F> Default for Nodes<F> {
    fn default() -> Self {
        Nodes(BTreeMap::new())
    }
}

/// The directory that something is in.
pub(crate) fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The path of something in a directory.
pub(crate) fn join(dir: &str, name: &str) -> String {
    match dir {
        "" => name.to_owned(),
        dir => format!("{dir}/{name}"),
    }
}

impl<F> Nodes<F> {
    /// Fails if something else is in that place, with the rule that this breaks. A commit can be
    /// made to have a link and a directory of the same name: then files would be written to where
    /// the link leads.
    pub(crate) fn insert(&mut self, path: String, node: Node<F>) -> Result<(), &'static str> {
        if self.0.contains_key(&path) || self.has_below(&path) {
            return Err("occurs twice");
        }
        let mut above = path.rmatch_indices('/').map(|(at, _)| &path[..at]);
        if above.any(|dir| self.0.contains_key(dir)) {
            return Err("is below something that is no directory");
        }
        self.0.insert(path, node);
        Ok(())
    }

    pub(crate) fn get(&self, path: &str) -> Option<&Node<F>> {
        self.0.get(path)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &Node<F>)> {
        self.0.iter().map(|(path, node)| (path.as_str(), node))
    }

    /// All below a directory, with paths relative to it.
    pub(crate) fn below(&self, dir: &str) -> impl Iterator<Item = (&str, &Node<F>)> {
        let prefix = match dir {
            "" => String::new(),
            dir => format!("{dir}/"),
        };
        let from = (Bound::Included(prefix.as_str()), Bound::Unbounded);
        let from = self.0.range::<str, _>(from);
        from.map_while(move |(path, node)| Some((path.strip_prefix(&prefix)?, node)))
    }

    fn has_below(&self, dir: &str) -> bool {
        self.below(dir).next().is_some()
    }

    /// Whether there is a directory at this path itself, rather than a link to one.
    pub(crate) fn is_dir(&self, path: &str) -> bool {
        match self.get(path) {
            Some(Node::Submodule | Node::EmptyDir) => true,
            Some(Node::File(_) | Node::Link(_)) => false,
            None => path.is_empty() || self.has_below(path),
        }
    }

    /// Finds where the link at `path` leads, through others if need be. If that is not within the
    /// repository, says what is wrong.
    pub(crate) fn resolve(&self, path: &str) -> Result<Place, &'static str> {
        self.follow(path, &mut 0, &mut 0)
    }

    fn follow(
        &self,
        path: &str,
        links: &mut usize,
        names: &mut usize,
    ) -> Result<Place, &'static str> {
        *links += 1;
        if *links > MAX_LINKS {
            return Err(IN_A_CIRCLE);
        }
        let Some(Node::Link(target)) = self.get(path) else {
            return Err(NOWHERE);
        };
        let target = std::str::from_utf8(target).unwrap_or_default();
        if target.is_empty() || target.len() > MAX_TARGET {
            return Err(NOWHERE);
        }
        if target.starts_with('/') {
            return Err(ABSOLUTE);
        }
        let mut at = Place::Dir(parent(path).to_owned());
        // Where another link on the way has led to, if that was a directory.
        let mut entered = None;
        for name in target.split('/') {
            *names += 1;
            if *names > MAX_NAMES {
                return Err(IN_A_CIRCLE);
            }
            let Place::Dir(dir) = &at else {
                return Err(NOWHERE);
            };
            at = match name {
                "" | "." => continue,
                ".." if entered.as_ref() == Some(dir) => return Err(UP_AGAIN),
                ".." if dir.is_empty() => return Err(OUTSIDE),
                ".." => Place::Dir(parent(dir).to_owned()),
                name => {
                    let next = join(dir, name);
                    match self.get(&next) {
                        Some(Node::File(_)) => Place::File(next),
                        Some(Node::Link(_)) => {
                            let place = self.follow(&next, links, names)?;
                            if let Place::Dir(dir) = &place {
                                entered = Some(dir.clone());
                            }
                            place
                        }
                        None if matches!(self.get(dir), Some(Node::Submodule)) => {
                            return Err(IN_SUBMODULE);
                        }
                        None if !self.has_below(&next) => return Err(NOWHERE),
                        Some(Node::Submodule | Node::EmptyDir) | None => Place::Dir(next),
                    }
                }
            };
        }
        Ok(at)
    }

    /// Completes a checkout at `root` that has all files already: makes the empty directories, and
    /// the links that lead to something in it. Returns what is missing.
    ///
    /// The links come last, so that no file is written through one, however a file system compares
    /// names.
    pub(crate) fn complete(&self, root: &Path) -> Result<Missing, TreeError> {
        let mut missing = Missing::default();
        for (path, node) in self.iter() {
            if matches!(node, Node::Submodule | Node::EmptyDir) {
                make_dirs(root, path)?;
            }
            if matches!(node, Node::Submodule) {
                missing.submodules.push(path.to_owned());
            }
        }
        for (path, node) in self.iter() {
            let Node::Link(target) = node else {
                continue;
            };
            match (self.resolve(path), std::str::from_utf8(target)) {
                (Ok(_), Ok(target)) => {
                    make_dirs(root, parent(path))?;
                    let link = root.join(path);
                    make_link(target, &link).map_err(io_error(&link))?;
                }
                (found, _) => missing.links.push(MissingLink {
                    path: path.to_owned(),
                    target: String::from_utf8_lossy(target).into_owned(),
                    why: found.err().unwrap_or(NOWHERE),
                }),
            }
        }
        Ok(missing)
    }

    /// The first link that leads to something here, but to nothing in `later`, though it is still
    /// there.
    pub(crate) fn cut_off_in(&self, later: &Nodes<F>) -> Option<&str> {
        let links = self.iter().filter_map(|(path, node)| match node {
            Node::Link(_) => Some(path),
            _ => None,
        });
        let mut kept = links.filter(|path| matches!(later.get(path), Some(Node::Link(_))));
        kept.find(|path| self.resolve(path).is_ok() && later.resolve(path).is_err())
    }
}

/// A file of a checkout.
#[derive(Debug)]
pub(crate) struct Local {
    pub(crate) path: PathBuf,
    pub(crate) bytes: u64,
}

impl Nodes<Local> {
    /// What is in a checkout, or in somebody's working copy. The repository itself is left out, and
    /// a directory with one of its own is taken for a submodule.
    pub(crate) fn of_dir(root: &Path) -> Result<Self, TreeError> {
        let mut nodes = Nodes::default();
        let mut left = vec![(String::new(), root.to_owned())];
        while let Some((above, dir)) = left.pop() {
            let entries = fs::read_dir(&dir).map_err(io_error(&dir))?;
            let entries = entries.collect::<io::Result<Vec<_>>>();
            let entries = entries.map_err(io_error(&dir))?;
            let is_repository = entries.iter().any(|e| e.file_name() == ".git");
            if !above.is_empty() && is_repository {
                nodes.0.insert(above, Node::Submodule);
                continue;
            }
            if !above.is_empty() && entries.is_empty() {
                nodes.0.insert(above, Node::EmptyDir);
                continue;
            }
            for entry in entries {
                let (name, path) = (entry.file_name(), entry.path());
                if name == ".git" {
                    continue;
                }
                let Some(name) = name.to_str() else {
                    return Err(TreeError::BadPath {
                        path: path.display().to_string(),
                        why: "not UTF-8",
                    });
                };
                let at = join(&above, name);
                let meta = fs::symlink_metadata(&path).map_err(io_error(&path))?;
                let node = if meta.is_dir() {
                    left.push((at, path));
                    continue;
                } else if meta.is_symlink() {
                    let target = fs::read_link(&path).map_err(io_error(&path))?;
                    Node::Link(target.into_os_string().into_encoded_bytes())
                } else if meta.is_file() {
                    let bytes = meta.len();
                    Node::File(Local { path, bytes })
                } else {
                    return Err(TreeError::NotAFile {
                        path: path.display().to_string(),
                    });
                };
                nodes.0.insert(at, node);
            }
        }
        Ok(nodes)
    }
}

/// Copies somebody's working copy, with what is not committed, to `to`, which must not exist. The
/// result is like the export of a commit ([`crate::Git::export_commit`]): it has no `.git`,
/// submodules are empty, and only those symbolic links are there that lead to something in it.
/// Bytecode of Python is left out, too. Blocks.
pub fn copy_checkout(from: &Path, to: &Path) -> Result<Missing, TreeError> {
    let mut nodes = Nodes::of_dir(from)?;
    let is_bytecode = |path: &str| path.split('/').any(|name| name == BYTECODE_DIR);
    nodes.0.retain(|path, _| !is_bytecode(path));
    fs::create_dir(to).map_err(io_error(to))?;
    for (path, node) in nodes.iter() {
        if let Node::File(file) = node {
            make_dirs(to, parent(path))?;
            fs::copy(&file.path, to.join(path)).map_err(io_error(&file.path))?;
        }
    }
    nodes.complete(to)
}

#[cfg(unix)]
fn make_link(target: &str, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn make_link(_: &str, _: &Path) -> io::Result<()> {
    let why = "symbolic links cannot be made on this system";
    Err(io::Error::new(io::ErrorKind::Unsupported, why))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Paths that end in `/` are submodules, those with a target are links.
    fn nodes(entries: &[(&str, Option<&str>)]) -> Nodes<()> {
        let mut nodes = Nodes::default();
        for (path, target) in entries {
            let (path, node) = match (path.strip_suffix('/'), target) {
                (Some(path), _) => (path, Node::Submodule),
                (None, Some(target)) => (*path, Node::Link(target.as_bytes().to_vec())),
                (None, None) => (*path, Node::File(())),
            };
            nodes.insert(path.to_owned(), node).unwrap();
        }
        nodes
    }

    #[test]
    fn links_are_followed_by_name() {
        let [fine, winding, long] = [300, 450, 600].map(|n| "./".repeat(n) + "file");
        let tree = |target| {
            nodes(&[
                ("a/b/link", Some(target)),
                ("a/b/file", None),
                ("a/c/deep/file", None),
                ("file", None),
                ("sub/module/", None),
                ("to-dir", Some("a/c/deep")),
                ("to-file", Some("a/b/../b/file")),
                ("round/one", Some("two")),
                ("round/two", Some("../round/one")),
                ("gone", Some("a/nothing")),
                ("out", Some("../x")),
                ("abs", Some("/a")),
            ])
        };
        let file = |path: &str| Ok(Place::File(path.into()));
        let dir = |path: &str| Ok(Place::Dir(path.into()));
        for (target, leads) in [
            ("file", file("a/b/file")),
            ("./file", file("a/b/file")),
            (".././b//file", file("a/b/file")),
            ("../../file", file("file")),
            ("..", dir("a")),
            ("../../", dir("")),
            (".", dir("a/b")),
            ("../c/", dir("a/c")),
            ("../../sub/module", dir("sub/module")),
            ("../../to-dir", dir("a/c/deep")),
            ("../../to-dir/file", file("a/c/deep/file")),
            ("../../to-dir/../deep/file", Err(UP_AGAIN)),
            ("../../to-file", file("a/b/file")),
            ("../../to-file/x", Err(NOWHERE)),
            ("file/", Err(NOWHERE)),
            ("file/.", Err(NOWHERE)),
            ("file/../file", Err(NOWHERE)),
            ("nothing", Err(NOWHERE)),
            ("nothing/../file", Err(NOWHERE)),
            ("", Err(NOWHERE)),
            (&long, Err(NOWHERE)),
            (&winding, Err(IN_A_CIRCLE)),
            (&fine, file("a/b/file")),
            ("a\0/../file", Err(NOWHERE)),
            ("../../gone", Err(NOWHERE)),
            ("../../sub/module/x", Err(IN_SUBMODULE)),
            ("../../sub/module/x/../../..", Err(IN_SUBMODULE)),
            ("../../..", Err(OUTSIDE)),
            ("../../../repository/file", Err(OUTSIDE)),
            ("../../out", Err(OUTSIDE)),
            ("/a/b/file", Err(ABSOLUTE)),
            ("../../abs/b/file", Err(ABSOLUTE)),
            ("link", Err(IN_A_CIRCLE)),
            ("../../round/one", Err(IN_A_CIRCLE)),
        ] {
            assert_eq!(tree(target).resolve("a/b/link"), leads, "{target:?}");
        }
        // What is no text leads nowhere.
        let mut tree = nodes(&[("x", None)]);
        tree.insert("l".into(), Node::Link(vec![0xff])).unwrap();
        assert_eq!(tree.resolve("l"), Err(NOWHERE));
    }

    #[test]
    fn nothing_is_in_two_places() {
        let link = || Node::Link(b"x".to_vec());
        let mut tree = nodes(&[("a", Some("x")), ("d/f", None), ("s/", None)]);
        for path in ["a", "d", "s", "a/b", "a/b/c", "s/x", "d/f/x"] {
            assert!(tree.insert(path.into(), link()).is_err(), "{path}");
        }
        for path in ["a.b", "d/g", "sx/y"] {
            tree.insert(path.into(), link()).unwrap();
        }
    }

    #[test]
    fn tells_which_links_have_lost_what_they_led_to() {
        let before = nodes(&[
            ("a", None),
            ("dir/f", None),
            ("to-a", Some("a")),
            ("to-dir", Some("dir")),
            ("dangling", Some("nothing")),
        ]);
        let cut = |later: &[(&str, Option<&str>)]| {
            let later = nodes(later);
            before.cut_off_in(&later).map(str::to_owned)
        };
        let (to_a, to_dir) = (("to-a", Some("a")), ("to-dir", Some("dir")));
        assert_eq!(cut(&[to_a, to_dir, ("a", None), ("dir/g", None)]), None);
        assert_eq!(cut(&[to_dir, ("dir/f", None)]), None);
        assert_eq!(cut(&[to_a, ("dir/f", None)]).as_deref(), Some("to-a"));
        assert_eq!(cut(&[to_dir, ("a", None)]).as_deref(), Some("to-dir"));
        assert_eq!(cut(&[("dangling", Some("nothing"))]), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_working_copy_is_copied_like_an_export() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let temp = tempfile::tempdir().unwrap();
        let (from, to) = (temp.path().join("from"), temp.path().join("to"));
        for (path, text) in [
            ("repo/secret", "outside"),
            ("from/.git/config", ""),
            ("from/a/run.sh", "#!/bin/sh"),
            ("from/a/__pycache__/x.pyc", ""),
            ("from/hack/common/.git", "gitdir: elsewhere"),
            ("from/hack/common/build.sh", "of another repository"),
        ] {
            let path = temp.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::create_dir(from.join("empty")).unwrap();
        fs::set_permissions(from.join("a/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let secret = temp.path().join("repo/secret");
        for (link, target) in [
            ("run", "a/run.sh"),
            ("dir", "a"),
            ("out", "../repo/secret"),
            ("abs", secret.to_str().unwrap()),
            ("build.sh", "hack/common/build.sh"),
        ] {
            symlink(target, from.join(link)).unwrap();
        }
        let missing = copy_checkout(&from, &to).unwrap();
        assert_eq!(missing.submodules, ["hack/common"]);
        let links: Vec<_> = missing.links.iter().map(|l| (&*l.path, l.why)).collect();
        assert_eq!(
            links,
            [
                ("abs", ABSOLUTE),
                ("build.sh", IN_SUBMODULE),
                ("out", OUTSIDE)
            ]
        );
        let mut names: Vec<_> = fs::read_dir(&to)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["a", "dir", "empty", "hack", "run"]);
        assert_eq!(fs::read_dir(to.join("hack/common")).unwrap().count(), 0);
        assert_eq!(
            fs::read_link(to.join("run")).unwrap(),
            Path::new("a/run.sh")
        );
        let mode = fs::symlink_metadata(to.join("a/run.sh"))
            .unwrap()
            .permissions();
        assert_ne!(mode.mode() & 0o100, 0);
        assert!(!to.join("a/__pycache__").exists());

        // Nobody writes to the other end of a FIFO.
        let made = std::process::Command::new("mkfifo")
            .arg(from.join("fifo"))
            .status();
        assert!(made.unwrap().success());
        let refused = copy_checkout(&from, &temp.path().join("again"));
        assert!(matches!(refused, Err(TreeError::NotAFile { .. })));
    }

    #[test]
    fn what_is_missing_can_be_shown() {
        let link = MissingLink {
            path: "a\u{202e}b".into(),
            target: "/x\n\u{1b}[31m".into(),
            why: ABSOLUTE,
        };
        assert_eq!(
            link.to_string(),
            "a\\u{202e}b -> /x\\n\\u{1b}[31m: its target is an absolute path"
        );
    }
}
