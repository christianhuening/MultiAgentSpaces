//! The git helpers against real repositories in temporary directories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use mas_core::Timestamp;
use mas_trust::TaskRole;
use mas_vocab::{
    tree_digest, Advance, BranchName, Candidate, CommitId, Framework, Git, GitError, RelPath,
    RepoDir, RepoUrl, TestFiles, TicketWork,
};
use tempfile::TempDir;

const AT: Timestamp = Timestamp(1_700_000_000_999);
const BINARY: &[u8] = &[0, 159, 146, 150, 0, 255, b'\n', 13];

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_AUTHOR_DATE", "1600000000 +0000")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_COMMITTER_DATE", "1600000000 +0000")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
}

fn write(root: &Path, files: &[(&str, &[u8])]) {
    for (rel, content) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn tests_in(dir: &str) -> TestFiles {
    TestFiles::new(Framework::PythonUnittest, RepoDir::new(dir).unwrap()).unwrap()
}

struct Repo {
    tmp: TempDir,
    url: RepoUrl,
    main: BranchName,
    base: CommitId,
}

impl Repo {
    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }
    fn bare(&self) -> PathBuf {
        self.path("b.git")
    }

    async fn new() -> Repo {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        write(
            &src,
            &[
                ("app/main.py", b"qty = 1\n"),
                ("app/old.py", b"old\n"),
                ("tests/test_a.py", b"assert True\n"),
                // Would falsify an export made with `git archive` or a checkout.
                (
                    ".gitattributes",
                    b"app/old.py export-ignore\n*.py eol=crlf\n",
                ),
                (".gitignore", b"*.log\n"),
                ("debug.log", b"ignored"),
                ("app/__pycache__/main.pyc", b"ignored"),
            ],
        );
        let bare = tmp.path().join("b.git");
        let main = BranchName::new("main").unwrap();
        let base = Git::new()
            .init_bare_from_dir(&src, &bare, &main)
            .await
            .unwrap();
        let url = RepoUrl::new(bare.to_str().unwrap()).unwrap();
        Repo {
            tmp,
            url,
            main,
            base,
        }
    }

    /// Clones, lets `edit` loose, and returns the diff.
    async fn diff(&self, name: &str, edit: impl FnOnce(&Path)) -> mas_vocab::WorkspaceDiff {
        let ws = self.path(name);
        Git.clone_at(&self.url, &self.base, &ws).await.unwrap();
        edit(&ws);
        Git.diff_workspace(&ws, &self.base).await.unwrap()
    }

    /// The diff of an edit made on top of `base`, wherever that commit can be found.
    async fn diff_on(&self, base: &CommitId, name: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
        let ws = self.path(name);
        Git.clone_at(&self.url, base, &ws).await.unwrap();
        write(&ws, files);
        Git.diff_workspace(&ws, base).await.unwrap().diff
    }

    async fn for_ticket(
        &self,
        base: &CommitId,
        diff: &[u8],
        role: TaskRole,
    ) -> Result<Candidate, GitError> {
        let work = TicketWork {
            ticket: "acme.shop.12+2",
            job: "3",
            role,
        };
        Git.build_for_ticket(&self.url, "B", base, diff, AT, work)
            .await
    }

    async fn candidate(&self, name: &str, content: &[u8]) -> CommitId {
        let d = self
            .diff(name, |ws| write(ws, &[("app/main.py", content)]))
            .await;
        let c = Git
            .build_candidate(&self.url, "B", &self.base, &d.diff, AT)
            .await
            .unwrap();
        Git.publish(&c).await.unwrap();
        c.commit
    }
}

#[tokio::test]
async fn init_is_deterministic_and_branch_heads_are_found() {
    let (a, b) = (Repo::new().await, Repo::new().await);
    assert_eq!(a.base, b.base);
    let head = Git.branch_head(&a.url, &a.main).await.unwrap();
    assert_eq!(head.as_ref(), Some(&a.base));
    assert_eq!(
        git(&a.bare(), &["ls-tree", "-r", "--name-only", "main"]),
        ".gitattributes\n.gitignore\napp/main.py\napp/old.py\ntests/test_a.py"
    );
    // A ref that merely ends in the name asked for is not it.
    let trap = "refs/heads/x/refs/heads/other";
    git(&a.bare(), &["update-ref", trap, a.base.as_str()]);
    let other = BranchName::new("other").unwrap();
    assert_eq!(Git.branch_head(&a.url, &other).await.unwrap(), None);
    // Not into something that exists.
    let (src, bare) = (a.path("src"), a.bare());
    let again = Git.init_bare_from_dir(&src, &bare, &a.main).await;
    assert!(again.is_err());
}

