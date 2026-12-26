//! Which files of a repository are its tests.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use mas_trust::Digest;

use crate::ident::{RelPath, RepoDir};
use crate::links::{join, Node, Nodes, Place, MAX_LINKS};
use crate::tree::{
    io_error, is_ignored, list, make_dirs, prepare_empty_dir, write_new, TreeError, MAX_PATH_BYTES,
};

/// The name of the directories with files for tests in Go.
const TESTDATA: &str = "testdata";

/// Most files and bytes that the symbolic links among the tests may lead to. A few links that lead
/// to each other's directories could make any number of them.
const MAX_LINKED: usize = 10_000;
const MAX_LINKED_BYTES: u64 = 100 << 20;
const TOO_MANY: &str =
    "the symbolic links among the tests lead to more than 10000 files or 100 MiB";
const TOO_LONG: &str = "it is a symbolic link among the tests, and the paths below it get too long";
const LINKED_DIR: &str =
    "it is a symbolic link, and test_dir of the realm has to name the directory it leads to";
const SUBMODULE_DIR: &str =
    "it is a submodule, and tests have to be in the repository of the realm itself";

/// A test framework that the runner has an adapter for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Framework {
    /// Python's `unittest`. The tests are everything below one directory.
    PythonUnittest,
    /// `go test`. Tests are next to the code of a module: all `*_test.go` files, and all
    /// `testdata` directories.
    GoTest,
}

impl Framework {
    /// All of them; the first is the default.
    pub const ALL: [Framework; 2] = [Framework::PythonUnittest, Framework::GoTest];

    /// Its name in realms and kit manifests.
    pub fn name(self) -> &'static str {
        match self {
            Framework::PythonUnittest => "python-unittest",
            Framework::GoTest => "go-test",
        }
    }

    /// The one with this name.
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.name() == name)
    }

    /// The test directory of a repository that does not name one.
    pub fn default_test_dir(self) -> &'static str {
        match self {
            Framework::PythonUnittest => "tests",
            Framework::GoTest => ".",
        }
    }
}

impl fmt::Display for Framework {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The files of a repository that are its tests: those that a patch must not touch, and that
/// the runner puts back as they were.
///
/// They are handled as a tree of their own, with paths relative to [`Self::dir`]:
/// [`crate::Git::export_tests`] takes them out of a commit, a kit's archive has them, tree
/// digests are over that tree, and [`Self::replace`] puts it into a checkout, or
/// [`Self::put_kit`] if it is a kit's.
///
/// That tree has nothing but plain files. Where the repository has a symbolic link instead of a
/// test file or of a directory of them, the tree has what the link leads to in the same commit. So
/// nobody changes a test by changing what a link to it leads to. A link that does not lead to
/// something in the repository, or to a directory that it is in itself, is left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestFiles {
    framework: Framework,
    dir: RepoDir,
}

