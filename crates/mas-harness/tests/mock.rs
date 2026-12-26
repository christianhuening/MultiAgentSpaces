//! `MockHarness`, and the process handling it shares with `CliHarness`.
#![cfg(unix)]

mod common;

use std::time::Duration;

use common::{progress, run};
use futures_util::StreamExt;
use mas_harness::{
    BillingPath, Brief, CancellationToken, Harness, HarnessError, HarnessEvent, MockHarness,
};

#[tokio::test]
async fn command_runs_in_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::command("sh", ["-c", "echo one; echo $WHAT | tee made"])
        .env("WHAT", "two")
        .usage(7, 3);
    let events = run(&mock, Brief::new("x"), dir.path()).await;
    assert_eq!(
        events,
        [
            HarnessEvent::Progress { text: "one".into() },
            HarnessEvent::Progress { text: "two".into() },
            HarnessEvent::Usage {
                input_tokens: 7,
                output_tokens: 3,
                cost_usd: None,
                billing_path: BillingPath::Mock
            },
            HarnessEvent::Done {
                summary: "two".into()
            },
        ]
    );
    let made = std::fs::read_to_string(dir.path().join("made")).unwrap();
    assert_eq!(made, "two\n");
}

/// Work for a ticket can be anything, so a script has to learn what it is to do. One that knows
/// already may leave the brief alone, however long that is.
#[tokio::test]
async fn the_command_can_read_the_brief() {
    let dir = tempfile::tempdir().unwrap();
    let brief = Brief::new(format!("Round prices up.\n{}", "x".repeat(300_000)));
    let mock = MockHarness::command("sh", ["-c", "cat > brief.txt; echo read"]);
    let events = run(&mock, brief.clone(), dir.path()).await;
    let summary = "read".into();
    assert_eq!(events.last(), Some(&HarnessEvent::Done { summary }));
    let read = std::fs::read_to_string(dir.path().join("brief.txt")).unwrap();
    assert_eq!(read, brief.render_prompt());

    let mock = MockHarness::command("sh", ["-c", "echo knows"]);
    let events = run(&mock, brief, dir.path()).await;
    let summary = "knows".into();
    assert_eq!(events.last(), Some(&HarnessEvent::Done { summary }));
}

/// Like a real CLI, and unless the test or demo says so.
#[tokio::test]
async fn the_command_inherits_no_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let hidden = [
        "MAS_TOKEN",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "SOME_AUTH_TOKEN",
        "OTHER_API_KEY",
    ];
    for name in hidden {
        std::env::set_var(name, "from-the-parent");
    }
    std::env::set_var("MOCK_TEST_PLAIN", "plain");
    let mock = MockHarness::command("sh", ["-c", "env >env.txt"])
        .env("MAS_FIXTURE_DIR", "given")
        .env("OTHER_API_KEY", "given as well");
    run(&mock, Brief::new("x"), dir.path()).await;
    let env = std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
    let leaked = env.lines().find(|l| l.contains("from-the-parent"));
    assert_eq!(leaked, None);
    for line in [
        "MAS_FIXTURE_DIR=given",
        "OTHER_API_KEY=given as well",
        "MOCK_TEST_PLAIN=plain",
    ] {
        assert!(env.lines().any(|l| l == line), "{line}");
    }
}

/// More than what the harness was given once for all runs, and than what is inherited.
#[tokio::test]
async fn the_variables_of_a_brief_reach_the_command() {
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("MOCK_TEST_INHERITED", "from the parent");
    let mock = MockHarness::command("sh", ["-c", "env >env.txt"])
        .env("ONE", "configured")
        .env("TWO", "configured");
    let given = [("TWO", "a brief's"), ("MOCK_TEST_INHERITED", "a brief's")];
    let brief = Brief {
        env: given.map(|(n, v)| (n.into(), v.into())).into(),
        ..Brief::new("x")
    };
    run(&mock, brief, dir.path()).await;
    let env = std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
    for line in [
        "ONE=configured",
        "TWO=a brief's",
        "MOCK_TEST_INHERITED=a brief's",
    ] {
        assert!(env.lines().any(|l| l == line), "{line}");
    }
}

/// See the test of the same name for CLIs.
#[tokio::test]
async fn the_command_does_not_find_the_cluster_that_it_runs_in() {
    for name in ["KUBERNETES_SERVICE_HOST", "KUBERNETES_SERVICE_PORT"] {
        std::env::set_var(name, "of-the-pod");
        let dir = tempfile::tempdir().unwrap();
        let script = format!("echo \"${{{name}-none}}\" >> env.txt");
        let mock = MockHarness::command("sh", ["-c", &script]);
        run(&mock, Brief::new("x"), dir.path()).await;
        let brief = Brief {
            env: [(name.into(), "a brief's".into())].into(),
            ..Brief::new("x")
        };
        run(&mock, brief, dir.path()).await;
        let seen = std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
        assert_eq!(seen, "none\na brief's\n", "{name}");
    }
}

#[tokio::test]
async fn failure_carries_status_and_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::command("sh", ["-c", "echo broken >&2; exit 4"]);
    let events = run(&mock, Brief::new("x"), dir.path()).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Failed {
            error: "exit status: 4: broken".into()
        })
    );
}

#[tokio::test]
async fn starting_can_fail() {
    let dir = tempfile::tempdir().unwrap();
    let start = |program: &str, path: std::path::PathBuf| {
        let mock = MockHarness::command(program, [""; 0]);
        async move {
            mock.run(Brief::new("x"), &path, CancellationToken::new())
                .await
                .err()
                .unwrap()
        }
    };
    assert!(matches!(
        start("/no/such/program", dir.path().into()).await,
        HarnessError::Spawn { .. }
    ));
    assert!(matches!(
        start("true", dir.path().join("missing")).await,
        HarnessError::Workspace { .. }
    ));
}