#[tokio::test]
async fn existence_checks() {
    let r = Repo::new().await;
    let none = CommitId::new("0123456789012345678901234567890123456789").unwrap();
    let dir = |p| RelPath::new(p).unwrap();
    assert!(Git.commit_exists(&r.url, &r.base).await.unwrap());
    assert!(!Git.commit_exists(&r.url, &none).await.unwrap());
    let gone = RepoUrl::new("/nonexistent/x.git").unwrap();
    assert!(matches!(
        Git.commit_exists(&gone, &r.base).await,
        Err(GitError::Command { .. })
    ));
    assert!(Git.branch_head(&gone, &r.main).await.is_err());
    for (path, want) in [("tests", true), ("nope", false), ("app/main.py", false)] {
        let got = Git.dir_exists(&r.url, &r.base, &dir(path)).await.unwrap();
        assert_eq!(got, want, "{path}");
    }
    assert!(matches!(
        Git.dir_exists(&r.url, &none, &dir("tests")).await,
        Err(GitError::CommitNotFound(_))
    ));
    // The id of a tree is not a commit.
    let tree = git(&r.bare(), &["rev-parse", "main^{tree}"]);
    let tree = CommitId::new(tree).unwrap();
    assert!(!Git.commit_exists(&r.url, &tree).await.unwrap());
}

#[tokio::test]
async fn diff_covers_untracked_binary_deleted_and_renamed_files() {
    let r = Repo::new().await;
    let edit = |ws: &Path| {
        write(
            ws,
            &[
                ("new/file.txt", b"hello\n"),
                ("new/blob.bin", BINARY),
                ("app/w\u{fc}rfel datei.py", b"x\n"),
                ("run.log", b"ignored by the repository"),
                ("tests/__pycache__/t.pyc", b"ignored always"),
            ],
        );
        fs::rename(ws.join("app/old.py"), ws.join("app/renamed.py")).unwrap();
        // What an agent does to its own repository has no influence.
        write(ws, &[(".git/info/exclude", b"new/\n")]);
        git(ws, &["add", "new/file.txt", "-f"]);
        git(ws, &["commit", "-qm", "agent"]);
        git(ws, &["config", "diff.external", "false"]);
    };
    let d = r.diff("ws", edit).await;
    assert_eq!(
        d.touched,
        [
            "app/old.py",
            "app/renamed.py",
            "app/w\u{fc}rfel datei.py",
            "new/blob.bin",
            "new/file.txt"
        ]
    );
    let c = Git
        .build_candidate(&r.url, "B", &r.base, &d.diff, AT)
        .await
        .unwrap();
    assert_eq!(c.touched, d.touched);
    for existing in [&d.existing, &c.existing] {
        assert_eq!(existing, &["app/old.py"]);
    }
    Git.publish(&c).await.unwrap();
    let out = r.path("out");
    Git.export_commit(&r.url, &c.commit, &out).await.unwrap();
    assert_eq!(fs::read(out.join("new/blob.bin")).unwrap(), BINARY);
    assert_eq!(fs::read(out.join("new/file.txt")).unwrap(), b"hello\n");
    assert!(!out.join("app/old.py").exists());

    let clean = r.diff("clean", |_| {}).await;
    assert!(clean.diff.is_empty() && clean.touched.is_empty());
}

/// Whatever is done to a file, it was there before.
#[cfg(unix)]
#[tokio::test]
async fn new_files_are_told_from_those_that_are_changed() {
    use std::os::unix::fs::PermissionsExt;
    let r = Repo::new().await;
    let edit = |ws: &Path| {
        let executable = fs::Permissions::from_mode(0o755);
        fs::set_permissions(ws.join("app/main.py"), executable).unwrap();
        // A directory in the place of a file.
        fs::remove_file(ws.join("app/old.py")).unwrap();
        write(ws, &[("app/old.py/x.py", b"x\n"), ("app/new.py", b"y\n")]);
    };
    let d = r.diff("ws", edit).await;
    let build = Git.build_candidate(&r.url, "B", &r.base, &d.diff, AT);
    let c = build.await.unwrap();
    for (touched, existing) in [(d.touched, d.existing), (c.touched, c.existing)] {
        let all = ["app/main.py", "app/new.py", "app/old.py", "app/old.py/x.py"];
        assert_eq!(touched, all);
        assert_eq!(existing, ["app/main.py", "app/old.py"]);
    }
}

