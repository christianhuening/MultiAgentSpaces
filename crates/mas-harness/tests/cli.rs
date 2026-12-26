//! `CliHarness` against fake CLIs: shell scripts that print representative stream-json.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::{Arc, Once};
use std::time::Duration;

use common::{assert_gone, is_alive, progress, read_pid, run};
use futures_util::StreamExt;
use mas_harness::{
    BillingPath, Brief, CancellationToken, CliBilling, CliHarness, CommandTemplate, Harness,
    HarnessError, HarnessEvent, LimitKind, Mode, PlainTextMapper,
};
use tempfile::TempDir;

/// Puts credentials into the environment of this test process, as on a machine whose
/// owner has both a key and a subscription.
fn set_credentials() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for name in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
            "OPENAI_API_KEY",
            "MISTRAL_API_KEY",
            "GOOGLE_GENAI_USE_VERTEXAI",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "MAS_TOKEN",
        ] {
            std::env::set_var(name, "fake-value");
        }
    });
}

struct Fake {
    dir: TempDir,
    harness: CliHarness,
}

impl Fake {
    /// `body` is the script; it sees the CLI's arguments as `$1`, `$2`, …
    fn new(billing: CliBilling, body: &str) -> Self {
        set_credentials();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-cli");
        std::fs::write(&script, body).unwrap();
        std::fs::create_dir(dir.path().join("ws")).unwrap();
        // Through sh, because executing a file just written can fail with ETXTBSY while
        // another test thread forks.
        let mut harness = CliHarness::claude("sh", billing);
        harness
            .command
            .args
            .insert(0, script.to_str().unwrap().into());
        Self { dir, harness }
    }

    fn seat(body: &str) -> Self {
        Self::new(CliBilling::Seat, body)
    }

    fn workspace(&self) -> std::path::PathBuf {
        self.dir.path().join("ws")
    }

    async fn run(&self, brief: Brief) -> Vec<HarnessEvent> {
        run(&self.harness, brief, &self.workspace()).await
    }
}

const NORMAL: &str = r#"
env > env.txt
for arg in "$@"; do printf '%s\0' "$arg"; done > args.txt
echo changed > file.txt
cat <<'EOF'
{"type":"system","subtype":"init","apiKeySource":"none","model":"some-model","session_id":"s","tools":["Edit"]}
{"type":"system","subtype":"brand_new_subtype"}
{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"Editing."},{"type":"tool_use","id":"t1","name":"Edit","input":{}}],"usage":{"input_tokens":5,"output_tokens":1}}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}
{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1800000000}}
{"type":"result","subtype":"success","is_error":false,"result":"Renamed the field.","stop_reason":"end_turn","num_turns":2,"total_cost_usd":0.25,"usage":{"input_tokens":5,"output_tokens":20,"cache_read_input_tokens":100,"cache_creation_input_tokens":10}}
EOF
"#;

#[tokio::test]
async fn normal_seat_run() {
    let mut fake = Fake::seat(NORMAL);
    fake.harness = fake
        .harness
        .model("some-model")
        .args(["--permission-mode", "acceptEdits"]);
    let caps = fake.harness.caps();
    assert_eq!(caps.mode, Mode::Seat);
    assert_eq!(caps.model.as_deref(), Some("some-model"));
    assert_eq!(caps.billing_path, BillingPath::Subscription);

    let mut brief = Brief::new("Rename the field");
    brief.limits.max_turns = Some(9);
    brief.limits.max_budget_usd = Some(1.5);
    let prompt = brief.render_prompt();
    let events = fake.run(brief).await;
    assert_eq!(
        events,
        [
            HarnessEvent::Progress {
                text: "session started, model some-model".into()
            },
            HarnessEvent::Progress {
                text: "Editing.".into()
            },
            HarnessEvent::Progress {
                text: "tool: Edit".into()
            },
            HarnessEvent::Usage {
                input_tokens: 115,
                output_tokens: 20,
                cost_usd: Some(0.25),
                billing_path: BillingPath::Subscription
            },
            HarnessEvent::Done {
                summary: "Renamed the field.".into()
            },
        ]
    );

    let read = |name| std::fs::read_to_string(fake.workspace().join(name)).unwrap();
    assert_eq!(read("file.txt"), "changed\n");
    assert_eq!(
        read("args.txt").split_terminator('\0').collect::<Vec<_>>(),
        [
            "-p",
            &prompt,
            "--output-format",
            "stream-json",
            "--verbose",
            "--setting-sources",
            "user",
            "--model",
            "some-model",
            "--permission-mode",
            "acceptEdits",
            "--max-turns",
            "9",
            "--max-budget-usd",
            "1.5",
        ]
    );
    let env = read("env.txt");
    assert!(!env.contains("fake-value"), "{env}");
    assert!(env.contains("PATH="));
}