impl TestFiles {
    /// The tests of a repository with `framework` below `dir`: for Python the directory that
    /// has nothing but tests, which cannot be the whole repository, for Go that of `go.mod`.
    pub fn new(framework: Framework, dir: RepoDir) -> Result<Self, &'static str> {
        if framework == Framework::PythonUnittest && dir.below_root().is_none() {
            return Err("tests in Python need a directory of their own, not the whole repository");
        }
        Ok(TestFiles { framework, dir })
    }

    /// The framework that runs them.
    pub fn framework(&self) -> Framework {
        self.framework
    }

    /// The directory all of them are below.
    pub fn dir(&self) -> &RepoDir {
        &self.dir
    }

    /// Whether the file at `path`, relative to [`Self::dir`], is one of them.
    pub fn selects(&self, path: &str) -> bool {
        let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path));
        match self.framework {
            Framework::PythonUnittest => true,
            Framework::GoTest => name.ends_with("_test.go") || is_testdata(dirs),
        }
    }

    /// Whether a patch that touches `path`, relative to the repository, touches a test. What
    /// tree digests ignore is none: the evidence would not show it, and nobody would see it.
    pub fn is_test(&self, path: &str) -> bool {
        let below = match self.dir.below_root() {
            None => Some(path),
            Some(dir) => path.strip_prefix(dir).and_then(|p| p.strip_prefix('/')),
        };
        RelPath::new(path).is_ok() && below.is_some_and(|p| self.takes(p))
    }

    /// Those of a policy's `forbid_paths` that are not in [`Self::globs`]. They bind a patch that
    /// writes tests, too; the others only say that no other patch may touch these.
    ///
    /// Patterns are compared as they are written: what matches the same files and is written in
    /// another way is the owner's own rule.
    pub fn other_globs(&self, forbid_paths: &[String]) -> Vec<String> {
        let own = self.globs();
        let others = forbid_paths.iter().filter(|glob| !own.contains(glob));
        others.cloned().collect()
    }

    /// Whether the link at `path` stands for test files. The go command does not look for tests where
    /// one leads to a directory, but tests read what is in a testdata directory.
    fn selects_link(&self, path: &str) -> bool {
        self.selects(path) || self.framework == Framework::GoTest && is_testdata(path)
    }

    /// Whether a link at `path` would be a testdata directory itself. No glob in [`Self::globs`]
    /// matches that path.
    pub(crate) fn is_linked_testdata(&self, path: &str) -> bool {
        self.selects_link(path) && !self.selects(path)
    }

    /// Whether the file at `path` is run or compiled with the tests rather than read by them.
    /// If it is there without belonging to a kit, others are tested than those of the kit.
    fn is_code(&self, path: &str) -> bool {
        let (dirs, _) = path.rsplit_once('/').unwrap_or(("", path));
        match self.framework {
            Framework::PythonUnittest => true,
            // The go command ignores what is in testdata.
            Framework::GoTest => self.selects(path) && !is_testdata(dirs),
        }
    }

    /// Whether the test file at `path` is code, and not something that tests read.
    pub(crate) fn is_source(&self, path: &str) -> bool {
        match self.framework {
            Framework::PythonUnittest => path.ends_with(".py"),
            Framework::GoTest => self.is_code(path),
        }
    }

    /// Globs that match exactly these files, relative to the repository, for a policy's
    /// `forbid_paths`.
    pub fn globs(&self) -> Vec<String> {
        let below = match self.dir.below_root() {
            Some(dir) => format!("{}/", escaped(dir)),
            None => String::new(),
        };
        let patterns: &[&str] = match self.framework {
            Framework::PythonUnittest => &["**"],
            Framework::GoTest => &["**/*_test.go", "**/testdata/**"],
        };
        patterns.iter().map(|p| format!("{below}{p}")).collect()
    }

    /// Fails if `tests` has files that are none of these. Blocks.
    pub fn check(&self, tests: &Path) -> Result<(), TreeError> {
        match list(tests)?.into_iter().find(|(p, _)| !self.selects(p)) {
            None => Ok(()),
            Some((path, _)) => Err(TreeError::BadPath {
                path,
                why: "is no test file: only *_test.go and what is in testdata directories is",
            }),
        }
    }

    /// Copies the tests that the checkout at `root` has into `dest`, which must be empty or not
    /// exist, as [`crate::Git::export_tests`] does with those of a commit. Blocks.
    pub fn take(&self, root: &Path, dest: &Path) -> Result<(), TreeError> {
        let nodes = Nodes::of_dir(root)?;
        let found = self.find(&nodes, |file| file.bytes).map_err(|e| match e {
            NotFound::NoDirectory => {
                let why = io::Error::new(io::ErrorKind::NotFound, "there is no such directory");
                io_error(&self.dir.in_checkout(root))(why)
            }
            NotFound::Refused { path, why } => TreeError::BadPath { path, why },
        })?;
        prepare_empty_dir(dest).map_err(io_error(dest))?;
        found
            .iter()
            .try_for_each(|test| copy_new(&test.file.path, dest, &test.path))
    }

    /// Finds the test files in a commit or a checkout. `bytes` is the size of a file.
    pub(crate) fn find<'a, F>(
        &self,
        nodes: &'a Nodes<F>,
        bytes: impl Fn(&F) -> u64,
    ) -> Result<Vec<Found<'a, F>>, NotFound> {
        let dir = self.dir.below_root().unwrap_or_default();
        for end in dir.match_indices('/').map(|(at, _)| at).chain([dir.len()]) {
            let why = match nodes.get(&dir[..end]) {
                Some(Node::Link(_)) => LINKED_DIR,
                Some(Node::Submodule) => SUBMODULE_DIR,
                _ => continue,
            };
            let path = dir[..end].to_owned();
            return Err(NotFound::Refused { path, why });
        }
        if !nodes.is_dir(dir) {
            return Err(NotFound::NoDirectory);
        }
        let mut search = Search {
            tests: self,
            nodes,
            bytes: &bytes,
            found: Vec::new(),
            linked: 0,
            linked_bytes: 0,
        };
        for (path, node) in nodes.below(dir) {
            let real = join(dir, path);
            match node {
                Node::File(file) if self.takes(path) => search.found.push(Found {
                    path: path.to_owned(),
                    real,
                    file,
                    is_linked: false,
                }),
                Node::Link(_) if self.selects_link(path) && !is_ignored(path) => search
                    .follow(path, &mut vec![real.clone()])
                    .map_err(|why| NotFound::Refused { path: real, why })?,
                _ => {}
            }
        }
        search.found.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(search.found)
    }

    /// Puts the files in `tests` in place of those that the checkout at `root` has. Fails if
    /// there are others in `tests`, or if something in the checkout that is no test is in the
    /// way. Blocks.
    pub fn replace(&self, root: &Path, tests: &Path) -> Result<(), TreeError> {
        self.check(tests)?;
        let dir = self.enter(root)?;
        match self.framework {
            Framework::PythonUnittest => {
                remove(&dir).map_err(io_error(&dir))?;
                make_dirs(root, self.dir.below_root().unwrap_or_default())?;
            }
            Framework::GoTest => {
                let is_test =
                    |path: &str, is_link| self.selects(path) || is_link && self.selects_link(path);
                remove_files(files_below(&dir, is_test)?)?;
            }
        }
        for (path, from) in list(tests)? {
            copy_new(&from, &dir, &path)?;
        }
        Ok(())
    }

    /// Puts the files of a kit, those in `kit`, into the checkout at `root` of the provider that
    /// the kit is to be run on.
    ///
    /// In Python they take the place of all tests there are, as with [`Self::replace`]. In Go
    /// they take the place of the `*_test.go` files, but the testdata directories stay: code
    /// that is no test may embed what is in them. Files that the kit has there are put over them, and
    /// in the place of links there.
    ///
    /// Fails if there are others than test files in `kit`, or if something in the checkout that
    /// is no test is in the way. Blocks.
    pub fn put_kit(&self, root: &Path, kit: &Path) -> Result<KitFiles, TreeError> {
        match self.framework {
            Framework::PythonUnittest => self.replace(root, kit)?,
            Framework::GoTest => {
                self.check(kit)?;
                let dir = self.enter(root)?;
                remove_files(files_below(&dir, |path, _| self.is_code(path))?)?;
                for (path, from) in list(kit)? {
                    clear_testdata(&dir, &path)?;
                    copy_new(&from, &dir, &path)?;
                }
            }
        }
        let mut files = BTreeMap::new();
        for (path, from) in list(kit)? {
            files.insert(path, digest(&from).map_err(io_error(&from))?);
        }
        let tests = self.clone();
        Ok(KitFiles { tests, files })
    }

    /// The directory in a checkout, once it is known that no link on the way there leads elsewhere.
    /// In Python it can be one itself, as it is replaced as a whole.
    fn enter(&self, root: &Path) -> Result<PathBuf, TreeError> {
        let below = self.dir.below_root().unwrap_or_default();
        let names: Vec<&str> = below.split('/').filter(|c| !c.is_empty()).collect();
        let to_check = match self.framework {
            Framework::PythonUnittest => names.len().saturating_sub(1),
            Framework::GoTest => names.len(),
        };
        let mut dir = root.to_owned();
        for (at, name) in names.iter().enumerate() {
            dir.push(name);
            if at >= to_check {
                continue;
            }
            match fs::symlink_metadata(&dir) {
                Ok(m) if m.is_dir() => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(&dir)(e)),
                Ok(m) => {
                    let path = dir.display().to_string();
                    return Err(match m.is_symlink() {
                        true => TreeError::LinkInTheWay { path },
                        false => TreeError::NotAFile { path },
                    });
                }
            }
        }
        Ok(dir)
    }

    /// Whether a file of a commit belongs into the tree of tests.
    pub(crate) fn takes(&self, path: &str) -> bool {
        self.selects(path) && !is_ignored(path)
    }
}