#[tokio::test]
async fn candidates_are_reproducible() {
    let r = Repo::new().await;
    let edit = |ws: &Path| write(ws, &[("app/main.py", b"quantity = 1\n")]);
    let (one, two) = (r.diff("one", edit).await, r.diff("two", edit).await);
    assert_eq!(one, two);
    let build = |realm: &'static str, at| {
        let (url, base, diff) = (&r.url, &r.base, &one.diff);
        async move { Git.build_candidate(url, realm, base, diff, at).await }
    };
    let a = build("B", AT).await.unwrap();
    let b = build("B", AT).await.unwrap();
    assert_eq!(a.commit, b.commit);
    assert_ne!(a.commit, build("C", AT).await.unwrap().commit);
    let later = build("B", Timestamp(AT.0 + 1000)).await.unwrap();
    assert_ne!(a.commit, later.commit);
    assert!(build("B>\n", AT).await.is_err());
    // Not published yet; then twice.
    assert!(!Git.commit_exists(&r.url, &a.commit).await.unwrap());
    Git.publish(&a).await.unwrap();
    Git.publish(&b).await.unwrap();
    let name = format!("refs/mas/candidates/{}", a.commit);
    let bare = r.bare();
    assert_eq!(git(&bare, &["rev-parse", &name]), a.commit.as_str());
    assert_eq!(
        git(&bare, &["show", "-s", "--format=%an|%cn|%at|%ct|%P", &name]),
        format!("mas-merge B|mas-merge B|1700000000|1700000000|{}", r.base)
    );
    assert_eq!(git(&bare, &["rev-parse", "main"]), r.base.as_str());
}

const NEW_TEST: &[(&str, &[u8])] = &[("tests/test_b.py", b"import app.b\n")];
const NEW_CODE: &[(&str, &[u8])] = &[("app/b.py", b"b = 1\n")];

/// The tests are committed first and the code on top of them, before the branch has either.
#[tokio::test]
async fn code_is_built_on_tests_that_are_on_no_branch() {
    let r = Repo::new().await;
    let tests = r.diff_on(&r.base, "tests", NEW_TEST).await;
    let t = r.for_ticket(&r.base, &tests, TaskRole::Test).await.unwrap();
    assert_eq!(t.touched, ["tests/test_b.py"]);
    // Nobody can begin with a commit that has not been published.
    let early = Git.clone_at(&r.url, &t.commit, &r.path("early")).await;
    assert!(matches!(early, Err(GitError::CommitNotFound(c)) if c == t.commit));
    let code = r.diff_on(&r.base, "code-on-base", NEW_CODE).await;
    let early = r.for_ticket(&t.commit, &code, TaskRole::Code).await;
    assert!(matches!(early, Err(GitError::CommitNotFound(c)) if c == t.commit));
    Git.publish(&t).await.unwrap();

    // The worker of the code finds the tests in its checkout, and its diff is without them.
    let code = r.diff_on(&t.commit, "code", NEW_CODE).await;
    assert!(r.path("code").join("tests/test_b.py").exists());
    let c = r
        .for_ticket(&t.commit, &code, TaskRole::Code)
        .await
        .unwrap();
    assert_eq!(c.touched, ["app/b.py"]);
    Git.publish(&c).await.unwrap();
    assert_eq!(
        git(&r.bare(), &["log", "--format=%H", c.commit.as_str()]),
        format!("{}\n{}\n{}", c.commit, t.commit, r.base)
    );

    // Whoever builds them again gets the same two, and other roles or jobs give others.
    let again = r.for_ticket(&r.base, &tests, TaskRole::Test).await.unwrap();
    assert_eq!(again.commit, t.commit);
    let again = r
        .for_ticket(&t.commit, &code, TaskRole::Code)
        .await
        .unwrap();
    assert_eq!(again.commit, c.commit);
    let other = r.for_ticket(&r.base, &tests, TaskRole::Code).await.unwrap();
    assert_ne!(other.commit, t.commit);

    // The branch gets both at once.
    let head = || async { Git.branch_head(&r.url, &r.main).await.unwrap().unwrap() };
    assert_eq!(head().await, r.base);
    let moved = Git.advance_branch(&r.url, &r.main, &r.base, &c.commit);
    assert_eq!(moved.await.unwrap(), Advance::Moved);
    assert_eq!(head().await, c.commit);
}