#[tokio::test]
async fn api_key_run_through_the_cli() {
    let billing = |name: &str| CliBilling::ApiKey {
        key_env: name.into(),
    };
    let body = NORMAL.replace(
        r#""apiKeySource":"none""#,
        r#""apiKeySource":"ANTHROPIC_API_KEY""#,
    );
    let fake = Fake::new(billing("ANTHROPIC_API_KEY"), &body);
    let events = fake.run(Brief::new("x")).await;
    assert!(matches!(events.last(), Some(HarnessEvent::Done { .. })));
    assert!(events.iter().any(|event| matches!(
        event,
        HarnessEvent::Usage {
            billing_path: BillingPath::Api,
            ..
        }
    )));
    let env = std::fs::read_to_string(fake.workspace().join("env.txt")).unwrap();
    assert!(env.contains("ANTHROPIC_API_KEY=fake-value"));
    assert!(!env.contains("ANTHROPIC_AUTH_TOKEN"));

    let fake = Fake::new(billing("MAS_TEST_KEY_THAT_IS_NOT_SET"), &body);
    let result = fake
        .harness
        .run(Brief::new("x"), &fake.workspace(), CancellationToken::new())
        .await;
    assert!(matches!(
        result.err(),
        Some(HarnessError::MissingCredential { var }) if var == "MAS_TEST_KEY_THAT_IS_NOT_SET"
    ));
}

/// They are the person's choice, so a name that only looks like a credential's is no reason to
/// leave one out.
#[tokio::test]
async fn the_variables_of_a_brief_reach_the_cli() {
    let mut fake = Fake::seat(NORMAL);
    fake.harness = fake.harness.env("ASSETS", "configured");
    let given = [("ASSETS", "/opt/assets"), ("DATABASE_API_KEY", "for tests")];
    let brief = Brief {
        env: given.map(|(n, v)| (n.into(), v.into())).into(),
        ..Brief::new("x")
    };
    fake.run(brief).await;
    let env = std::fs::read_to_string(fake.workspace().join("env.txt")).unwrap();
    for line in ["ASSETS=/opt/assets", "DATABASE_API_KEY=for tests"] {
        assert!(env.lines().any(|l| l == line), "{line}");
    }
}

/// A worker may run in a pod. Tests of controllers would then work on the cluster that the pod is in.
#[tokio::test]
async fn the_cli_does_not_find_the_cluster_that_it_runs_in() {
    for name in ["KUBERNETES_SERVICE_HOST", "KUBERNETES_SERVICE_PORT"] {
        std::env::set_var(name, "of-the-pod");
        for (given, kept, seen) in [
            (None, false, None),
            (Some("a brief's"), false, Some("a brief's")),
            (None, true, Some("of-the-pod")),
        ] {
            let mut fake = Fake::seat(NORMAL);
            if kept {
                fake.harness = fake.harness.env_keep(name);
            }
            let brief = Brief {
                env: given.map(|v| (name.into(), v.into())).into_iter().collect(),
                ..Brief::new("x")
            };
            fake.run(brief).await;
            let env = std::fs::read_to_string(fake.workspace().join("env.txt")).unwrap();
            let found = env
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix('='));
            assert_eq!(found, seen, "{name}");
        }
    }
}

