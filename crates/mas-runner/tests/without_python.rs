//! A runner on a machine that only has Go. It changes `PATH`, so it is the only test here.

mod common;

use std::os::unix::fs::symlink;
use std::sync::Arc;
use std::time::Duration;

use common::{Log, Setup};
use mas_runner::{Outcome, Processed, RunnerConfig};
use mas_trust::Phase;
use tokio_util::sync::CancellationToken;

/// Whoever starts it learns that at once, without asking for more than warnings.
#[tokio::test]
async fn says_that_it_will_not_run_tests_in_python() {
    let s = Setup::new().await;
    let programs = s.dir.path().join("programs");
    std::fs::create_dir(&programs).unwrap();
    // It is never started.
    std::fs::write(programs.join("go"), "").unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let mut dirs = std::env::split_paths(&path);
    let git = dirs.find_map(|d| Some(d.join("git")).filter(|p| p.is_file()));
    symlink(git.unwrap(), programs.join("git")).unwrap();
    std::env::set_var("PATH", &programs);

    let log = Log::default();
    let _guard = log.catch();
    let runner = s.runner_with(
        Arc::new(s.handle(mas_demo::names::RUNNER)),
        RunnerConfig {
            retry_base: Duration::from_secs(600),
            ..s.config()
        },
    );
    let said = log.said();
    assert!(said.contains("no program python3 found"), "{said}");

    let request = s.request("b", &s.head("b"), Phase::Regression, None);
    let id = s.ask(&request).await;
    match runner.run_once(&CancellationToken::new()).await.unwrap() {
        Some(Processed {
            request,
            outcome: Outcome::Released { reason },
        }) => {
            assert_eq!(request, id);
            assert!(reason.contains("python3"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    s.assert_nothing_signed().await;
}