/// Both diffs are built again on what others have merged since.
#[tokio::test]
async fn tests_and_code_follow_the_branch_or_say_which_does_not() {
    let r = Repo::new().await;
    let tests = r.diff_on(&r.base, "tests", NEW_TEST).await;
    let t = r.for_ticket(&r.base, &tests, TaskRole::Test).await.unwrap();
    Git.publish(&t).await.unwrap();
    let code = r.diff_on(&t.commit, "code", NEW_CODE).await;

    let others = |files: &'static [(&'static str, &'static [u8])]| {
        let (r, name) = (&r, files[0].0.replace('/', "-"));
        async move {
            let diff = r.diff_on(&r.base, &name, files).await;
            let head = Git.build_candidate(&r.url, "B", &r.base, &diff, AT).await;
            let head = head.unwrap();
            Git.publish(&head).await.unwrap();
            head.commit
        }
    };
    let head = others(&[("app/main.py", b"qty = 2\n")]).await;
    let new_t = r.for_ticket(&head, &tests, TaskRole::Test).await.unwrap();
    Git.publish(&new_t).await.unwrap();
    let new_c = r.for_ticket(&new_t.commit, &code, TaskRole::Code).await;
    let new_c = new_c.unwrap();
    Git.publish(&new_c).await.unwrap();
    let show = |path: &str| {
        let at = format!("{}:{path}", new_c.commit);
        git(&r.bare(), &["show", &at])
    };
    assert_eq!(show("app/main.py"), "qty = 2");
    assert_eq!(show("app/b.py"), "b = 1");
    assert_eq!(show("tests/test_b.py"), "import app.b");
    assert_ne!((&new_t.commit, &new_c.commit), (&t.commit, &head));

    let head = others(&[("tests/test_b.py", b"pass\n")]).await;
    let stale = r.for_ticket(&head, &tests, TaskRole::Test).await;
    assert!(matches!(stale, Err(GitError::DoesNotApply(_))), "{stale:?}");
    let head = others(&[("app/b.py", b"b = 2\n")]).await;
    let new_t = r.for_ticket(&head, &tests, TaskRole::Test).await.unwrap();
    Git.publish(&new_t).await.unwrap();
    let stale = r.for_ticket(&new_t.commit, &code, TaskRole::Code).await;
    assert!(matches!(stale, Err(GitError::DoesNotApply(_))), "{stale:?}");
}

/// Hosts act on what a message says, "fixes #1" for instance, and commits without a ticket have to
/// stay the ones they have always been.
#[tokio::test]
async fn a_message_names_the_ticket_and_nothing_that_somebody_wrote() {
    let r = Repo::new().await;
    let diff = r.diff_on(&r.base, "ws", NEW_TEST).await;
    let message = |c: Candidate| {
        let bare = r.bare();
        async move {
            Git.publish(&c).await.unwrap();
            git(&bare, &["show", "-s", "--format=%B", c.commit.as_str()])
        }
    };
    let digest = mas_trust::Digest::of_bytes(&diff);
    let plain = Git.build_candidate(&r.url, "B", &r.base, &diff, AT).await;
    let plain = message(plain.unwrap()).await;
    assert_eq!(plain, format!("mas-merge B: {digest}"));
    for (role, what) in [(TaskRole::Test, "tests"), (TaskRole::Code, "code")] {
        let c = r.for_ticket(&r.base, &diff, role).await.unwrap();
        assert_eq!(
            message(c).await,
            format!("acme.shop.12+2 job 3: {what}\n\nmas-merge B: {digest}")
        );
    }
    let good = TicketWork {
        ticket: "t",
        job: "1",
        role: TaskRole::Code,
    };
    for work in [
        TicketWork {
            ticket: "t\n\nfixes #1",
            ..good
        },
        TicketWork { job: "", ..good },
        TicketWork {
            role: TaskRole::Answer,
            ..good
        },
        TicketWork {
            role: TaskRole::Adapt,
            ..good
        },
    ] {
        let built = Git.build_for_ticket(&r.url, "B", &r.base, &diff, AT, work);
        assert!(matches!(built.await, Err(GitError::Invalid(_))), "{work:?}");
    }
}