/// For people and agents, to go into a sentence.
impl fmt::Display for TestFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.framework, self.dir.below_root()) {
            (Framework::PythonUnittest, _) => write!(f, "anything below {}/", self.dir),
            (Framework::GoTest, None) => {
                f.write_str("any *_test.go file, nor anything in a testdata directory")
            }
            (Framework::GoTest, Some(dir)) => write!(
                f,
                "any *_test.go file below {dir}/, nor anything in a testdata directory there"
            ),
        }
    }
}

/// The files of a kit that [`TestFiles::put_kit`] has put into a checkout. They are kept as
/// digests in memory, where the code under test cannot change them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitFiles {
    tests: TestFiles,
    files: BTreeMap<String, Digest>,
}

impl KitFiles {
    /// Whether the checkout at `root`, or a copy of it, has the kit and nothing in its place:
    /// each of its files is there unchanged, and in Go there is no other `*_test.go` file outside
    /// of testdata, as it would be compiled with them. More files of other sorts do not matter,
    /// since tests may write some. Blocks.
    pub fn are_in(&self, root: &Path) -> Result<bool, TreeError> {
        let dir = self.tests.enter(root)?;
        for (path, content) in &self.files {
            let path = dir.join(path);
            // Not where a link leads.
            let is_file = fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
            if !is_file || digest(&path).map_err(io_error(&path))? != *content {
                return Ok(false);
            }
        }
        match self.tests.framework {
            Framework::PythonUnittest => Ok(true),
            Framework::GoTest => {
                let other = |p: &str, _| self.tests.is_code(p) && !self.files.contains_key(p);
                Ok(files_below(&dir, other)?.is_empty())
            }
        }
    }
}

