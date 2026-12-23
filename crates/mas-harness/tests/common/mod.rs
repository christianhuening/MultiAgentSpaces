#![allow(dead_code)]

use std::path::Path;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use mas_harness::{Brief, CancellationToken, Harness, HarnessEvent};

/// Runs to the end and checks the stream contract.
pub async fn run(harness: &dyn Harness, brief: Brief, workspace: &Path) -> Vec<HarnessEvent> {
    let stream = harness
        .run(brief, workspace, CancellationToken::new())
        .await
        .unwrap();
    let events: Vec<_> = tokio::time::timeout(Duration::from_secs(30), stream.collect())
        .await
        .expect("the run hangs");
    check(&events);
    events
}

/// Exactly one terminal event, and it is the last one.
pub fn check(events: &[HarnessEvent]) {
    let terminal = events.iter().filter(|event| event.is_terminal()).count();
    assert_eq!(terminal, 1, "{events:?}");
    assert!(events.last().unwrap().is_terminal(), "{events:?}");
}

pub fn progress(events: &[HarnessEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            HarnessEvent::Progress { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Waits for a file that holds a process id.
pub async fn read_pid(path: &Path) -> u32 {
    let start = Instant::now();
    loop {
        if let Some(pid) = std::fs::read_to_string(path)
            .ok()
            .filter(|text| text.ends_with('\n'))
        {
            return pid.trim().parse().unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(20), "no {path:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Whether a process exists and is not merely a zombie waiting for its new parent.
pub fn is_alive(pid: u32) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    !state.is_empty() && !state.starts_with('Z')
}

pub async fn assert_gone(pid: u32) {
    let start = Instant::now();
    while is_alive(pid) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "process {pid} is still alive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