/// Whoever writes the code begins with what has been merged since its tests were accepted.
#[tokio::test]
async fn tests_can_be_cloned_on_top_of_another_head() {
    let r = Repo::new().await;
    let binary: &[(&str, &[u8])] = &[
        ("tests/test_a.py", b"changed\n"),
        ("tests/data", BINARY),
        ("tests/new.py", b"x = 1\r\n"),
    ];
    let diff = r.diff_on(&r.base, "tests", binary).await;
    let tests = r.for_ticket(&r.base, &diff, TaskRole::Test).await.unwrap();
    Git.publish(&tests).await.unwrap();
    let there = r.path("there");
    let on = Git.clone_on(&r.url, &tests.commit, &r.base, &there).await;
    assert_eq!(on.unwrap(), tests.commit);
    assert_eq!(git(&there, &["rev-parse", "HEAD"]), tests.commit.as_str());

    let head = r.candidate("merged", b"merged\n").await;
    let ws = r.path("moved");
    let on = Git.clone_on(&r.url, &tests.commit, &head, &ws).await;
    let on = on.unwrap();
    let built = r.for_ticket(&head, &diff, TaskRole::Test).await.unwrap();
    assert_eq!(on, built.commit, "the one that the merge actor makes");
    assert_eq!(git(&ws, &["rev-parse", "HEAD"]), on.as_str());
    assert_eq!(git(&ws, &["rev-parse", "HEAD^"]), head.as_str());
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert_eq!(fs::read(ws.join("app/main.py")).unwrap(), b"merged\n");
    for (path, content) in binary {
        assert_eq!(fs::read(ws.join(path)).unwrap(), *content, "{path}");
    }
    write(&ws, &[("app/new.py", b"")]);
    let work = Git.diff_workspace(&ws, &on).await.unwrap();
    assert_eq!(work.touched, ["app/new.py"]);

    // Where it has no place any more, nothing is cloned.
    let other = r.diff_on(&r.base, "other", &[("tests/test_a.py", b"no\n")]);
    let other = other.await;
    for (diff, name) in [(other, "changed"), (diff, "there already")] {
        let head = r.for_ticket(&r.base, &diff, TaskRole::Test).await.unwrap();
        Git.publish(&head).await.unwrap();
        // The other one has the same content, and a commit of its own.
        let on_top = r.diff_on(&head.commit, name, &[("app/x.py", b"x\n")]).await;
        let head = r.for_ticket(&head.commit, &on_top, TaskRole::Code).await;
        let head = head.unwrap();
        Git.publish(&head).await.unwrap();
        let ws = r.path(&format!("{name} on"));
        let on = Git.clone_on(&r.url, &tests.commit, &head.commit, &ws).await;
        assert!(matches!(on, Err(GitError::DoesNotApply(_))), "{on:?}");
        assert!(!ws.exists());
    }
    let gone = CommitId::new("1".repeat(40)).unwrap();
    for (commit, head) in [(&gone, &head), (&tests.commit, &gone)] {
        let on = Git.clone_on(&r.url, commit, head, &r.path("no")).await;
        assert!(matches!(on, Err(GitError::CommitNotFound(c)) if c == gone));
    }
}

/// A manual clock often starts at 0, and git reads small numbers as something else than
/// seconds unless told.
#[tokio::test]
async fn candidates_can_have_any_time_from_1970_on() {
    let r = Repo::new().await;
    let d = r
        .diff("ws", |ws| write(ws, &[("app/main.py", b"1\n")]))
        .await;
    let build = |at| Git.build_candidate(&r.url, "B", &r.base, &d.diff, Timestamp(at));
    for ms in [0, 1_000_000, 86_400_000, 99_999_999_000, 100_000_000_000] {
        let c = build(ms).await.unwrap_or_else(|e| panic!("{ms}: {e}"));
        Git.publish(&c).await.unwrap();
        let shown = git(
            &r.bare(),
            &["show", "-s", "--format=%at %ct", c.commit.as_str()],
        );
        assert_eq!(shown, format!("{0} {0}", ms / 1000));
    }
    assert!(matches!(build(-1).await, Err(GitError::Invalid(_))));
}

