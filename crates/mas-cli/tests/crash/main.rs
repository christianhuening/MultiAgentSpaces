//! The assembled system under fire: every participant is a process of its own that talks
//! to the hub over HTTP, and any of them may be killed, stopped or doubled at any time.
//! Whatever happens, the change has to arrive, and the rules have to hold.
#![cfg(unix)]

mod actors;
mod hub;
mod invariants;
mod merge;
mod random;
mod stage;

use stage::{Setup, Stage};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undisturbed() {
    let stage = Stage::busy(Setup::default()).await;
    stage.finish().await;
}