/// A test file of a commit or a checkout.
#[derive(Debug)]
pub(crate) struct Found<'a, F> {
    /// Its path in the tree of tests.
    pub(crate) path: String,
    /// Where it is in the repository.
    pub(crate) real: String,
    pub(crate) file: &'a F,
    /// Whether a link leads from the one to the other.
    pub(crate) is_linked: bool,
}

/// Why there are no test files to be had.
#[derive(Debug)]
pub(crate) enum NotFound {
    NoDirectory,
    /// There is something in the repository that cannot be dealt with, at a path in it.
    Refused {
        path: String,
        why: &'static str,
    },
}

/// Finds test files where links lead.
struct Search<'a, 'b, F> {
    tests: &'b TestFiles,
    nodes: &'a Nodes<F>,
    bytes: &'b dyn Fn(&F) -> u64,
    found: Vec<Found<'a, F>>,
    /// How many files links have led to so far, and the size of these.
    linked: usize,
    linked_bytes: u64,
}

impl<'a, F> Search<'a, '_, F> {
    /// Adds what the last of `links` leads to as `path`. The others are those on the way there; all
    /// are named by where they are in the repository.
    fn follow(&mut self, path: &str, links: &mut Vec<String>) -> Result<(), &'static str> {
        let at = links.last().map_or("", String::as_str);
        let dir = match self.nodes.resolve(at) {
            Ok(Place::Dir(dir)) => dir,
            Ok(Place::File(real)) => return self.add(path, real),
            Err(_) => return Ok(()),
        };
        let has = |link: &String| {
            let below = link.strip_prefix(&dir);
            dir.is_empty() || below.is_some_and(|rest| rest.starts_with('/'))
        };
        // There would be no end to a directory with a link to itself.
        let is_endless = links.iter().any(has) || links.len() == MAX_LINKS;
        let is_read = self.tests.framework == Framework::PythonUnittest || is_testdata(path);
        if is_endless || !is_read {
            return Ok(());
        }
        let nodes = self.nodes;
        for (below, node) in nodes.below(&dir) {
            let (path, real) = (join(path, below), join(&dir, below));
            match node {
                Node::File(_) => self.add(&path, real)?,
                Node::Link(_) => {
                    self.count(0)?;
                    links.push(real);
                    self.follow(&path, links)?;
                    links.pop();
                }
                Node::Submodule | Node::EmptyDir => self.count(0)?,
            }
        }
        Ok(())
    }

    fn add(&mut self, path: &str, real: String) -> Result<(), &'static str> {
        let nodes = self.nodes;
        let Some(Node::File(file)) = nodes.get(&real) else {
            return Ok(());
        };
        self.count((self.bytes)(file))?;
        if path.len() > MAX_PATH_BYTES {
            return Err(TOO_LONG);
        }
        if self.tests.takes(path) {
            self.found.push(Found {
                path: path.to_owned(),
                real,
                file,
                is_linked: true,
            });
        }
        Ok(())
    }

    fn count(&mut self, bytes: u64) -> Result<(), &'static str> {
        self.linked += 1;
        self.linked_bytes = self.linked_bytes.saturating_add(bytes);
        match self.linked > MAX_LINKED || self.linked_bytes > MAX_LINKED_BYTES {
            true => Err(TOO_MANY),
            false => Ok(()),
        }
    }
}

/// Whether one of the directories on the way to a file is called testdata.
fn is_testdata(dirs: &str) -> bool {
    dirs.split('/').any(|dir| dir == TESTDATA)
}

/// All that is no directory below `dir`, if it is `wanted`, by its relative path and by whether it is
/// a link.
fn files_below(dir: &Path, wanted: impl Fn(&str, bool) -> bool) -> Result<Vec<PathBuf>, TreeError> {
    let mut files = Vec::new();
    let mut left = vec![(String::new(), dir.to_owned())];
    while let Some((prefix, dir)) = left.pop() {
        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries.map_err(io_error(&dir))?,
        };
        for entry in entries {
            let entry = entry.map_err(io_error(&dir))?;
            let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
            // Does not follow links.
            let kind = entry.file_type().map_err(io_error(&entry.path()))?;
            if kind.is_dir() {
                left.push((format!("{path}/"), entry.path()));
            } else if wanted(&path, kind.is_symlink()) {
                files.push(entry.path());
            }
        }
    }
    Ok(files)
}

fn remove_files(files: Vec<PathBuf>) -> Result<(), TreeError> {
    files
        .iter()
        .try_for_each(|file| fs::remove_file(file).map_err(io_error(file)))
}