#[tokio::test]
async fn attributes_do_not_change_content_on_the_way() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let files: [(&str, &[u8]); 5] = [
        ("legacy.txt", b"one\r\ntwo\r\n"),
        ("unix.bat", b"one\ntwo\n"),
        ("id.c", b"$Id: something$\n"),
        ("wide.u16", b"plain\n"),
        (
            ".gitattributes",
            b"*.txt text\n*.bat text eol=crlf\n*.c ident\n*.u16 text working-tree-encoding=UTF-16\n",
        ),
    ];
    write(&src, &files);
    let main = BranchName::new("main").unwrap();
    let bare = tmp.path().join("b.git");
    let base = Git.init_bare_from_dir(&src, &bare, &main).await.unwrap();
    let url = RepoUrl::new(bare.to_str().unwrap()).unwrap();
    let ws = tmp.path().join("ws");
    Git.clone_at(&url, &base, &ws).await.unwrap();
    for (name, content) in files {
        assert_eq!(fs::read(ws.join(name)).unwrap(), content, "{name}");
    }
    // An agent that did nothing has changed nothing, in its own eyes too.
    let none = Git.diff_workspace(&ws, &base).await.unwrap();
    assert_eq!(none.touched, [""; 0]);
    assert!(none.diff.is_empty());
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");

    // Nor is what it writes converted.
    write(&ws, &[("new.txt", b"a\r\nb\n")]);
    let d = Git.diff_workspace(&ws, &base).await.unwrap();
    assert_eq!(d.touched, ["new.txt"]);
    let c = Git
        .build_candidate(&url, "B", &base, &d.diff, AT)
        .await
        .unwrap();
    Git.publish(&c).await.unwrap();
    let out = tmp.path().join("out");
    Git.export_commit(&url, &c.commit, &out).await.unwrap();
    assert_eq!(fs::read(out.join("new.txt")).unwrap(), b"a\r\nb\n");
}

/// What the workspace diff leaves out is what tree digests leave out.
#[tokio::test]
async fn only_bytecode_is_missing_from_a_diff() {
    let r = Repo::new().await;
    let edit = |ws: &Path| {
        write(
            ws,
            &[
                ("x.pyc/evil.py", b"x\n"),
                ("app/y.pyc/deep/evil.py", b"x\n"),
                ("x.pyc/stale.pyc", b"x"),
                ("x.pyc/__pycache__/any", b"x"),
                ("app/stale.pyc", b"x"),
            ],
        );
    };
    let d = r.diff("ws", edit).await;
    assert_eq!(d.touched, ["app/y.pyc/deep/evil.py", "x.pyc/evil.py"]);
}

#[tokio::test]
async fn bad_diffs_are_told_apart() {
    let r = Repo::new().await;
    let build = |diff: Vec<u8>| {
        let (url, base) = (&r.url, &r.base);
        async move { Git.build_candidate(url, "B", base, &diff, AT).await }
    };
    assert!(matches!(build(vec![]).await, Err(GitError::EmptyDiff)));
    let garbage = build(b"not a diff".to_vec()).await;
    assert!(matches!(garbage, Err(GitError::DoesNotApply(_))));
    let new_file = |path: &str, mode: &str| {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode {mode}\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+x\n"
        )
        .into_bytes()
    };
    assert!(build(new_file("fine", "100644")).await.is_ok());
    for path in ["../evil", ".git/hooks/x", "a/../../evil", "/etc/evil"] {
        let result = build(new_file(path, "100644")).await;
        assert!(
            matches!(result, Err(GitError::DoesNotApply(_))),
            "{path}: {result:?}"
        );
    }
    let link = build(new_file("tests", "120000")).await;
    assert!(link.is_err());
    let link = build(new_file("link", "120000")).await;
    assert!(
        matches!(link, Err(GitError::Unsupported { .. })),
        "{link:?}"
    );
}