#[tokio::test]
async fn a_brief_cannot_change_who_pays() {
    let fake = Fake::seat(NORMAL);
    for name in ["ANTHROPIC_API_KEY", "CLAUDE_CODE_USE_BEDROCK", "MAS_TOKEN"] {
        let brief = Brief {
            env: [(name.to_owned(), "k".to_owned())].into(),
            ..Brief::new("x")
        };
        let result = fake
            .harness
            .run(brief, &fake.workspace(), CancellationToken::new())
            .await;
        let Some(HarnessError::Config(why)) = result.err() else {
            panic!("{name} was accepted")
        };
        assert!(why.contains(name), "{why}");
    }
    assert!(!fake.workspace().join("env.txt").exists());
}

#[tokio::test]
async fn a_seat_run_cannot_be_given_a_key() {
    let mut fake = Fake::seat(NORMAL);
    fake.harness = fake.harness.env("ANTHROPIC_API_KEY", "k");
    let result = fake
        .harness
        .run(Brief::new("x"), &fake.workspace(), CancellationToken::new())
        .await;
    assert!(matches!(result.err(), Some(HarnessError::Config(_))));
}

#[tokio::test]
async fn a_cli_on_the_wrong_billing_path_is_killed() {
    let fake = Fake::seat(
        r#"echo $$ > pid
echo '{"type":"system","subtype":"init","apiKeySource":"apiKeyHelper"}'
exec sleep 60"#,
    );
    let events = fake.run(Brief::new("x")).await;
    assert!(
        matches!(&events[..], [HarnessEvent::Unavailable { error }] if error.contains("billing path")),
        "{events:?}"
    );
    assert_gone(read_pid(&fake.workspace().join("pid")).await).await;
}

#[tokio::test]
async fn usage_limit() {
    let fake = Fake::seat(
        r#"cat <<'EOF'
{"type":"system","subtype":"init","apiKeySource":"none","model":"m"}
{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1800000000,"rateLimitType":"five_hour"}}
{"type":"assistant","error":"rate_limit","parent_tool_use_id":null,"message":{"id":"m","content":[{"type":"text","text":"You've hit your session limit"}],"usage":{"input_tokens":0,"output_tokens":0}}}
{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"You've hit your session limit · resets 3:45pm","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0}}
EOF
exit 1"#,
    );
    let events = fake.run(Brief::new("x")).await;
    let Some(HarnessEvent::LimitHit { resets_at, kind }) = events.last() else {
        panic!("{events:?}")
    };
    assert_eq!(*kind, LimitKind::UsageLimit);
    assert_eq!(resets_at.unwrap().timestamp(), 1_800_000_000);
}

#[tokio::test]
async fn crash() {
    let fake = Fake::seat(
        r#"echo '{"type":"system","subtype":"init","apiKeySource":"none","model":"m"}'
echo 'segfault near sk-ant-api03-secretsecret' >&2
exit 7"#,
    );
    let events = fake.run(Brief::new("x")).await;
    let Some(HarnessEvent::Unavailable { error }) = events.last() else {
        panic!("{events:?}")
    };
    assert!(error.contains("exit status: 7"), "{error}");
    assert!(error.contains("segfault near [redacted]"), "{error}");
}

/// Only a run in which the model did something has failed.
#[tokio::test]
async fn a_run_without_the_model_is_told_from_a_failure() {
    async fn last(lines: &str) -> HarnessEvent {
        let fake = Fake::seat(&format!("cat <<'EOF'\n{lines}\nEOF\nexit 1"));
        fake.run(Brief::new("x")).await.pop().unwrap()
    }
    let result = |status: u64, rest: &str| {
        format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"api_error_status":{status},"result":"no"{rest}}}"#
        )
    };
    let zeros = r#","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0}"#;
    let error = String::from("no");
    let unavailable = HarnessEvent::Unavailable {
        error: error.clone(),
    };
    let failed = HarnessEvent::Failed { error };
    let synthetic = r#"{"type":"assistant","error":"authentication_failed","message":{"id":"m","content":[{"type":"text","text":"Invalid API key"}],"usage":{"input_tokens":0,"output_tokens":0}}}"#;
    let expired = format!("{synthetic}\n{}", result(401, zeros));
    assert_eq!(last(&expired).await, unavailable);
    let used = r#","total_cost_usd":0.1,"usage":{"input_tokens":5,"output_tokens":0}"#;
    assert_eq!(last(&result(500, used)).await, failed);
    // Reported with an earlier message only.
    let worked = r#"{"type":"assistant","message":{"id":"m","content":[],"usage":{"input_tokens":8,"output_tokens":2}}}"#;
    let later = format!("{worked}\n{}", result(500, zeros));
    assert_eq!(last(&later).await, failed);
    // Nobody knows.
    assert_eq!(last(&result(500, "")).await, failed);
}

