//! Finding the go command and what belongs to it.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use common::adapter;
use mas_go::{Go, GoError, Mode};

/// A program called `go` that does what `script` says.
fn launcher(dir: &Path, script: &str) -> PathBuf {
    let (text, path) = (dir.join("text"), dir.join("go"));
    std::fs::write(&text, format!("#!/bin/sh\n{script}\n")).unwrap();
    // By another process: what this one has open for writing while another test starts
    // something cannot be executed.
    let mut install = Command::new("install");
    let done = install.args(["-m", "755"]).args([&text, &path]).status();
    assert!(done.unwrap().success());
    path
}

async fn find(dir: &Path, script: &str) -> Result<Go, GoError> {
    Go::find(&launcher(dir, script), dir).await
}

#[tokio::test]
async fn a_launcher_leads_to_the_real_one() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let real = adapter.go.program();
    let script = format!("exec '{}' \"$@\"", real.display());
    assert_eq!(find(dir.path(), &script).await.unwrap(), adapter.go);

    // Somebody without a home, such as a service, has no caches.
    let script = format!("exec env -i PATH=/usr/bin:/bin '{}' \"$@\"", real.display());
    let go = find(dir.path(), &script).await.unwrap();
    assert_eq!(go.program(), real);
    let private = dir.path().join("private");
    let env = go.environment(Mode::Run, "".as_ref(), &private).unwrap();
    for (name, below) in [("GOCACHE", "go-build"), ("GOMODCACHE", "go-mod")] {
        let (_, value) = env.iter().find(|(n, _)| *n == name).unwrap();
        assert_eq!(Path::new(value), dir.path().join(below));
    }
}

#[tokio::test]
async fn what_cannot_be_used_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let error = Go::find(Path::new("no-such-go"), dir.path()).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("cannot start no-such-go: "), "{error}");

    let old =
        r#"echo '{"GOROOT":"/none","GOCACHE":"/c","GOMODCACHE":"/m","GOVERSION":"go1.21.3"}'"#;
    let error = find(dir.path(), old).await;
    let error = error.unwrap_err().to_string();
    assert!(
        error.ends_with("/go is go1.21.3, but the tests need Go 1.24 or newer"),
        "{error}"
    );

    for script in ["echo oh; echo why >&2; exit 3", "echo why"] {
        let error = find(dir.path(), script).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("/go env failed: "), "{error}");
    }
}
