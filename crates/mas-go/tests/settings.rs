//! Settings for all go commands of a person. In a program of its own, as it changes the
//! environment of the whole process.

mod common;

use std::path::Path;
use std::process::Command;

use common::adapter;
use mas_go::Go;

/// The adapter is for the machine that it is built on, whatever its owner builds otherwise.
#[tokio::test]
async fn stored_settings_do_not_change_the_adapter() {
    if adapter().await.is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("env");
    std::fs::write(&settings, "GOFLAGS=-mod=vendor\nGOOS=plan9\nGOARCH=arm\n").unwrap();
    std::env::set_var("GOENV", &settings);
    std::env::set_var("GOFLAGS", "-mod=vendor");
    let go = Go::find(Path::new("go"), dir.path()).await.unwrap();
    let program = go.build_adapter(dir.path()).await.unwrap();
    // It is started, and does not find its settings.
    let done = Command::new(program).output().unwrap();
    assert_eq!(done.status.code(), Some(1));
    let said = String::from_utf8(done.stderr).unwrap();
    assert!(said.contains("settings.json: no such file"), "{said}");
}
