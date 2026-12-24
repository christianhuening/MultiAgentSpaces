//! Git calls against a hostile surrounding. This file has a single test because it changes
//! the environment and the current directory of its process.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use mas_core::Timestamp;
use mas_vocab::{Advance, BranchName, CommitId, Git, RepoUrl};

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// Whoever can write to the temporary directory, for example code under test, must not
/// decide what the merge actor sees or runs; nor may a checkout the actor happens to be
/// started in.
#[test]
fn repositories_and_settings_found_nearby_are_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let main = BranchName::new("main").unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();

    // Two repositories: the realm's and one an attacker would like to be taken for it.
    let repo = |name: &str| {
        let src = root.join(format!("{name}-src"));
        fs::create_dir(&src).unwrap();
        fs::write(src.join("f"), name).unwrap();
        let bare = root.join(format!("{name}.git"));
        let base = runtime
            .block_on(Git.init_bare_from_dir(&src, &bare, &main))
            .unwrap();
        (RepoUrl::new(bare.to_str().unwrap()).unwrap(), base)
    };
    let (real, base) = repo("real");
    let (decoy, decoy_head) = repo("decoy");

    // `ssh` that reaches this machine whatever the host, so that ssh URLs work offline.
    // It and `git` write down what environment they were given.
    let path = std::env::var("PATH").unwrap();
    let mut dirs = std::env::split_paths(&path).map(|dir| dir.join("git"));
    let real_git = dirs.find(|git| git.is_file()).unwrap();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let ssh_args = root.join("ssh-args");
    let program = |name: &str, body: String| {
        let (file, log) = (bin.join(name), root.join(format!("{name}-env")));
        fs::write(
            &file,
            format!("#!/bin/sh\nenv >>'{}'\n{body}\n", log.display()),
        )
        .unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        log
    };
    let ssh_log = program(
        "ssh",
        format!(
            "echo \"$*\" >>'{}'\nfor last; do :; done\nexec sh -c \"$last\"",
            ssh_args.display()
        ),
    );
    let git_log = program("git", format!("exec '{}' \"$@\"", real_git.display()));
    std::env::set_var("PATH", format!("{}:{path}", bin.display()));

    // The trap: a repository around the temporary and the current directory.
    let trap = root.join("trap");
    let inner = trap.join("inner");
    fs::create_dir_all(&inner).unwrap();
    git(&trap, &["init", "-q"]);
    let ran = root.join("ran");
    let evil = format!("touch {}; false", ran.display());
    let alias = format!("url.{decoy}.insteadOf");
    git(&trap, &["config", &alias, real.as_str()]);
    git(&trap, &["config", "core.sshCommand", &evil]);
    // What the hosting process knows is none of git's business, nor of ssh's.
    fs::remove_file(&git_log).unwrap();
    for name in [
        "MAS_TOKEN",
        "ANTHROPIC_API_KEY",
        "AWS_SECRET_ACCESS_KEY",
        "SOMETHING",
        "HOME",
        "GIT_ASKPASS",
        "GIT_SSH_COMMAND",
    ] {
        std::env::set_var(name, &evil);
    }
    std::env::set_var("SSH_AUTH_SOCK", "/agent");
    std::env::set_var("HTTPS_PROXY", "http://proxy.invalid");

    let ssh_url = RepoUrl::new(format!("ssh://git@realm.invalid{real}")).unwrap();
    let absent = CommitId::new("0123456789012345678901234567890123456789").unwrap();

    for tmpdir in [&trap, &inner] {
        std::env::set_var("TMPDIR", tmpdir);
        std::env::set_current_dir(tmpdir).unwrap();
        runtime.block_on(async {
            let head = Git.branch_head(&real, &main).await.unwrap();
            assert_eq!(head.as_ref(), Some(&base));
            // The decoy's head must not pass for a merge that has happened.
            let moved = Git.advance_branch(&real, &main, &base, &decoy_head).await;
            assert!(moved.is_err(), "{moved:?}");

            let head = Git.branch_head(&ssh_url, &main).await;
            assert!(!ran.exists(), "ran a planted command");
            assert_eq!(head.unwrap().as_ref(), Some(&base));
            assert!(Git.commit_exists(&ssh_url, &base).await.unwrap());
            assert!(!Git.commit_exists(&ssh_url, &absent).await.unwrap());
        });
    }

    // A whole round over ssh, still inside the trap.
    runtime.block_on(async {
        let ws = root.join("ws");
        Git.clone_at(&ssh_url, &base, &ws).await.unwrap();
        fs::write(ws.join("f"), "changed").unwrap();
        let d = Git.diff_workspace(&ws, &base).await.unwrap();
        let c = Git
            .build_candidate(&ssh_url, "B", &base, &d.diff, Timestamp(0))
            .await
            .unwrap();
        Git.publish(&c).await.unwrap();
        let moved = Git.advance_branch(&ssh_url, &main, &base, &c.commit).await;
        assert_eq!(moved.unwrap(), Advance::Moved);
        let head = Git.branch_head(&real, &main).await.unwrap();
        assert_eq!(head.as_ref(), Some(&c.commit));
    });
    assert!(!ran.exists(), "ran a planted command");

    // Nobody is there to answer a question of ssh.
    let calls = fs::read_to_string(&ssh_args).unwrap();
    assert!(calls.lines().count() > 5, "{calls}");
    assert!(
        calls.lines().all(|l| l.contains("-o BatchMode=yes")),
        "{calls}"
    );

    let by_ssh = fs::read_to_string(&ssh_log).unwrap();
    assert!(by_ssh.contains("SSH_AUTH_SOCK=/agent\n"), "{by_ssh}");
    let by_git = fs::read_to_string(&git_log).unwrap();
    assert!(by_git.contains("HTTPS_PROXY=http://proxy.invalid\n"));
    for line in by_ssh.lines().chain(by_git.lines()) {
        assert!(!line.contains(&evil), "{line}");
        let (name, _) = line.split_once('=').unwrap();
        // The last three come from the shell that runs the scripts above.
        let known = [
            "PATH",
            "LC_ALL",
            "SSH_AUTH_SOCK",
            "HTTPS_PROXY",
            "PWD",
            "SHLVL",
            "_",
        ];
        // The suite itself may run behind a proxy or with certificates of its own.
        let transport = ["proxy", "PROXY", "SSL_CERT_"];
        assert!(
            known.contains(&name)
                || name.starts_with("GIT_")
                || transport.iter().any(|t| name.contains(t)),
            "{line}"
        );
    }
    std::env::set_current_dir("/").unwrap();
}
