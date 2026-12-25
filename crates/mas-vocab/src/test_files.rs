//! Which files of a repository are its tests.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use crate::ident::RepoDir;
use crate::tree::{io_error, is_ignored, list, write_new, TreeError};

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
/// digests are over that tree, and [`Self::replace`] puts it into a checkout.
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
            Framework::GoTest => {
                name.ends_with("_test.go") || dirs.split('/').any(|dir| dir == "testdata")
            }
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

    /// Puts the files in `tests` in place of those that the checkout at `root` has. Fails if
    /// there are others in `tests`, or if something in the checkout that is no test is in the
    /// way. Blocks.
    pub fn replace(&self, root: &Path, tests: &Path) -> Result<(), TreeError> {
        self.check(tests)?;
        let dir = self.enter(root)?;
        match self.framework {
            Framework::PythonUnittest => {
                remove(&dir).map_err(io_error(&dir))?;
                fs::create_dir_all(&dir).map_err(io_error(&dir))?;
            }
            Framework::GoTest => self.remove_selected(&dir)?,
        }
        for (path, from) in list(tests)? {
            let to = dir.join(&path);
            let content = fs::read(&from).map_err(io_error(&from))?;
            let executable = is_executable(&from).map_err(io_error(&from))?;
            write_new(&to, &content, executable).map_err(io_error(&to))?;
        }
        Ok(())
    }

    /// The directory in a checkout, once nothing above it leads elsewhere.
    fn enter(&self, root: &Path) -> Result<std::path::PathBuf, TreeError> {
        let mut dir = root.to_owned();
        let below = self.dir.below_root().unwrap_or_default();
        for component in below.split('/').filter(|c| !c.is_empty()) {
            match fs::symlink_metadata(&dir) {
                Ok(m) if m.is_dir() => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(&dir)(e)),
                Ok(_) => {
                    return Err(TreeError::NotAFile {
                        path: dir.display().to_string(),
                    })
                }
            }
            dir.push(component);
        }
        Ok(dir)
    }

    /// Removes these files below `dir`, but no directories.
    fn remove_selected(&self, dir: &Path) -> Result<(), TreeError> {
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
                let is_dir = entry.file_type().map_err(io_error(&entry.path()))?.is_dir();
                if is_dir {
                    left.push((format!("{path}/"), entry.path()));
                } else if self.selects(&path) {
                    fs::remove_file(entry.path()).map_err(io_error(&entry.path()))?;
                }
            }
        }
        Ok(())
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
        go(".").replace(&root, &tests).unwrap();
        assert_eq!(
            files(&elsewhere),
            [("x_test.go".to_owned(), "theirs".to_owned())]
        );
    }
}
