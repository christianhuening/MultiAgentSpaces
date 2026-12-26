//! Repositories with submodules and symbolic links, as most real ones are.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use mas_core::Timestamp;
use mas_vocab::{
    tree_digest, CommitId, Framework, Git, GitError, Missing, RepoDir, RepoUrl, TestBehindLink,
    TestFiles, WorkspaceDiff,
};
use tempfile::TempDir;

const AT: Timestamp = Timestamp(1_700_000_000_000);
/// The commit that a submodule is at. Nobody has it.
const ELSEWHERE: &str = "1111111111111111111111111111111111111111";

fn git(dir: &Path, args: &[&str]) -> String {
    let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
    let out = Command::new("git")
        .args(who)
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {said}");
    String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

/// A repository somewhere, and a clone of it to work in.
struct Repo {
    tmp: TempDir,
    url: RepoUrl,
    base: CommitId,
}

impl Repo {
    /// With these files, links with their targets, and submodules.
    fn new(files: &[(&str, &str)], links: &[(&str, &str)], submodules: &[&str]) -> Repo {
        let tmp = tempfile::tempdir().unwrap();
        let (work, bare) = (tmp.path().join("work"), tmp.path().join("bare.git"));
        fs::create_dir(&work).unwrap();
        git(tmp.path(), &["init", "-q", "--bare", "bare.git"]);
        git(&work, &["init", "-q", "-b", "main"]);
        write(&work, files);
        for (link, target) in links {
            fs::create_dir_all(work.join(link).parent().unwrap()).unwrap();
            symlink(target, work.join(link)).unwrap();
        }
        git(&work, &["add", "-A"]);
        for dir in submodules {
            let entry = format!("160000,{ELSEWHERE},{dir}");
            git(&work, &["update-index", "--add", "--cacheinfo", &entry]);
            fs::create_dir_all(work.join(dir)).unwrap();
        }
        git(&work, &["commit", "-qm", "base"]);
        let url = RepoUrl::new(bare.to_str().unwrap()).unwrap();
        git(&work, &["push", "-q", url.as_str(), "HEAD:main"]);
        let base = CommitId::new(git(&work, &["rev-parse", "HEAD"])).unwrap();
        Repo { tmp, url, base }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// The diff of what an agent does in a workspace.
    async fn diff(&self, edit: impl FnOnce(&Path)) -> Result<WorkspaceDiff, GitError> {
        let ws = tempfile::tempdir_in(self.tmp.path()).unwrap();
        let ws = ws.path();
        Git.clone_at(&self.url, &self.base, ws).await.unwrap();
        edit(ws);
        Git.diff_workspace(ws, &self.base).await
    }

    /// The same as a published candidate, with what it says about tests behind links.
    async fn patched(
        &self,
        tests: &TestFiles,
        edit: impl FnOnce(&Path),
    ) -> (CommitId, Vec<TestBehindLink>) {
        let diff = self.diff(edit).await.unwrap().diff;
        let candidate = self.candidate(&diff).await.unwrap();
        Git.publish(&candidate).await.unwrap();
        let behind = candidate.tests_behind_links(tests).unwrap();
        (candidate.commit, behind)
    }

    async fn candidate(&self, diff: &[u8]) -> Result<mas_vocab::Candidate, GitError> {
        Git.build_candidate(&self.url, "B", &self.base, diff, AT)
            .await
    }

    /// The diff of what somebody does with git alone, who does not ask what is allowed.
    fn raw_diff(&self, edit: impl FnOnce(&Path)) -> Vec<u8> {
        let work = self.path("work");
        edit(&work);
        git(&work, &["add", "-A"]);
        let out = Command::new("git")
            .args(["diff", "--cached", "--binary", "--full-index", "HEAD"])
            .current_dir(&work)
            .output()
            .unwrap();
        git(&work, &["reset", "-q", "--hard"]);
        out.stdout
    }

    async fn export(&self, commit: &CommitId) -> (TempDir, Missing) {
        let out = tempfile::tempdir_in(self.tmp.path()).unwrap();
        let missing = Git.export_commit(&self.url, commit, out.path()).await;
        (out, missing.unwrap())
    }

    async fn export_tests(&self, tests: TestFiles, out: &Path) -> Result<(), GitError> {
        Git.export_tests(&self.url, &self.base, &tests, out).await
    }

    /// The tests of a commit, by path.
    async fn tests(&self, commit: &CommitId, tests: &TestFiles) -> Vec<(String, String)> {
        let out = tempfile::tempdir_in(self.tmp.path()).unwrap();
        let export = Git.export_tests(&self.url, commit, tests, out.path());
        export.await.unwrap();
        // Refuses everything but plain files.
        tree_digest(out.path()).unwrap();
        // It is the same if they are taken out of an export.
        let (checkout, taken) = (self.export(commit).await.0, out.path().join("taken"));
        let found = files(out.path());
        tests.take(checkout.path(), &taken).unwrap();
        assert_eq!(files(&taken), found);
        found
    }
}

/// All below a directory that is no directory, by path, with its content, or the target of a link.
fn files(root: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut left = vec![root.to_owned()];
    while let Some(dir) = left.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            if let Ok(target) = fs::read_link(&path) {
                found.push((name.to_owned(), format!("-> {}", target.display())));
            } else if path.is_dir() {
                left.push(path);
            } else {
                let content = fs::read(&path).unwrap();
                found.push((name.to_owned(), String::from_utf8(content).unwrap()));
            }
        }
    }
    found.sort();
    found
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    let pairs = expected.iter();
    pairs.map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

fn go(dir: &str) -> TestFiles {
    TestFiles::new(Framework::GoTest, RepoDir::new(dir).unwrap()).unwrap()
}
fn python(dir: &str) -> TestFiles {
    TestFiles::new(Framework::PythonUnittest, RepoDir::new(dir).unwrap()).unwrap()
}

/// What is wrong with something that is not supported, with where that is.
fn unsupported<T: std::fmt::Debug>(result: Result<T, GitError>) -> (String, &'static str) {
    match result {
        Err(GitError::Unsupported { path, why }) => (path, why),
        other => panic!("{other:?}"),
    }
}

/// Every repository of openmcp-project has the scripts of its build in one.
#[tokio::test]
async fn a_submodule_is_an_empty_directory() {
    let files = [("go.mod", "module x\n"), ("a.go", "package x\n")];
    let r = Repo::new(&files, &[], &["hack/common"]);
    let (out, missing) = r.export(&r.base).await;
    assert_eq!(missing.submodules, ["hack/common"]);
    assert!(missing.links.is_empty() && !missing.is_empty());
    assert!(out.path().join("a.go").is_file());
    let is_empty = |root: &Path| fs::read_dir(root.join("hack/common")).unwrap().count() == 0;
    assert!(is_empty(out.path()));

    // Nobody has changed anything if nothing was changed, or only where nothing is.
    let none = r.diff(|ws| assert!(is_empty(ws))).await.unwrap();
    assert!(none.diff.is_empty() && none.touched.is_empty());
    for lost in ["hack/common", "hack"] {
        let none = r.diff(|ws| fs::remove_dir_all(ws.join(lost)).unwrap());
        assert_eq!(
            none.await.unwrap(),
            WorkspaceDiff {
                diff: vec![],
                touched: vec![],
                existing: vec![]
            }
        );
    }
    // The agent got the scripts, or made some of its own.
    let edit = |ws: &Path| write(ws, &[("hack/common/x.sh", "x"), ("a.go", "package y\n")]);
    let d = r.diff(edit).await.unwrap();
    assert_eq!(d.touched, ["a.go"]);

    let c = r.candidate(&d.diff).await.unwrap();
    Git.publish(&c).await.unwrap();
    let (out, _) = r.export(&c.commit).await;
    assert_eq!(fs::read(out.path().join("a.go")).unwrap(), b"package y\n");
    assert!(is_empty(out.path()));
    let bare = r.path("bare.git");
    let entry = git(&bare, &["ls-tree", c.commit.as_str(), "hack/common"]);
    assert_eq!(entry, format!("160000 commit {ELSEWHERE}\thack/common"));
}

#[tokio::test]
async fn links_are_there_if_they_stay_in_the_repository() {
    let files = [
        ("CLAUDE.md", "read this\n"),
        ("staging/api/a.go", "package api"),
        ("bin/run", "run"),
    ];
    let kept = [
        ("AGENTS.md", "CLAUDE.md"),
        ("bin/tool", "./run"),
        ("vendor/k8s.io/api", "../../staging/api"),
        ("through", "vendor/k8s.io/api/a.go"),
        ("whole", "."),
    ];
    let left_out = [
        ("abs", "/etc/hosts", "its target is an absolute path"),
        (
            "circle",
            "circle",
            "it leads in a circle, or through too many other links",
        ),
        ("gone", "nothing", "there is nothing where it leads"),
        ("out", "../work/CLAUDE.md", "it leads out of the repository"),
        ("script", "hack/common/x.sh", "it leads into a submodule"),
        ("then-out", "out", "it leads out of the repository"),
    ];
    let links = left_out.map(|(link, target, _)| (link, target));
    let r = Repo::new(&files, &[&kept[..], &links].concat(), &["hack/common"]);
    let (out, missing) = r.export(&r.base).await;
    let out = out.path();
    for (link, target) in kept {
        assert_eq!(fs::read_link(out.join(link)).unwrap(), Path::new(target));
        assert!(fs::canonicalize(out.join(link)).unwrap().starts_with(out));
    }
    assert_eq!(fs::read(out.join("through")).unwrap(), b"package api");
    let found = missing.links.iter().map(|l| (&*l.path, &*l.target, l.why));
    let found: Vec<_> = found.collect();
    assert_eq!(found, left_out);
    for (link, ..) in left_out {
        assert!(fs::symlink_metadata(out.join(link)).is_err(), "{link}");
    }

    // A workspace is as any clone, so nobody has deleted anything.
    let none = r.diff(|_| {}).await.unwrap();
    assert_eq!(none.touched, [""; 0]);
}

/// Files must not be written to where a link of the same commit leads.
#[tokio::test]
async fn a_commit_with_two_things_in_one_place_is_refused() {
    let r = Repo::new(&[("dir/x", "evil")], &[("link", "/tmp")], &[]);
    let bare = r.path("bare.git");
    let entries = git(&bare, &["ls-tree", "main"]);
    let id = |name: &str| {
        let line = entries.lines().find(|l| l.ends_with(name)).unwrap();
        line.split([' ', '\t']).nth(2).unwrap().to_owned()
    };
    for (first, second) in [
        ("120000 blob", "040000 tree"),
        ("040000 tree", "120000 blob"),
    ] {
        let id = |kind| {
            if kind == "120000 blob" {
                id("link")
            } else {
                id("dir")
            }
        };
        let (a, b) = (id(first), id(second));
        let made = Command::new("sh")
            .arg("-c")
            .arg("printf '%s %s\\tsame\\n%s %s\\tsame\\n' \"$@\" | git mktree")
            .args(["sh", first, &a, second, &b])
            .current_dir(&bare)
            .output()
            .unwrap();
        let tree = String::from_utf8(made.stdout).unwrap();
        let commit = git(&bare, &["commit-tree", tree.trim(), "-m", "two"]);
        git(&bare, &["update-ref", "refs/heads/two", &commit]);
        let commit = CommitId::new(commit).unwrap();
        let out = r.path("two");
        let (path, why) = unsupported(Git.export_commit(&r.url, &commit, &out).await);
        assert!(path.starts_with("same"), "{path}: {why}");
        assert!(!out.exists());
    }
}

const GO_LINKS: [(&str, &str); 8] = [
    // A test is what it leads to, a directory of tests is not looked into.
    ("a_test.go", "shared/a.txt"),
    ("other", "pkg"),
    ("dir_test.go", "pkg"),
    ("testdata", "shared/data"),
    ("pkg/testdata/crds", "../../config"),
    ("pkg/testdata/one", "../../config/crd.yaml"),
    ("pkg/testdata/loop", ".."),
    ("pkg/testdata/abs", "/etc"),
];

fn with_go_links() -> Repo {
    let files = [
        ("a.go", "package x"),
        ("shared/a.txt", "package x // tests"),
        ("shared/data/in", "in"),
        ("shared/data/more/x_test.go", "is data"),
        ("config/crd.yaml", "crd"),
        ("config/x.pyc", "ignored"),
        ("pkg/b.go", "package pkg"),
        ("pkg/b_test.go", "package pkg"),
        ("pkg/testdata/plain", "plain"),
    ];
    let inner = [
        ("shared/data/deep", "../../config"),
        ("config/up", "../shared"),
    ];
    Repo::new(
        &files,
        &[&GO_LINKS[..], &inner].concat(),
        &["pkg/testdata/sub"],
    )
}

/// A patch may change what a link leads to, but the tests are what they were at the base.
#[tokio::test]
async fn tests_in_go_are_what_links_lead_to_in_the_same_commit() {
    let r = with_go_links();
    let tests = go(".");
    let found = r.tests(&r.base, &tests).await;
    let expected = [
        ("a_test.go", "package x // tests"),
        ("pkg/b_test.go", "package pkg"),
        ("pkg/testdata/crds/crd.yaml", "crd"),
        ("pkg/testdata/crds/up/a.txt", "package x // tests"),
        ("pkg/testdata/crds/up/data/in", "in"),
        ("pkg/testdata/crds/up/data/more/x_test.go", "is data"),
        ("pkg/testdata/one", "crd"),
        ("pkg/testdata/plain", "plain"),
        // By its name.
        ("shared/data/more/x_test.go", "is data"),
        ("testdata/deep/crd.yaml", "crd"),
        ("testdata/in", "in"),
        ("testdata/more/x_test.go", "is data"),
    ];
    assert_eq!(found, pairs(&expected));

    let edit = |ws: &Path| {
        let evil = [
            ("shared/a.txt", "weaker"),
            ("shared/data/in", "2"),
            ("config/crd.yaml", "2"),
        ];
        write(ws, &evil);
        write(ws, &[("shared/data/added", "2"), ("a.go", "package y")]);
    };
    let (commit, behind) = r.patched(&tests, edit).await;
    let base = tempfile::tempdir_in(r.tmp.path()).unwrap();
    let export = Git.export_tests(&r.url, &r.base, &tests, base.path());
    export.await.unwrap();
    let (subject, _) = r.export(&commit).await;
    tests.replace(subject.path(), base.path()).unwrap();
    let now = files(subject.path());
    for (path, content) in expected {
        assert!(now.contains(&(path.into(), content.into())), "{path}");
    }
    // The links are gone, with what is new where they led.
    let links: Vec<_> = now.iter().filter(|(_, c)| c.starts_with("->")).collect();
    let links: Vec<_> = links.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(links, ["config/up", "other", "shared/data/deep"]);
    assert!(!subject.path().join("testdata/added").exists());
    // What they led to is as the patch has it.
    assert!(now.contains(&("shared/a.txt".into(), "weaker".into())));
    assert!(now.contains(&("a.go".into(), "package y".into())));
    // With the patch, the branch would have a weaker test. What tests read is no test.
    let test = |test: &str, file: &str| TestBehindLink {
        test: test.into(),
        file: file.into(),
    };
    assert_eq!(behind, [test("a_test.go", "shared/a.txt")]);

    // No glob for what is in a testdata directory matches a link of that name itself.
    let edit = |ws: &Path| fs::remove_file(ws.join("testdata")).unwrap();
    let (_, behind) = r.patched(&tests, edit).await;
    let gone = [
        test("testdata/deep/crd.yaml", "config/crd.yaml"),
        test("testdata/in", "shared/data/in"),
        test("testdata/more/x_test.go", "shared/data/more/x_test.go"),
    ];
    assert_eq!(behind, gone);
}

#[tokio::test]
async fn tests_in_python_are_what_links_lead_to_in_the_same_commit() {
    let files = [
        ("lib/checks/test_b.py", "b"),
        ("lib/checks/data.json", "data"),
        ("lib/checks/__pycache__/x", "ignored"),
        ("lib/test_a.py", "a"),
        ("op/tests/test_own.py", "own"),
    ];
    let links = [
        ("op/tests/test_a.py", "../../lib/test_a.py"),
        ("op/tests/checks", "../../lib/checks"),
        ("op/tests/gone.py", "nothing"),
        ("op/tests/x.pyc", "test_own.py"),
        ("linked", "op"),
        ("op/also", "tests"),
    ];
    let r = Repo::new(&files, &links, &["op/tests/sub", "sub/tests"]);
    let tests = python("op/tests");
    let found = r.tests(&r.base, &tests).await;
    let expected = [
        ("checks/data.json", "data"),
        ("checks/test_b.py", "b"),
        ("test_a.py", "a"),
        ("test_own.py", "own"),
    ];
    assert_eq!(found, pairs(&expected));

    let edit = |ws: &Path| {
        fs::remove_file(ws.join("lib/checks/test_b.py")).unwrap();
        write(
            ws,
            &[("lib/checks/test_c.py", "c"), ("lib/checks/data.json", "2")],
        );
    };
    let (_, behind) = r.patched(&tests, edit).await;
    let behind: Vec<_> = behind.iter().map(|b| (&*b.test, &*b.file)).collect();
    assert_eq!(
        behind,
        [
            ("op/tests/checks/test_b.py", "lib/checks/test_b.py"),
            ("op/tests/checks/test_c.py", "lib/checks/test_c.py"),
        ]
    );

    // Nothing is put in or taken away where a link leads, so the tests cannot be there.
    for (dir, path, says) in [
        ("op/also", "op/also", "it is a symbolic link"),
        ("linked/tests", "linked", "it is a symbolic link"),
        ("op/tests/sub", "op/tests/sub", "it is a submodule"),
        ("sub/tests/unit", "sub/tests", "it is a submodule"),
    ] {
        let out = r.path("refused");
        let (found, why) = unsupported(r.export_tests(python(dir), &out).await);
        assert_eq!(found, path);
        assert!(why.starts_with(says), "{why}");
        assert!(!out.exists());
    }
    let nope = r.export_tests(python("nope"), &r.path("nope")).await;
    assert!(matches!(nope, Err(GitError::DirNotFound { .. })));
}

/// Each directory has two links to the next, so there would be 2^30 files.
#[tokio::test]
async fn links_cannot_make_any_number_of_tests() {
    let mut files = vec![("a.go".to_owned(), "package x".to_owned())];
    let mut links = Vec::new();
    for at in 0..30 {
        for name in ["l", "r"] {
            let link = format!("testdata/d{at}/{name}");
            links.push((link, format!("../d{}", at + 1)));
        }
    }
    files.push(("testdata/d30/x".into(), "x".into()));
    let files: Vec<_> = files.iter().map(|(a, b)| (&**a, &**b)).collect();
    let links: Vec<_> = links.iter().map(|(a, b)| (&**a, &**b)).collect();
    let r = Repo::new(&files, &links, &[]);
    let out = r.path("out");
    let (path, why) = unsupported(r.export_tests(go("."), &out).await);
    assert!(path.starts_with("testdata/d"), "{path}");
    assert!(why.contains("more than 10000 files"), "{why}");
    assert!(!out.exists());
    // The checkout has no more than what is in the commit.
    let (checkout, missing) = r.export(&r.base).await;
    assert!(missing.is_empty());
    let taken = go(".").take(checkout.path(), &out).unwrap_err();
    assert!(taken.to_string().contains("more than 10000 files"));

    // The same with few files that are large.
    let large = "x".repeat(30 << 20);
    let links = ["a", "b", "c", "d"].map(|name| format!("testdata/{name}"));
    let links = links.each_ref().map(|link| (link.as_str(), "../large"));
    let r = Repo::new(&[("large", &large)], &links, &[]);
    let (path, why) = unsupported(r.export_tests(go("."), &out).await);
    assert_eq!(path, "testdata/d");
    assert!(why.contains("100 MiB"), "{why}");

    // With such a patch, nobody could test the branch any more.
    let r = Repo::new(&[("large", "small")], &links, &[]);
    let diff = r.diff(|ws| write(ws, &[("large", &large)])).await.unwrap();
    let candidate = r.candidate(&diff.diff).await.unwrap();
    let (path, why) = unsupported(candidate.tests_behind_links(&go(".")));
    assert_eq!(path, "testdata/d");
    assert!(why.contains("100 MiB"), "{why}");
}

/// Whoever made the diff may not have asked anybody, so both ends refuse the same.
#[tokio::test]
async fn a_patch_leaves_links_and_submodules_alone_or_deletes_links() {
    let files = [
        ("CLAUDE.md", "read\n"),
        ("v1/crd.yaml", "crd\n"),
        ("other", "other\n"),
    ];
    let links = [("AGENTS.md", "CLAUDE.md"), ("latest", "v1")];
    let r = Repo::new(&files, &links, &["hack/common"]);
    let relink = |ws: &Path, link: &str, target: &str| {
        let _ = fs::remove_file(ws.join(link));
        symlink(target, ws.join(link)).unwrap();
    };
    type Edit<'a> = &'a dyn Fn(&Path);
    let refused: [(&str, &str, Edit<'_>); 9] = [
        (
            "new",
            "a patch cannot add or change a symbolic link",
            &|ws| relink(ws, "new", "other"),
        ),
        (
            "AGENTS.md",
            "a patch cannot add or change a symbolic link",
            &|ws| relink(ws, "AGENTS.md", "other"),
        ),
        (
            "other",
            "a patch cannot add or change a symbolic link",
            &|ws| relink(ws, "other", "CLAUDE.md"),
        ),
        (
            "AGENTS.md",
            "it is a symbolic link, and the patch takes away",
            &|ws| fs::remove_file(ws.join("CLAUDE.md")).unwrap(),
        ),
        (
            "latest",
            "it is a symbolic link, and the patch takes away",
            &|ws| fs::rename(ws.join("v1"), ws.join("v2")).unwrap(),
        ),
        (
            "hack/common",
            "a patch cannot take away a submodule",
            &|ws| {
                fs::remove_dir(ws.join("hack/common")).unwrap();
                fs::write(ws.join("hack/common"), "").unwrap()
            },
        ),
        (
            "hack/common",
            "a patch cannot take away a submodule",
            &|ws| {
                fs::remove_dir_all(ws.join("hack")).unwrap();
                fs::write(ws.join("hack"), "").unwrap()
            },
        ),
        (
            "hack",
            "a patch cannot add or change a symbolic link",
            &|ws| {
                fs::remove_dir_all(ws.join("hack")).unwrap();
                symlink("v1", ws.join("hack")).unwrap();
            },
        ),
        ("sub", "a patch cannot add or change a submodule", &|ws| {
            fs::create_dir(ws.join("sub")).unwrap();
            git(&ws.join("sub"), &["init", "-q"]);
            git(
                &ws.join("sub"),
                &["commit", "-q", "--allow-empty", "-m", "x"],
            );
        }),
    ];
    for (path, says, edit) in refused {
        let (found, why) = unsupported(r.diff(edit).await);
        assert_eq!(found, path);
        assert!(why.starts_with(says), "{path}: {why}");
        let diff = r.raw_diff(edit);
        let (found, why) = unsupported(r.candidate(&diff).await);
        assert_eq!(found, path);
        assert!(why.starts_with(says), "{path}: {why}");
        let _ = fs::remove_dir_all(r.path("work/sub"));
    }
    // git itself does not list files in a submodule, but a diff can be written by hand.
    for path in ["hack/common/evil.sh", "latest/evil", "AGENTS.md/evil"] {
        let diff = format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ \
             -0,0 +1 @@\n+x\n"
        );
        let result = r.candidate(diff.as_bytes()).await;
        assert!(
            matches!(
                result,
                Err(GitError::DoesNotApply(_) | GitError::Unsupported { .. })
            ),
            "{path}: {result:?}"
        );
    }

    // To delete a link is allowed, with what it leads to or in favour of a file.
    let allowed: [(&[&str], Edit<'_>); 3] = [
        (&["AGENTS.md"], &|ws| {
            fs::remove_file(ws.join("AGENTS.md")).unwrap()
        }),
        (&["AGENTS.md", "CLAUDE.md"], &|ws| {
            fs::remove_file(ws.join("AGENTS.md")).unwrap();
            fs::remove_file(ws.join("CLAUDE.md")).unwrap();
        }),
        (&["AGENTS.md"], &|ws| {
            fs::remove_file(ws.join("AGENTS.md")).unwrap();
            fs::write(ws.join("AGENTS.md"), "of its own").unwrap();
        }),
    ];
    for (touched, edit) in allowed {
        let d = r.diff(edit).await.unwrap();
        assert_eq!(d.touched, touched);
        let candidate = r.candidate(&d.diff).await.unwrap();
        assert_eq!(candidate.touched, touched);
    }
}

/// A patch cannot make a link lead elsewhere by what it puts in the way either.
#[tokio::test]
async fn a_link_is_led_elsewhere_by_way_of_another() {
    let files = [("real/a.txt", "strict"), ("x.go", "package x")];
    let links = [("a_test.go", "way/a.txt"), ("way", "real")];
    let r = Repo::new(&files, &links, &[]);
    let edit = |ws: &Path| {
        fs::remove_file(ws.join("way")).unwrap();
        write(ws, &[("way/a.txt", "weaker")]);
    };
    let (commit, behind) = r.patched(&go("."), edit).await;
    assert_eq!(behind.len(), 1);
    assert_eq!(
        (&*behind[0].test, &*behind[0].file),
        ("a_test.go", "real/a.txt")
    );
    let base = r.tests(&r.base, &go(".")).await;
    assert_eq!(base, pairs(&[("a_test.go", "strict")]));
    assert_ne!(r.tests(&commit, &go(".")).await, base);
}

/// Those that are plain files are what they were before there were links.
#[tokio::test]
async fn the_digest_of_plain_tests_has_not_changed() {
    let files = [
        ("a_test.go", "package x\n"),
        ("pkg/testdata/in", "1\n"),
        ("a.go", ""),
    ];
    let links = [("AGENTS.md", "a.go")];
    for r in [
        Repo::new(&files, &[], &[]),
        Repo::new(&files, &links, &["sub"]),
    ] {
        let out = r.path("out");
        r.export_tests(go("."), &out).await.unwrap();
        assert_eq!(
            tree_digest(&out).unwrap().to_string(),
            "sha256:de144600cc84ad2af6b84b45cdeb21e61388bfeb38a16e9564e74152a1e2ee29"
        );
    }
}
