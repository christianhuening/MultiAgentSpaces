//! The runner against a server instead of a kernel in the same process.

mod common;

use std::sync::Arc;

use common::Setup;
use mas_client::Client;
use mas_demo::{names, PROVIDER};
use mas_server::{serve_on, BlobDir, Limits, ServerState, TokenEntry};
use mas_trust::{OnOff, Phase, TestResult};

#[tokio::test]
async fn evidence_is_the_same_over_http() {
    let s = Setup::new().await;
    let blobs = BlobDir::open(s.dir.path().join("server-blobs")).unwrap();
    let tokens = [TokenEntry::new(names::RUNNER, "token-of-runner")];
    let state = ServerState::new(blobs, &tokens, Limits::default()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = serve_on(listener, s.kernel.clone(), state).unwrap();
    let client = Client::new(&server.url(), "token-of-runner").unwrap();
    let runner = s.runner_with(Arc::new(client), s.config());

    let expanded = s.expanded().await;
    let base = s.head("b");
    let control = s.request("b", &base, Phase::Control, Some((&expanded, OnOff::Off)));
    let seen = s.verify_with(&runner, &control).await;
    assert_eq!(seen.result(), TestResult::Failed);
    assert_eq!(seen.run().failed_tests.len(), 2);
    // The kit is there already, and was published by the same runner.
    let regression = s.request("b", &base, Phase::Regression, Some((&expanded, OnOff::On)));
    assert_eq!(
        s.verify_with(&runner, &regression).await.result(),
        TestResult::Passed
    );
    let own = s.request(PROVIDER, &s.head(PROVIDER), Phase::Regression, None);
    assert_eq!(
        s.verify_with(&runner, &own).await.result(),
        TestResult::Passed
    );
}