/// Takes away what the checkout has in the place of a file at `path`, or of a directory on the
/// way to it, if that is within a testdata directory or a link in the place of one.
fn clear_testdata(dir: &Path, path: &str) -> Result<(), TreeError> {
    let mut at = dir.to_owned();
    let mut within = false;
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        at.push(component);
        let there = fs::symlink_metadata(&at);
        let is_dir = there.as_ref().is_ok_and(|m| m.is_dir());
        let is_link = there.is_ok_and(|m| m.is_symlink());
        let is_testdata = component == TESTDATA;
        if within && !(is_dir && components.peek().is_some()) || is_testdata && is_link {
            remove(&at).map_err(io_error(&at))?;
        }
        within |= is_testdata;
    }
    Ok(())
}

/// Copies a file to `path` below `root`, where there must be nothing yet.
fn copy_new(from: &Path, root: &Path, path: &str) -> Result<(), TreeError> {
    let content = fs::read(from).map_err(io_error(from))?;
    let executable = is_executable(from).map_err(io_error(from))?;
    write_new(root, path, &content, executable)
}

fn digest(path: &Path) -> io::Result<Digest> {
    fs::read(path).map(Digest::of_bytes)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn is_executable(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(fs::metadata(path)?.permissions().mode() & 0o100 != 0)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path).map(|_| false)
    }
}