/// Prints one event, starts a grandchild, ignores SIGTERM and hangs.
const HANG: &str = r#"trap '' TERM
echo '{"type":"assistant","message":{"id":"m","content":[],"usage":{"input_tokens":8,"output_tokens":2}}}'
echo '{"type":"system","subtype":"init","apiKeySource":"none","model":"m"}'
sleep 60 &
echo $! > grandchild
echo $$ > pid
while :; do sleep 1; done"#;

async fn pids(workspace: &Path) -> [u32; 2] {
    [
        read_pid(&workspace.join("pid")).await,
        read_pid(&workspace.join("grandchild")).await,
    ]
}

#[tokio::test]
async fn a_hanging_cli_is_killed_on_cancel() {
    let fake = Fake::seat(HANG);
    let cancel = CancellationToken::new();
    let mut stream = fake
        .harness
        .run(Brief::new("x"), &fake.workspace(), cancel.clone())
        .await
        .unwrap();
    // The session has started, so its usage is known.
    assert!(matches!(
        stream.next().await,
        Some(HarnessEvent::Progress { .. })
    ));
    let pids = pids(&fake.workspace()).await;
    assert!(pids.into_iter().all(is_alive));

    cancel.cancel();
    let rest: Vec<_> = tokio::time::timeout(Duration::from_secs(10), stream.collect())
        .await
        .unwrap();
    assert_eq!(
        rest,
        [
            HarnessEvent::Usage {
                input_tokens: 8,
                output_tokens: 2,
                cost_usd: None,
                billing_path: BillingPath::Subscription
            },
            HarnessEvent::Failed {
                error: "cancelled".into()
            }
        ]
    );
    for pid in pids {
        assert_gone(pid).await;
    }
}

#[tokio::test]
async fn dropping_the_stream_kills_the_cli() {
    let fake = Fake::seat(HANG);
    let stream = fake
        .harness
        .run(Brief::new("x"), &fake.workspace(), CancellationToken::new())
        .await
        .unwrap();
    let pids = pids(&fake.workspace()).await;
    drop(stream);
    for pid in pids {
        assert_gone(pid).await;
    }
}

#[test]
fn shutting_down_the_runtime_kills_the_cli() {
    let fake = Fake::seat(HANG);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (stream, pids) = runtime.block_on(async {
        let stream = fake
            .harness
            .run(Brief::new("x"), &fake.workspace(), CancellationToken::new())
            .await
            .unwrap();
        (stream, pids(&fake.workspace()).await)
    });
    drop(runtime);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        for pid in pids {
            assert_gone(pid).await;
        }
    });
    drop(stream);
}

#[tokio::test]
async fn garbage_is_tolerated() {
    let fake = Fake::seat(
        r#"echo 'Warning: not json'
printf '\377\376 {"half\n'
echo
echo '{"type":"result"'
echo '[1,2]'
printf '{"type":"result","subtype":"success","is_error":false,"result":"fine"}'"#,
    );
    let events = fake.run(Brief::new("x")).await;
    assert_eq!(progress(&events).len(), 3);
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "fine".into()
        })
    );
}