#[tokio::test]
async fn advancing_is_a_compare_and_swap() {
    let r = Repo::new().await;
    let first = r.candidate("one", b"1\n").await;
    let second = r.candidate("two", b"2\n").await;
    let advance = |to: &CommitId| {
        let (url, main, base, to) = (&r.url, &r.main, &r.base, to.clone());
        async move { Git.advance_branch(url, main, base, &to).await }
    };
    // Both race from the same base: exactly one wins.
    let (a, b) = tokio::join!(advance(&first), advance(&second));
    let (won, lost, loser) = if a.is_ok() {
        (&first, b, &second)
    } else {
        (&second, a, &first)
    };
    match lost {
        Err(GitError::BranchMoved {
            expected, actual, ..
        }) => {
            assert_eq!(expected, r.base);
            assert_eq!(actual.as_ref(), Some(won));
        }
        other => panic!("{other:?}"),
    }
    let head = || async { Git.branch_head(&r.url, &r.main).await.unwrap() };
    assert_eq!(head().await.as_ref(), Some(won));
    // Repeating the winner is recognised, repeating the loser still fails.
    assert_eq!(advance(won).await.unwrap(), Advance::AlreadyThere);
    assert!(advance(loser).await.is_err());
    assert_eq!(head().await.as_ref(), Some(won));

    // Going back is not advancing.
    let back = Git.advance_branch(&r.url, &r.main, won, &r.base).await;
    assert!(matches!(back, Err(GitError::Invalid(_))));
    let absent = BranchName::new("absent").unwrap();
    let absent = Git.advance_branch(&r.url, &absent, &r.base, won).await;
    assert!(matches!(
        absent,
        Err(GitError::BranchMoved { actual: None, .. })
    ));
}

#[tokio::test]
async fn the_history_of_a_commit_is_searched_at_the_remote() {
    let r = Repo::new().await;
    let g = Git::new();
    let ws = r.path("ws");
    g.clone_at(&r.url, &r.base, &ws).await.unwrap();
    let mut commits = Vec::new();
    for content in ["one", "two"] {
        fs::write(ws.join("app/main.py"), content).unwrap();
        let diff = g.diff_workspace(&ws, &r.base).await.unwrap().diff;
        let c = g.build_candidate(&r.url, "B", &r.base, &diff, AT).await;
        let c = c.unwrap();
        g.publish(&c).await.unwrap();
        commits.push(c.commit);
    }
    let absent = CommitId::new("0123456789012345678901234567890123456789").unwrap();
    for (head, commit, want) in [
        (&commits[0], &commits[0], true),
        (&commits[0], &r.base, true),
        (&r.base, &commits[0], false),
        // The remote has it, but on another line of history.
        (&commits[0], &commits[1], false),
        (&commits[0], &absent, false),
    ] {
        let found = g.contains(&r.url, head, commit).await.unwrap();
        assert_eq!(found, want, "{commit} in {head}");
    }
    let unknown = g.contains(&r.url, &absent, &r.base).await;
    assert!(matches!(unknown, Err(GitError::CommitNotFound(_))));
}