#[tokio::test]
async fn closure_variant() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::from_fn(|brief, workspace| {
        std::fs::write(workspace.join("out"), &brief.objective).unwrap();
        Vec::new()
    });
    let events = run(&mock, Brief::new("goal"), dir.path()).await;
    assert!(matches!(events[..], [HarnessEvent::Done { .. }]));
    let out = std::fs::read_to_string(dir.path().join("out")).unwrap();
    assert_eq!(out, "goal");

    // Nothing follows a terminal event.
    let failed = HarnessEvent::Failed { error: "e".into() };
    let events = vec![failed.clone(), failed.clone()];
    let mock = MockHarness::from_fn(move |_, _| events.clone());
    assert_eq!(run(&mock, Brief::new("x"), dir.path()).await, [failed]);
}

#[tokio::test]
async fn wall_clock_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::command("sleep", ["30"]);
    let mut brief = Brief::new("x");
    brief.limits.max_wall_clock = Some(Duration::from_millis(200));
    brief.limits.max_turns = Some(1);
    let events = run(&mock, brief, dir.path()).await;
    assert!(progress(&events)[0].contains("cannot enforce max_turns"));
    let Some(HarnessEvent::Failed { error }) = events.last() else {
        panic!("{events:?}")
    };
    assert!(error.contains("wall-clock"), "{error}");
}

#[tokio::test]
async fn background_processes_do_not_outlive_or_block_the_run() {
    let dir = tempfile::tempdir().unwrap();
    // The background process keeps stdout open.
    let mock = MockHarness::command("sh", ["-c", "sleep 60 & echo $! > pid; echo end"]);
    let started = std::time::Instant::now();
    let events = run(&mock, Brief::new("x"), dir.path()).await;
    assert!(matches!(events.last(), Some(HarnessEvent::Done { .. })));
    assert!(started.elapsed() < Duration::from_secs(10));
    common::assert_gone(common::read_pid(&dir.path().join("pid")).await).await;
}

#[tokio::test]
async fn a_slow_consumer_gets_everything() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::command("seq", ["2000"]);
    let mut stream = mock
        .run(Brief::new("x"), dir.path(), CancellationToken::new())
        .await
        .unwrap();
    // Longer than the time for reading on after the end of the child.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    common::check(&events);
    assert_eq!(progress(&events).len(), 2000);
}

#[tokio::test]
async fn keys_are_masked() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::command("echo", ["key is sk-ant-api03-secretsecret"]);
    let events = run(&mock, Brief::new("x"), dir.path()).await;
    assert_eq!(progress(&events), ["key is [redacted]"]);
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "key is [redacted]".into()
        })
    );

    // Only the end of stderr is kept, and here it begins in the middle of a key.
    let script = "printf 'sk-ant-api03-%s ' SECRETSECRETSECRETSECRET >&2; \
                  head -c 4080 /dev/zero | tr '\\0' x >&2; exit 1";
    let mock = MockHarness::command("sh", ["-c", script]);
    let events = run(&mock, Brief::new("x"), dir.path()).await;
    let Some(HarnessEvent::Failed { error }) = events.last() else {
        panic!("{events:?}")
    };
    assert!(
        error.contains("xxx") && !error.contains("SECRET"),
        "{error}"
    );
}

#[tokio::test]
async fn a_flood_on_stderr_does_not_block_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let script = "head -c 5000000 /dev/zero >&2; echo ok";
    let mock = MockHarness::command("sh", ["-c", script]);
    let events = run(&mock, Brief::new("x"), dir.path()).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "ok".into()
        })
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn detached_processes_are_gone_at_the_terminal_event() {
    let detach = "setsid sh -c 'echo $$ > pid; while :; do echo tick; sleep 0.1; done' & \
                  while [ ! -s pid ]; do sleep 0.01; done; ";
    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::command("sh", ["-c", &format!("{detach} sleep 0.3; exit 0")]);
    run(&mock, Brief::new("x"), dir.path()).await;
    let pid = common::read_pid(&dir.path().join("pid")).await;
    assert!(!common::is_alive(pid), "after a normal end");

    let dir = tempfile::tempdir().unwrap();
    let mock = MockHarness::command("sh", ["-c", &format!("{detach} sleep 60")]);
    let cancel = CancellationToken::new();
    let stream = mock
        .run(Brief::new("x"), dir.path(), cancel.clone())
        .await
        .unwrap();
    let pid = common::read_pid(&dir.path().join("pid")).await;
    cancel.cancel();
    let events: Vec<_> = stream.collect().await;
    assert!(!common::is_alive(pid), "after cancelling");
    common::check(&events);
}

/// `env -i` removes the mark by which such a process would be found.
#[tokio::test]
async fn a_process_that_cannot_be_found_does_not_prolong_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let script = "env -i PATH=\"$PATH\" setsid sh -c \
                  'echo $$ > pid; for i in $(seq 100); do echo tick; sleep 0.1; done' & \
                  while [ ! -s pid ]; do sleep 0.01; done; echo end";
    let mock = MockHarness::command("sh", ["-c", script]);
    let started = std::time::Instant::now();
    let events = run(&mock, Brief::new("x"), dir.path()).await;
    assert!(matches!(events.last(), Some(HarnessEvent::Done { .. })));
    assert!(started.elapsed() < Duration::from_secs(5));
    let pid = common::read_pid(&dir.path().join("pid")).await;
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
}