/// Makes a glob of a path that matches just that.
fn escaped(path: &str) -> String {
    let mut out = String::new();
    for c in path.chars() {
        match c {
            '*' | '?' | '[' | ']' | '{' | '}' | '\\' => out.extend(['[', c, ']']),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go(dir: &str) -> TestFiles {
        TestFiles::new(Framework::GoTest, RepoDir::new(dir).unwrap()).unwrap()
    }
    fn python(dir: &str) -> Result<TestFiles, &'static str> {
        TestFiles::new(Framework::PythonUnittest, RepoDir::new(dir).unwrap())
    }

    fn write(root: &Path, files: &[(&str, &str)]) {
        for (rel, content) in files {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    fn files(root: &Path) -> Vec<(String, String)> {
        let files = list(root).unwrap().into_iter();
        files
            .map(|(p, at)| (p, fs::read_to_string(at).unwrap()))
            .collect()
    }

    #[test]
    fn names() {
        for framework in Framework::ALL {
            assert_eq!(Framework::named(framework.name()), Some(framework));
            let dir = RepoDir::new(framework.default_test_dir()).unwrap();
            assert!(TestFiles::new(framework, dir).is_ok());
        }
        assert_eq!(Framework::named("pytest"), None);
        assert!(python(".").is_err());
    }

    #[test]
    fn tests_in_go_are_told_by_their_names() {
        for test in [
            "x_test.go",
            "a/b/x_test.go",
            "testdata/x",
            "a/testdata/b/c.go",
        ] {
            assert!(go(".").selects(test), "{test}");
        }
        for other in [
            "x.go",
            "test.go",
            "a_test.go/x",
            "a/testdata",
            "testdata2/x",
            "x_test.gox",
        ] {
            assert!(!go(".").selects(other), "{other}");
        }
    }

    /// What the runner puts back and what a policy forbids to touch must be the same.
    #[test]
    fn the_globs_match_what_is_selected() {
        let paths = [
            "x_test.go",
            "a/x_test.go",
            "a/b/x_test.go",
            "testdata/x",
            "a/testdata/b/c",
            "x.go",
            "a/x.go",
            "a/b",
            "tests/x",
            "tests/a/b",
            "op/x_test.go",
            "op/y/testdata/z",
            "op/x.go",
            "oq/x_test.go",
            "testdata",
            "a/testdata2/x",
            "[op]/x_test.go",
            "o/x_test.go",
            "p/testdata/x",
            ".hidden/x_test.go",
        ];
        for tests in [
            go("."),
            go("op"),
            go("[op]"),
            python("tests").unwrap(),
            python("a").unwrap(),
        ] {
            let policy = forbidding(tests.globs());
            for path in paths {
                let below = match tests.dir().below_root() {
                    None => Some(path),
                    Some(dir) => path.strip_prefix(dir).and_then(|p| p.strip_prefix('/')),
                };
                let selected = below.is_some_and(|p| tests.selects(p));
                let forbidden = mas_trust::forbidden_paths(&policy, &[path]).unwrap();
                // A file in place of a directory of tests is none, but no patch may put it
                // there either.
                let instead = path == "testdata" && tests == go(".");
                assert_eq!(
                    !forbidden.is_empty(),
                    selected || instead,
                    "{path} {tests:?}"
                );
            }
        }
    }

    /// Who writes tests for a ticket may touch tests only, and who writes the code no test.
    #[test]
    fn a_path_is_a_test_or_not() {
        for (tests, path, is_test) in [
            (python("tests").unwrap(), "tests/test_a.py", true),
            (python("tests").unwrap(), "tests/data/a.json", true),
            (python("tests").unwrap(), "tests", false),
            (python("tests").unwrap(), "tests2/test_a.py", false),
            (python("tests").unwrap(), "app/tests/test_a.py", false),
            // Not in the digest of the tests, so nobody would know.
            (python("tests").unwrap(), "tests/__pycache__/a.pyc", false),
            (go("."), "a/x_test.go", true),
            (go("."), "a/testdata/x", true),
            (go("."), "a/x.go", false),
            (go("op"), "op/x_test.go", true),
            (go("op"), "x_test.go", false),
            (go("op"), "opx_test.go", false),
            // What git does not give, but somebody may claim.
            (python("tests").unwrap(), "tests/../app/main.py", false),
            (python("tests").unwrap(), "/tests/test_a.py", false),
            (go("."), "../x_test.go", false),
            (go("."), "", false),
        ] {
            assert_eq!(tests.is_test(path), is_test, "{path:?} {tests:?}");
        }
    }

    #[test]
    fn what_else_a_policy_forbids_binds_authors_of_tests() {
        let tests = go("op");
        let mut forbid = tests.globs();
        assert_eq!(tests.other_globs(&forbid), Vec::<String>::new());
        // These hold for test files, too.
        forbid.insert(1, ".github/**".into());
        forbid.push("op/golden_test.go".into());
        let others = tests.other_globs(&forbid);
        assert_eq!(others, [".github/**", "op/golden_test.go"]);
        let refused = |path: &str| {
            let policy = forbidding(others.clone());
            !mas_trust::forbidden_paths(&policy, &[path])
                .unwrap()
                .is_empty()
        };
        assert!(!refused("op/x_test.go"));
        assert!(refused("op/golden_test.go"));
        // Another realm's tests are not its own.
        assert_eq!(go(".").other_globs(&forbid), forbid);
    }

    fn forbidding(forbid_paths: Vec<String>) -> mas_trust::Policy {
        mas_trust::Policy {
            audience: mas_trust::Audience::new("s"),
            realm: "r".into(),
            version: 1,
            signers: Default::default(),
            require: Vec::new(),
            non_vacuity: Default::default(),
            independence: Default::default(),
            patch_from: Default::default(),
            forbid_paths,
            human_approval: mas_trust::HumanApproval::None,
        }
    }

    #[test]
    fn replaces_the_tests_and_nothing_else() {
        let temp = tempfile::tempdir().unwrap();
        let (root, tests) = (temp.path().join("root"), temp.path().join("tests"));
        write(
            &root,
            &[
                ("go.mod", "module x"),
                ("a.go", "a"),
                ("a_test.go", "old"),
                ("gone/b_test.go", "added by a patch"),
                ("pkg/testdata/in", "old"),
                ("pkg/testdata/added", "by a patch"),
            ],
        );
        write(
            &tests,
            &[
                ("a_test.go", "new"),
                ("pkg/testdata/in", "new"),
                ("new/c_test.go", "c"),
            ],
        );
        go(".").replace(&root, &tests).unwrap();
        let expected = [
            ("a.go", "a"),
            ("a_test.go", "new"),
            ("go.mod", "module x"),
            ("new/c_test.go", "c"),
            ("pkg/testdata/in", "new"),
        ];
        assert_eq!(
            files(&root),
            expected.map(|(p, c)| (p.to_owned(), c.to_owned()))
        );

        // Only tests can be put there.
        write(&tests, &[("main.go", "package main")]);
        assert!(matches!(
            go(".").replace(&root, &tests),
            Err(TreeError::BadPath { path, .. }) if path == "main.go"
        ));

        python("a").unwrap().replace(&root, &tests).unwrap();
        assert!(root.join("a/main.go").is_file() && root.join("go.mod").is_file());
    }

    /// Code of the provider that is no test may embed what is in its testdata.
    #[test]
    fn a_kit_leaves_the_testdata_of_the_provider() {
        let temp = tempfile::tempdir().unwrap();
        let (root, kit) = (temp.path().join("root"), temp.path().join("kit"));
        write(
            &root,
            &[
                ("op/go.mod", "module x"),
                ("op/a.go", "//go:embed testdata/*"),
                ("op/a_test.go", "its own"),
                ("op/testdata/embedded", "stays"),
                ("op/testdata/in", "its own"),
                ("op/testdata/gen/x_test.go", "is not compiled"),
                ("op/testdata/dir/x", "where the kit has a file"),
                ("op/testdata/file", "where the kit has a directory"),
                ("other_test.go", "of another module"),
            ],
        );
        write(
            &kit,
            &[
                ("a_test.go", "the kit's"),
                ("testdata/in", "the kit's"),
                ("testdata/dir", "a file"),
                ("testdata/file/x", "below a directory"),
                ("sub/testdata/new", "new"),
            ],
        );
        let has = go("op").put_kit(&root, &kit).unwrap();
        let expected = [
            ("op/a.go", "//go:embed testdata/*"),
            ("op/a_test.go", "the kit's"),
            ("op/go.mod", "module x"),
            ("op/sub/testdata/new", "new"),
            ("op/testdata/dir", "a file"),
            ("op/testdata/embedded", "stays"),
            ("op/testdata/file/x", "below a directory"),
            ("op/testdata/gen/x_test.go", "is not compiled"),
            ("op/testdata/in", "the kit's"),
            ("other_test.go", "of another module"),
        ];
        assert_eq!(
            files(&root),
            expected.map(|(p, c)| (p.to_owned(), c.to_owned()))
        );
        assert!(has.are_in(&root).unwrap());

        // Only what is within testdata makes way.
        write(&root, &[("op/new_test.go/x", "a directory")]);
        write(&kit, &[("new_test.go", "")]);
        assert!(go("op").put_kit(&root, &kit).is_err());
        write(&kit, &[("main.go", "")]);
        assert!(matches!(
            go("op").put_kit(&root, &kit),
            Err(TreeError::BadPath { path, .. }) if path == "main.go"
        ));
    }

    #[test]
    fn a_kit_is_intact_or_not() {
        let temp = tempfile::tempdir().unwrap();
        let (root, kit) = (temp.path().join("root"), temp.path().join("kit"));
        let put = |tests: &TestFiles, name: &str| {
            for dir in [&root, &kit] {
                let _ = fs::remove_dir_all(dir);
            }
            write(&root, &[("t/old_test.go", "old"), ("t/testdata/old", "")]);
            write(&kit, &[(name, "1"), ("testdata/in", "1")]);
            tests.put_kit(&root, &kit).unwrap()
        };
        // What is done to the checkout, and whether the kit is still there then. In Python, tests
        // may be written while others run, as before.
        let cases = [
            ("t/testdata/in", "2", false, false),
            ("t/testdata/in", "1", true, true),
            ("t/testdata/more", "", true, true),
            ("t/testdata/more_test.go", "", true, true),
            ("t/more.go", "", true, true),
            ("t/more_test.go", "", false, true),
            ("t/sub/more_test.go", "", false, true),
            ("more_test.go", "", true, true),
        ];
        for (path, content, in_go, in_python) in cases {
            let intact = put(&go("t"), "x_test.go");
            assert!(intact.are_in(&root).unwrap());
            write(&root, &[(path, content)]);
            assert_eq!(intact.are_in(&root).unwrap(), in_go, "{path}");

            let intact = put(&python("t").unwrap(), "test_x.py");
            write(&root, &[(path, content)]);
            assert_eq!(intact.are_in(&root).unwrap(), in_python, "{path}");
        }
        // The kit's directory is not looked at any more.
        let intact = put(&go("t"), "x_test.go");
        fs::remove_dir_all(&kit).unwrap();
        assert!(intact.are_in(&root).unwrap());
        fs::remove_file(root.join("t/x_test.go")).unwrap();
        assert!(!intact.are_in(&root).unwrap());
        #[cfg(unix)]
        {
            let elsewhere = temp.path().join("elsewhere");
            fs::write(&elsewhere, "1").unwrap();
            std::os::unix::fs::symlink(elsewhere, root.join("t/x_test.go")).unwrap();
            assert!(!intact.are_in(&root).unwrap());
        }
        fs::remove_dir_all(&root).unwrap();
        assert!(!intact.are_in(&root).unwrap());
    }

    /// As it was before there was Go.
    #[test]
    fn a_kit_in_python_takes_the_place_of_all_tests() {
        let temp = tempfile::tempdir().unwrap();
        let (root, kit) = (temp.path().join("root"), temp.path().join("kit"));
        write(&root, &[("a.py", "a"), ("tests/testdata/in", "old")]);
        write(&kit, &[("test_x.py", "new")]);
        python("tests").unwrap().put_kit(&root, &kit).unwrap();
        assert_eq!(
            files(&root),
            [("a.py", "a"), ("tests/test_x.py", "new")].map(|(p, c)| (p.into(), c.into()))
        );
    }

    /// Whatever is where the links lead, nothing of it is changed.
    #[cfg(unix)]
    #[test]
    fn nothing_is_put_or_taken_away_where_a_link_leads() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let (root, tests) = (temp.path().join("root"), temp.path().join("tests"));
        let elsewhere = temp.path().join("elsewhere");
        let theirs = [("in", "theirs"), ("x_test.go", "theirs")];
        write(&elsewhere, &theirs);
        let there = || files(&elsewhere) == theirs.map(|(p, c)| (p.to_owned(), c.to_owned()));
        // What the tests have, the link that is in the way, and whether it makes way for tests of
        // the repository and for a kit.
        let cases = [
            ("x_test.go", "x_test.go", true, true),
            ("testdata/in", "testdata", true, true),
            ("pkg/testdata/in", "pkg/testdata", true, true),
            ("testdata/in", "testdata/in", true, true),
            ("testdata/sub/in", "testdata/sub", true, true),
            ("pkg/x_test.go", "pkg", false, false),
            ("pkg/testdata/in", "pkg", false, false),
            ("a_test.go/testdata/in", "a_test.go", true, true),
            ("a/testdata/in", "a", false, false),
        ];
        for (path, link, for_tests, for_kit) in cases {
            for (is_kit, makes_way) in [(false, for_tests), (true, for_kit)] {
                for dir in [&root, &tests] {
                    let _ = fs::remove_dir_all(dir);
                }
                write(&root, &[("go.mod", "")]);
                write(&tests, &[(path, "new")]);
                fs::create_dir_all(root.join(link).parent().unwrap()).unwrap();
                symlink(&elsewhere, root.join(link)).unwrap();
                let done = match is_kit {
                    true => go(".").put_kit(&root, &tests).map(|has| {
                        assert!(has.are_in(&root).unwrap());
                    }),
                    false => go(".").replace(&root, &tests),
                };
                let what = format!("{path} {link} {is_kit}");
                assert!(there(), "{what}");
                if makes_way {
                    done.unwrap();
                    let expected = [("go.mod", ""), (path, "new")];
                    let mut expected = expected.map(|(p, c)| (p.to_owned(), c.to_owned()));
                    expected.sort();
                    assert_eq!(files(&root), expected, "{what}");
                } else {
                    let error = done.unwrap_err();
                    assert!(
                        matches!(&error, TreeError::LinkInTheWay { path } if path.ends_with(link)),
                        "{what}: {error}"
                    );
                }
            }
        }
        // In the place of tests that are gone, there is nothing.
        let _ = fs::remove_dir_all(&root);
        write(&root, &[("go.mod", "")]);
        symlink(&elsewhere, root.join("testdata")).unwrap();
        fs::remove_dir_all(&tests).unwrap();
        fs::create_dir(&tests).unwrap();
        go(".").replace(&root, &tests).unwrap();
        assert!(fs::symlink_metadata(root.join("testdata")).is_err() && there());

        // The directory of the module, or one above it.
        write(&tests, &[("x_test.go", "new")]);
        symlink(&elsewhere, root.join("link")).unwrap();
        for dir in ["link", "link/sub"] {
            assert!(go(dir).replace(&root, &tests).is_err(), "{dir}");
            assert!(go(dir).put_kit(&root, &tests).is_err(), "{dir}");
            assert!(there(), "{dir}");
        }
        // In Python all of the directory makes way, but nothing above it.
        assert!(python("link/tests")
            .unwrap()
            .replace(&root, &tests)
            .is_err());
        assert!(there());
        python("link").unwrap().replace(&root, &tests).unwrap();
        assert!(there());
        assert!(fs::symlink_metadata(root.join("link")).unwrap().is_dir());
    }

    /// A test may have done that.
    #[cfg(unix)]
    #[test]
    fn a_kit_where_a_link_leads_is_not_there() {
        let temp = tempfile::tempdir().unwrap();
        let (root, kit) = (temp.path().join("root"), temp.path().join("kit"));
        write(&root, &[("op/go.mod", "")]);
        write(&kit, &[("x_test.go", "")]);
        let has = go("op").put_kit(&root, &kit).unwrap();
        assert!(has.are_in(&root).unwrap());
        fs::rename(root.join("op"), root.join("moved")).unwrap();
        std::os::unix::fs::symlink("moved", root.join("op")).unwrap();
        assert!(!has.are_in(&root).unwrap_or(false));
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_links_out_of_the_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let (root, tests) = (temp.path().join("root"), temp.path().join("tests"));
        let elsewhere = temp.path().join("elsewhere");
        write(&root, &[("a.go", "a")]);
        write(&tests, &[("x_test.go", "new")]);
        write(&elsewhere, &[("x_test.go", "theirs")]);
        std::os::unix::fs::symlink(&elsewhere, root.join("link")).unwrap();
        assert!(go("link/sub").replace(&root, &tests).is_err());
        assert!(go("link/sub").put_kit(&root, &tests).is_err());
        go(".").replace(&root, &tests).unwrap();
        go(".").put_kit(&root, &tests).unwrap();
        // One within testdata is replaced by what the kit has there.
        write(&root, &[("testdata/x", "")]);
        std::os::unix::fs::symlink(&elsewhere, root.join("testdata/link")).unwrap();
        write(&tests, &[("testdata/link/x_test.go", "new")]);
        go(".").put_kit(&root, &tests).unwrap();
        assert_eq!(
            files(&elsewhere),
            [("x_test.go".to_owned(), "theirs".to_owned())]
        );
    }
}
