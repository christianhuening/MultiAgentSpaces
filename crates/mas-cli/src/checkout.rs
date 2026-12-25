//! What a realm's repository has at the head of its branch.

use std::path::{Path, PathBuf};

use mas_vocab::{BranchName, CommitId, Framework, Git, Missing, RepoUrl, TestFiles};

use crate::actors::WorkDir;
use crate::{Error, Result};

/// The files at the head of a branch, written out like for the runner, and refused where it
/// refuses them. Removed when dropped, and by the next actor or doctor if this is killed.
pub(crate) struct Checkout {
    pub(crate) head: CommitId,
    /// What the repository has and the files here do not.
    pub(crate) missing: Missing,
    root: PathBuf,
    _scratch: WorkDir,
}

impl Checkout {
    pub(crate) async fn of(url: &RepoUrl, branch: &BranchName) -> Result<Self> {
        let git = Git::new();
        let head = git.branch_head(url, branch).await?;
        let head = head.ok_or_else(|| Error::new(format!("{url} has no branch {branch}")))?;
        let scratch = WorkDir::open(None)?;
        let root = scratch.path().join("checkout");
        let missing = git.export_commit(url, &head, &root).await?;
        Ok(Checkout {
            head,
            missing,
            root,
            _scratch: scratch,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Paths of all files, relative to the root.
    pub(crate) fn files(&self) -> Result<Vec<String>> {
        files_below(&self.root)
    }
}

/// What tests may miss in a checkout as the runner has it, as a sentence. `None` if that is
/// nothing.
pub(crate) fn about_missing(missing: &Missing) -> Option<String> {
    let submodules = missing.submodules.iter();
    let submodules =
        submodules.map(|dir| format!("{dir} (a submodule, so the directory is empty)"));
    let links = missing.links.iter();
    let links = links.map(|link| format!("the symbolic link {link}"));
    let all: Vec<_> = submodules.chain(links).collect();
    (!all.is_empty()).then(|| {
        format!(
            "tests do not find everything here, nor will they on the runner. Not there: {}",
            all.join("; ")
        )
    })
}

/// What is not where the realm says that its tests are, and what may be meant. `None` if there is
/// nothing to say.
pub(crate) fn without_tests(tests: &TestFiles, checkout: &Checkout) -> Option<(String, String)> {
    let dir = tests.dir().in_checkout(checkout.root());
    if let Some(why) = elsewhere(tests, checkout) {
        return Some((why, String::new()));
    }
    let modules = || {
        let mut found = checkout.files().unwrap_or_default();
        found.retain(|path| path == "go.mod" || path.ends_with("/go.mod"));
        found
    };
    match tests.framework() {
        Framework::PythonUnittest if dir.is_dir() => None,
        Framework::PythonUnittest => {
            let hint = match modules().first() {
                Some(path) => format!(
                    ". But there is {path}. For tests in Go, the manifest has to have framework = \
                     {:?} for this realm",
                    Framework::GoTest.name()
                ),
                None => String::new(),
            };
            let why = format!("there is no test directory {}", tests.dir());
            Some((why, hint))
        }
        Framework::GoTest => {
            if dir.join("go.mod").is_file() {
                return None;
            }
            let place = tests.dir().below_root().unwrap_or("the root");
            let others = modules();
            let others = others
                .iter()
                .filter_map(|path| path.strip_suffix("/go.mod"));
            let others: Vec<&str> = others.take(5).collect();
            let others = match others.is_empty() {
                true => String::new(),
                false => format!(", but in {}", others.join(", ")),
            };
            let why = format!(
                "test_dir has to be the directory of go.mod, and there is none in {place}{others}"
            );
            Some((why, String::new()))
        }
    }
}

/// Whether the tests' directory is in another repository, or only a link to it is here.
fn elsewhere(tests: &TestFiles, checkout: &Checkout) -> Option<String> {
    let dir = tests.dir().below_root()?;
    let is_above = |above: &str| match dir.strip_prefix(above) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    };
    let mut submodules = checkout.missing.submodules.iter();
    if let Some(submodule) = submodules.find(|submodule| is_above(submodule)) {
        return Some(format!(
            "test_dir is {dir}, but {submodule} is a submodule, and tests have to be in the \
             repository of the realm itself"
        ));
    }
    let mut missing = checkout.missing.links.iter().map(|link| &*link.path);
    let is_link = |path: &&str| checkout.root().join(path).is_symlink();
    let above = dir.match_indices('/').map(|(at, _)| &dir[..at]);
    let link = above.chain([dir]).find(is_link);
    let link = link.or_else(|| missing.find(|link| is_above(link)))?;
    Some(format!(
        "test_dir is {dir}, but {link} is a symbolic link, and test_dir has to name the directory \
         that it leads to"
    ))
}

/// Paths of all files below a directory, relative to it and sorted. Follows no links.
pub(crate) fn files_below(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let mut left = vec![(root.to_owned(), String::new())];
    while let Some((dir, prefix)) = left.pop() {
        for entry in std::fs::read_dir(&dir).map_err(Error::io(&dir))? {
            let entry = entry.map_err(Error::io(&dir))?;
            let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                left.push((entry.path(), path + "/"));
            } else {
                files.push(path);
            }
        }
    }
    files.sort_unstable();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use mas_vocab::{MissingLink, RepoDir};

    use super::*;

    #[test]
    fn tests_are_in_the_repository_itself() {
        let scratch = WorkDir::open(None).unwrap();
        let root = scratch.path().join("checkout");
        std::fs::create_dir_all(root.join("real/tests")).unwrap();
        std::fs::write(root.join("real/go.mod"), "module x\n").unwrap();
        std::fs::create_dir(root.join("common")).unwrap();
        std::os::unix::fs::symlink("real", root.join("linked")).unwrap();
        let checkout = Checkout {
            head: CommitId::new("0".repeat(40)).unwrap(),
            missing: Missing {
                submodules: vec!["common".into()],
                links: vec![MissingLink {
                    path: "gone".into(),
                    target: "/etc".into(),
                    why: "its target is an absolute path",
                }],
            },
            root,
            _scratch: scratch,
        };
        let why = |framework, dir: &str| {
            let tests = TestFiles::new(framework, RepoDir::new(dir).unwrap()).unwrap();
            without_tests(&tests, &checkout).map(|(why, _)| why)
        };
        use Framework::{GoTest, PythonUnittest};
        assert_eq!(why(PythonUnittest, "real/tests"), None);
        assert_eq!(why(GoTest, "real"), None);
        // One that only begins like it.
        let none = why(PythonUnittest, "commons").unwrap();
        assert_eq!(none, "there is no test directory commons");
        for (framework, dir, says) in [
            (PythonUnittest, "common", "but common is a submodule, and"),
            (PythonUnittest, "common/tests", "but common is a submodule"),
            (GoTest, "common", "but common is a submodule"),
            (GoTest, "linked", "but linked is a symbolic link, and"),
            (PythonUnittest, "linked/tests", "but linked is a symbolic"),
            (GoTest, "gone/svc", "but gone is a symbolic link"),
        ] {
            let said = why(framework, dir).unwrap();
            assert!(said.contains(says), "{dir}: {said}");
        }
    }

    #[test]
    fn says_what_is_missing() {
        let mut missing = Missing::default();
        assert_eq!(about_missing(&missing), None);
        missing.submodules.push("hack/common".into());
        missing.links.push(MissingLink {
            path: "etc".into(),
            target: "/etc".into(),
            why: "its target is an absolute path",
        });
        let said = about_missing(&missing).unwrap();
        let list = "Not there: hack/common (a submodule, so the directory is empty); \
                    the symbolic link etc -> /etc: its target is an absolute path";
        assert!(said.ends_with(list), "{said}");
    }
}