/// The documents of a ticket can be several times as long as an argument may be.
#[tokio::test]
async fn long_prompts_go_through_stdin() {
    let mut brief = Brief::new("x");
    brief.expected_output = "y".repeat(300_000);
    let fake = Fake::seat("cat > prompt.txt; echo \"$*\" > args.txt");
    for harness in [fake.harness.clone(), fake.harness.clone().prompt_on_stdin()] {
        run(&harness, brief.clone(), &fake.workspace()).await;
        let read = |name| std::fs::read_to_string(fake.workspace().join(name)).unwrap();
        assert_eq!(read("prompt.txt"), brief.render_prompt());
        assert_eq!(
            read("args.txt"),
            "-p --output-format stream-json --verbose --setting-sources user\n"
        );
        std::fs::remove_file(fake.workspace().join("prompt.txt")).unwrap();
    }

    // Nobody knows whether another CLI would read it there.
    let command = fake.harness.command.clone();
    let plain = Arc::new(|| Box::new(PlainTextMapper::default()) as _);
    let other = CliHarness::new("other", command, CliBilling::Seat, plain);
    let result = other
        .run(brief, &fake.workspace(), CancellationToken::new())
        .await;
    assert!(matches!(result.err(), Some(HarnessError::Config(_))));
}

/// Text of a ticket may hold one, and then no program would start.
#[tokio::test]
async fn a_zero_byte_in_the_brief_does_not_keep_the_cli_from_starting() {
    let fake = Fake::seat(NORMAL);
    let events = fake.run(Brief::new("a\0b")).await;
    assert!(
        matches!(events.last(), Some(HarnessEvent::Done { .. })),
        "{events:?}"
    );
    let args = std::fs::read_to_string(fake.workspace().join("args.txt")).unwrap();
    assert!(args.contains("a\u{fffd}b"), "{args:?}");
}

#[tokio::test]
async fn another_cli_with_the_plain_mapper() {
    set_credentials();
    let dir = tempfile::tempdir().unwrap();
    let harness = CliHarness::new(
        "other",
        CommandTemplate {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "env > env.txt; read -r first; echo \"$first\"".into(),
            ],
            max_turns_flag: None,
            max_budget_usd_flag: None,
        },
        CliBilling::Seat,
        Arc::new(|| Box::new(PlainTextMapper::default())),
    );
    let events = run(&harness, Brief::new("x"), dir.path()).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "# Objective".into()
        })
    );
    let env = || std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
    assert!(!env().contains("fake-value"), "{}", env());

    let keeping = harness.clone().env_keep("MISTRAL_API_KEY");
    run(&keeping, Brief::new("x"), dir.path()).await;
    assert_eq!(env().matches("fake-value").count(), 1);
    let pinned = harness.env_keep("ANTHROPIC_API_KEY");
    let result = pinned
        .run(Brief::new("x"), dir.path(), CancellationToken::new())
        .await;
    assert!(matches!(result.err(), Some(HarnessError::Config(_))));
}

/// Claude Code 2.1.357 reports `none` as the key source of `ANTHROPIC_AUTH_TOKEN`.
#[tokio::test]
async fn a_bearer_token_is_an_api_billing_path() {
    let billing = CliBilling::ApiKey {
        key_env: "ANTHROPIC_AUTH_TOKEN".into(),
    };
    let fake = Fake::new(billing, NORMAL);
    let events = fake.run(Brief::new("x")).await;
    assert!(
        matches!(events.last(), Some(HarnessEvent::Done { .. })),
        "{events:?}"
    );
}

#[tokio::test]
async fn keys_in_the_output_are_masked() {
    let script = r#"cat <<'EOF'
{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m","content":[{"type":"text","text":"key is sk-ant-api03-secretsecret or fake-value"}]}}
{"type":"result","subtype":"success","is_error":false,"result":"The key is\nsk-ant-api03-secretsecret or fake-value"}
EOF"#;
    let billing = CliBilling::ApiKey {
        key_env: "ANTHROPIC_API_KEY".into(),
    };
    let events = Fake::new(billing, script).run(Brief::new("x")).await;
    assert_eq!(progress(&events), ["key is [redacted] or [redacted]"]);
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "The key is\n[redacted] or [redacted]".into()
        })
    );
}
