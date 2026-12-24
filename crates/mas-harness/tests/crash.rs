//! The process that drives an agent is killed with SIGKILL, so it cannot clean up.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use futures_util::StreamExt;
use mas_harness::{Brief, CancellationToken, Harness, MockHarness};

/// Tells this program to be the one that is killed, and where the agent works.
const VICTIM: &str = "MOCK_CRASH_TEST_WORKSPACE";

/// An agent that does not react to SIGTERM and has a helper in the background; on Linux,
/// where they can be found, also one in a session of its own.
const AGENT: &str = "\
trap '' TERM
echo $$ > leader
sh -c 'echo $$ > helper; sleep 60' &
if [ -d /proc/self ]; then
    setsid sh -c 'echo $$ > detached; sleep 60' &
else
    cp leader detached
fi
sleep 60; sleep 60";

async fn drive(workspace: &Path) {
    let mock = MockHarness::command("sh", ["-c", AGENT]);
    let run = mock.run(Brief::new("x"), workspace, CancellationToken::new());
    run.await.unwrap().collect::<Vec<_>>().await;
}

#[tokio::test]
async fn an_agent_does_not_outlive_its_worker() {
    if let Some(workspace) = std::env::var_os(VICTIM) {
        drive(&PathBuf::from(workspace)).await;
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut victim = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "an_agent_does_not_outlive_its_worker"])
        .env(VICTIM, dir.path())
        .spawn()
        .unwrap();
    let mut pids = Vec::new();
    for name in ["leader", "helper", "detached"] {
        pids.push(common::read_pid(&dir.path().join(name)).await);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(pids.iter().all(|pid| common::is_alive(*pid)));
    // The process alone, not its group.
    victim.kill().unwrap();
    victim.wait().unwrap();
    for pid in pids {
        common::assert_gone(pid).await;
    }
}