#[tokio::test]
async fn export_and_overlay_give_the_committed_trees() {
    let r = Repo::new().await;
    let edit = |ws: &Path| {
        write(
            ws,
            &[
                ("app/main.py", b"quantity = 1\n"),
                ("tests/test_a.py", b"cheat\n"),
                ("tests/test_extra.py", b"cheat\n"),
            ],
        )
    };
    let d = r.diff("ws", edit).await;
    let c = Git
        .build_candidate(&r.url, "B", &r.base, &d.diff, AT)
        .await
        .unwrap();
    Git.publish(&c).await.unwrap();

    let out = r.path("out");
    Git.export_commit(&r.url, &r.base, &out).await.unwrap();
    assert!(!out.join(".git").exists());
    // Raw content, whatever .gitattributes says.
    assert_eq!(fs::read(out.join("app/main.py")).unwrap(), b"qty = 1\n");
    assert_eq!(fs::read(out.join("app/old.py")).unwrap(), b"old\n");
    let again = Git.export_commit(&r.url, &r.base, &out).await;
    assert!(again.is_err(), "the directory is not fresh");

    let subject = r.path("subject");
    Git.export_commit(&r.url, &c.commit, &subject)
        .await
        .unwrap();
    let tests = tests_in("tests");
    assert_ne!(
        tree_digest(&subject.join("tests")).unwrap(),
        tree_digest(&out.join("tests")).unwrap()
    );
    let from_base = r.path("from-base");
    Git.export_tests(&r.url, &r.base, &tests, &from_base)
        .await
        .unwrap();
    tests.replace(&subject, &from_base).unwrap();
    assert_eq!(
        tree_digest(&subject.join("tests")).unwrap(),
        tree_digest(&out.join("tests")).unwrap()
    );
    assert!(!subject.join("tests/test_extra.py").exists());
    assert_eq!(
        fs::read(subject.join("app/main.py")).unwrap(),
        b"quantity = 1\n"
    );
    let nope = r.path("nope");
    assert!(matches!(
        Git.export_tests(&r.url, &r.base, &tests_in("nope"), &nope)
            .await,
        Err(GitError::DirNotFound { .. })
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn links_neither_leave_nor_enter_a_tree() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let r = Repo::new().await;
    let outside = r.path("outside");
    write(&outside, &[("test_a.py", b"precious")]);

    // A commit with a link, made by hand.
    let ws = r.path("ws");
    Git.clone_at(&r.url, &r.base, &ws).await.unwrap();
    symlink(&outside, ws.join("link")).unwrap();
    assert!(matches!(
        Git.diff_workspace(&ws, &r.base).await,
        Err(GitError::Unsupported { .. })
    ));
    git(&ws, &["add", "-A"]);
    git(&ws, &["commit", "-qm", "link"]);
    let commit = CommitId::new(git(&ws, &["rev-parse", "HEAD"])).unwrap();
    git(&ws, &["push", "-q", r.url.as_str(), "HEAD:refs/heads/link"]);
    let out = r.path("out");
    let missing = Git.export_commit(&r.url, &commit, &out).await.unwrap();
    assert_eq!(missing.links.len(), 1);
    assert_eq!(missing.links[0].path, "link");
    assert!(fs::symlink_metadata(out.join("link")).is_err());

    // Putting the tests back does not write through a link in the export.
    let root = r.path("root");
    fs::create_dir(&root).unwrap();
    symlink(&outside, root.join("tests")).unwrap();
    let (tests, from_base) = (tests_in("tests"), r.path("from-base"));
    Git.export_tests(&r.url, &r.base, &tests, &from_base)
        .await
        .unwrap();
    tests.replace(&root, &from_base).unwrap();
    assert!(root.join("tests/test_a.py").is_file());
    assert_eq!(fs::read(outside.join("test_a.py")).unwrap(), b"precious");

    // The executable bit survives a patch.
    let ws = r.path("exec");
    Git.clone_at(&r.url, &r.base, &ws).await.unwrap();
    write(&ws, &[("run.sh", b"#!/bin/sh\n")]);
    fs::set_permissions(ws.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let d = Git.diff_workspace(&ws, &r.base).await.unwrap();
    let c = Git
        .build_candidate(&r.url, "B", &r.base, &d.diff, AT)
        .await
        .unwrap();
    Git.publish(&c).await.unwrap();
    let out = r.path("exec-out");
    Git.export_commit(&r.url, &c.commit, &out).await.unwrap();
    let mode = fs::metadata(out.join("run.sh")).unwrap().permissions();
    assert_ne!(mode.mode() & 0o100, 0);
}

/// The helpers take validated types only, so hostile strings never get as far as a git
/// command line.
#[test]
fn hostile_refs_cannot_be_expressed() {
    for bad in ["--upload-pack=touch /tmp/x", "-x", "a..b", "main\nx", ""] {
        assert!(BranchName::new(bad).is_err(), "{bad:?}");
        assert!(CommitId::new(bad).is_err(), "{bad:?}");
        assert!(RepoUrl::new(bad).is_err(), "{bad:?}");
    }
    assert!(serde_json::from_str::<BranchName>("\"--upload-pack=x\"").is_err());
}

/// Actors run these on spawned tasks.
#[test]
fn futures_are_send() {
    fn send<T: Send>(_: T) {}
    let (url, p) = (RepoUrl::new("/x").unwrap(), Path::new("/x"));
    let c = CommitId::new("0".repeat(40)).unwrap();
    let (b, d) = (BranchName::new("b").unwrap(), RelPath::new("d").unwrap());
    send(Git.init_bare_from_dir(p, p, &b));
    send(Git.branch_head(&url, &b));
    send(Git.dir_exists(&url, &c, &d));
    send(Git.export_commit(&url, &c, p));
    send(Git.export_tests(&url, &c, &tests_in("d"), p));
    send(Git.clone_at(&url, &c, p));
    send(Git.diff_workspace(p, &c));
    send(Git.build_candidate(&url, "B", &c, b"", AT));
    send(Git.advance_branch(&url, &b, &c, &c));
}
