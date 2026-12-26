//! `ApiHarness` against a scripted local HTTP server.
#![cfg(unix)]

mod common;

use std::sync::Mutex;
use std::time::Duration;

use common::{assert_gone, progress, read_pid, run};
use futures_util::StreamExt;
use mas_harness::{
    ApiConfig, ApiHarness, BillingPath, Brief, CancellationToken, CommandAccess, Harness,
    HarnessError, HarnessEvent, LimitKind, Pricing, Work,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const KEY_ENV: &str = "MAS_HARNESS_TEST_API_KEY";
const KEY: &str = "test-key-value";

/// Answers with the given responses in order, then with 418.
struct Script(Mutex<std::vec::IntoIter<ResponseTemplate>>);

impl Respond for Script {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let next = self.0.lock().unwrap().next();
        next.unwrap_or_else(|| ResponseTemplate::new(418))
    }
}

struct Setup {
    server: MockServer,
    config: ApiConfig,
    workspace: TempDir,
}

impl Setup {
    async fn new(responses: Vec<ResponseTemplate>) -> Self {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| std::env::set_var(KEY_ENV, KEY));
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(Script(Mutex::new(responses.into_iter())))
            .mount(&server)
            .await;
        let mut config = ApiConfig::new("test-model", server.uri(), 1000, KEY_ENV);
        config.commands = CommandAccess::Unconfined;
        config.retry.max_retries = 2;
        config.retry.base_delay = Duration::from_millis(10);
        config.retry.max_delay = Duration::from_secs(2);
        Self {
            server,
            config,
            workspace: tempfile::tempdir().unwrap(),
        }
    }

    async fn run(&self, brief: Brief) -> Vec<HarnessEvent> {
        let harness = ApiHarness::new(self.config.clone()).unwrap();
        run(&harness, brief, self.workspace.path()).await
    }

    async fn requests(&self) -> Vec<Request> {
        self.server.received_requests().await.unwrap()
    }

    async fn bodies(&self) -> Vec<Value> {
        let requests = self.requests().await;
        requests.iter().map(|r| r.body_json().unwrap()).collect()
    }
}

fn reply(stop_reason: &str, content: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "msg", "type": "message", "role": "assistant", "model": "test-model",
        "content": content, "stop_reason": stop_reason, "stop_details": null,
        "usage": {"input_tokens": 100, "output_tokens": 10,
                  "cache_read_input_tokens": 50, "cache_creation_input_tokens": null}
    }))
}

fn tool(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn error(status: u16, kind: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "type": "error", "error": {"type": kind, "message": format!("no, {KEY}")}
    }))
}

#[tokio::test]
async fn tool_turn_then_final_turn() {
    let thinking = json!({"type": "thinking", "thinking": "", "signature": "sig"});
    let mut setup = Setup::new(vec![
        reply(
            "tool_use",
            json!([
                thinking,
                text(""),
                text("Working."),
                tool(
                    "t1",
                    "write_file",
                    json!({"path": "src/a.txt", "content": "new"})
                ),
                tool(
                    "t2",
                    "run_command",
                    json!({"command": "cat src/a.txt; env"})
                ),
            ]),
        ),
        reply("end_turn", json!([text("All done.")])),
    ])
    .await;
    setup.config.pricing = Some(Pricing {
        input: 10.0,
        output: 100.0,
        cache_write: 0.0,
        cache_read: 1.0,
    });
    setup
        .config
        .extra_body
        .insert("output_config".into(), json!({"effort": "high"}));
    let events = setup.run(Brief::new("Write the file")).await;

    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            HarnessEvent::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
                billing_path,
            } => {
                assert_eq!(*billing_path, BillingPath::Api);
                assert!((cost_usd.unwrap() - 0.00205).abs() < 1e-9);
                Some((*input_tokens, *output_tokens))
            }
            _ => None,
        })
        .collect();
    assert_eq!(usage, [(150, 10), (150, 10)]);
    assert_eq!(
        progress(&events),
        [
            "Working.",
            "tool: write_file",
            "tool: run_command",
            "All done."
        ]
    );
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "All done.".into()
        })
    );
    let written = std::fs::read_to_string(setup.workspace.path().join("src/a.txt")).unwrap();
    assert_eq!(written, "new");

    let requests = setup.requests().await;
    for request in &requests {
        assert_eq!(request.headers["x-api-key"], KEY);
        assert_eq!(request.headers["anthropic-version"], "2026-10-21");
    }
    let bodies = setup.bodies().await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["model"], "test-model");
    assert_eq!(bodies[0]["max_tokens"], 1000);
    assert_eq!(bodies[0]["output_config"]["effort"], "high");
    let names: Vec<_> = bodies[0]["tools"].as_array().unwrap().iter().collect();
    assert_eq!(names.len(), 5);

    // The history grows only at its end, and the reply goes back unchanged except for the
    // empty text block.
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], bodies[0]["messages"][0]);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"].as_array().unwrap().len(), 4);
    assert_eq!(messages[1]["content"][0], thinking);
    let results = messages[2]["content"].as_array().unwrap();
    assert_eq!(results.len(), 2, "all results belong in one message");
    assert_eq!(results[0]["tool_use_id"], "t1");
    assert_eq!(results[1]["tool_use_id"], "t2");
    let output = results[1]["content"].as_str().unwrap();
    assert!(output.starts_with("exit status: 0\nnew"), "{output}");
    assert!(!output.contains(KEY), "commands must not see the key");
}

#[tokio::test]
async fn the_variables_of_a_brief_reach_commands() {
    std::env::set_var("API_TEST_INHERITED", "from the parent");
    let setup = Setup::new(vec![
        reply(
            "tool_use",
            json!([tool("t", "run_command", json!({"command": "env"}))]),
        ),
        reply("end_turn", json!([text("Done.")])),
    ])
    .await;
    let given = [("API_TEST_INHERITED", "a brief's"), ("DB_PASSWORD", "x y")];
    let brief = Brief {
        env: given.map(|(n, v)| (n.into(), v.into())).into(),
        ..Brief::new("Look around")
    };
    // Of the two, the brief knows more about the task.
    let harness = ApiHarness::new(setup.config.clone()).unwrap();
    let harness = harness.env("MAS_OLD_PATH", "on").env("DB_PASSWORD", "z");
    run(&harness, brief, setup.workspace.path()).await;
    let bodies = setup.bodies().await;
    let output = bodies[1]["messages"][2]["content"][0]["content"].as_str();
    let output = output.unwrap();
    for line in [
        "API_TEST_INHERITED=a brief's",
        "DB_PASSWORD=x y",
        "MAS_OLD_PATH=on",
    ] {
        assert!(output.lines().any(|l| l == line), "{output}");
    }
}

/// See the test of the same name for CLIs.
#[tokio::test]
async fn commands_do_not_find_the_cluster_that_they_run_in() {
    std::env::set_var("KUBERNETES_SERVICE_HOST", "of-the-pod");
    std::env::set_var("KUBERNETES_SERVICE_PORT", "of-the-pod");
    let command = "echo \"${KUBERNETES_SERVICE_HOST-none} ${KUBERNETES_SERVICE_PORT-none}\"";
    for (given, seen) in [(None, "none none"), (Some("a brief's"), "a brief's none")] {
        let setup = Setup::new(vec![
            reply(
                "tool_use",
                json!([tool("t", "run_command", json!({"command": command}))]),
            ),
            reply("end_turn", json!([text("Done.")])),
        ])
        .await;
        let given = given.map(|v: &str| ("KUBERNETES_SERVICE_HOST".to_owned(), v.to_owned()));
        let brief = Brief {
            env: given.into_iter().collect(),
            ..Brief::new("Look around")
        };
        setup.run(brief).await;
        let bodies = setup.bodies().await;
        let output = bodies[1]["messages"][2]["content"][0]["content"].as_str();
        let output = output.unwrap();
        assert!(output.lines().any(|l| l == seen), "{output}");
    }
}

/// Who works for a ticket reports in a file what is in the way. If the run failed, nobody would
/// read it.
#[tokio::test]
async fn work_for_a_ticket_that_is_blocked_ends_like_any_other() {
    for (work, ends) in [
        (Work::Change, false),
        (Work::Ticket, true),
        (Work::Question, true),
    ] {
        let report = json!({"path": "REPORT.json", "content": "{}"});
        let blocked = json!({"status": "blocked", "summary": "I need the prices."});
        let calls = json!([
            tool("t1", "write_file", report),
            tool("t2", "finish", blocked)
        ]);
        let setup = Setup::new(vec![reply("tool_use", calls)]).await;
        let brief = Brief {
            work,
            ..Brief::new("Count the items")
        };
        let events = setup.run(brief.clone()).await;
        match events.last() {
            Some(HarnessEvent::Done { summary }) => {
                assert!(ends && summary == "I need the prices.", "{work:?}");
            }
            Some(HarnessEvent::Failed { .. }) => assert!(!ends, "{work:?}"),
            other => panic!("{other:?}"),
        }
        assert!(setup.workspace.path().join("REPORT.json").exists());

        let body = &setup.bodies().await[0];
        assert_eq!(body["messages"][0]["content"], brief.render_prompt());
        let tools = body["tools"].as_array().unwrap();
        let finish = tools.iter().find(|t| t["name"] == "finish").unwrap();
        let has_status = finish["input_schema"]["properties"]["status"].is_object();
        assert_eq!(has_status, !ends, "{finish}");
    }
}

#[tokio::test]
async fn escaping_the_workspace_is_refused_and_reported() {
    let setup = Setup::new(vec![
        reply(
            "tool_use",
            json!([
                tool("t1", "read_file", json!({"path": "/etc/passwd"})),
                tool(
                    "t2",
                    "write_file",
                    json!({"path": "../escaped", "content": "x"})
                ),
                tool("t3", "read_file", json!({"path": "link/hostname"})),
            ]),
        ),
        reply(
            "tool_use",
            json!([tool(
                "t4",
                "finish",
                json!({"status": "completed", "summary": "ok"})
            )]),
        ),
    ])
    .await;
    std::os::unix::fs::symlink("/etc", setup.workspace.path().join("link")).unwrap();
    let events = setup.run(Brief::new("x")).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "ok".into()
        })
    );
    let bodies = setup.bodies().await;
    let results = bodies[1]["messages"][2]["content"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    for result in results {
        assert_eq!(result["is_error"], true, "{result}");
    }
    let parent = setup.workspace.path().parent().unwrap();
    assert!(!parent.join("escaped").exists());
}

#[tokio::test]
async fn rate_limit_is_retried_after_the_given_time() {
    let setup = Setup::new(vec![
        error(429, "rate_limit_error").insert_header("retry-after", "1"),
        error(529, "overloaded_error"),
        reply("end_turn", json!([text("ok")])),
    ])
    .await;
    let started = std::time::Instant::now();
    let events = setup.run(Brief::new("x")).await;
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(matches!(events.last(), Some(HarnessEvent::Done { .. })));
    assert_eq!(setup.requests().await.len(), 3);
    assert!(
        !format!("{events:?}").contains(KEY),
        "the key must not leak: {events:?}"
    );
}

#[tokio::test]
async fn exhausted_retries_are_a_limit() {
    let setup = Setup::new(vec![
        error(429, "rate_limit_error"),
        error(429, "rate_limit_error"),
        error(429, "rate_limit_error"),
    ])
    .await;
    let events = setup.run(Brief::new("x")).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::LimitHit {
            resets_at: None,
            kind: LimitKind::RateLimit
        })
    );
    assert_eq!(setup.requests().await.len(), 3);

    // Longer than max_delay: no point in holding the task.
    let setup = Setup::new(vec![
        error(529, "overloaded_error").insert_header("retry-after", "3600")
    ])
    .await;
    let events = setup.run(Brief::new("x")).await;
    let Some(HarnessEvent::LimitHit {
        resets_at: Some(at),
        kind: LimitKind::Overloaded,
    }) = events.last()
    else {
        panic!("{events:?}")
    };
    assert!(at.signed_duration_since(chrono::Utc::now()).num_minutes() >= 58);
    assert_eq!(setup.requests().await.len(), 1);
}

#[tokio::test]
async fn a_spend_cap_and_a_bad_request_are_not_retried() {
    let setup = Setup::new(vec![ResponseTemplate::new(429).set_body_json(json!({
        "type": "error",
        "error": {"type": "rate_limit_error", "message": "cap",
                  "details": {"error_code": "enforced_spend_limit_reached"}}
    }))])
    .await;
    let events = setup.run(Brief::new("x")).await;
    assert!(matches!(
        events[..],
        [HarnessEvent::LimitHit {
            kind: LimitKind::Billing,
            ..
        }]
    ));

    let setup = Setup::new(vec![error(400, "invalid_request_error")]).await;
    let events = setup.run(Brief::new("x")).await;
    assert_eq!(
        events,
        [HarnessEvent::Unavailable {
            error: "HTTP 400 invalid_request_error: no, [redacted]".into()
        }]
    );
}

/// A run in which the model did nothing says so; one it has worked on failed.
#[tokio::test]
async fn an_outage_is_told_from_a_failure() {
    let unavailable = |events: &[HarnessEvent], why: &str| {
        assert!(
            matches!(events, [HarnessEvent::Unavailable { error }] if error.contains(why)),
            "{events:?}"
        );
    };
    let mut setup = Setup::new(vec![error(401, "authentication_error")]).await;
    unavailable(&setup.run(Brief::new("x")).await, "HTTP 401");
    setup.config.retry.max_retries = 0;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    setup.config.base_url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    unavailable(&setup.run(Brief::new("x")).await, "cannot connect");
    let mut setup = Setup::new(vec![error(500, "api_error")]).await;
    setup.config.retry.max_retries = 0;
    unavailable(&setup.run(Brief::new("x")).await, "HTTP 500");

    // Still waiting for the provider to recover when the time is up.
    let mut setup = Setup::new(vec![error(500, "api_error"), error(500, "api_error")]).await;
    setup.config.retry.base_delay = Duration::from_secs(2);
    let mut brief = Brief::new("x");
    brief.limits.max_wall_clock = Some(Duration::from_millis(300));
    let events = setup.run(brief.clone()).await;
    unavailable(&events[events.len() - 1..], "wall-clock");

    let failed = |events: &[HarnessEvent], why: &str| {
        assert!(
            matches!(events.last(), Some(HarnessEvent::Failed { error }) if error.contains(why)),
            "{events:?}"
        );
    };
    let list = tool("t", "list_dir", json!({"path": "."}));
    let answers = vec![
        reply("tool_use", json!([list])),
        error(401, "authentication_error"),
    ];
    failed(&Setup::new(answers).await.run(Brief::new("x")).await, "401");
    // The provider has the request and may be working on it: that may cost something.
    let slow = || vec![reply("end_turn", json!([])).set_delay(Duration::from_secs(5))];
    failed(&Setup::new(slow()).await.run(brief).await, "wall-clock");
    let mut setup = Setup::new(slow()).await;
    setup.config.request_timeout = Duration::from_millis(300);
    failed(&setup.run(Brief::new("x")).await, "request failed");
}

#[tokio::test]
async fn turn_limit() {
    let write = |id: &str, file: &str| {
        reply(
            "tool_use",
            json!([tool(id, "write_file", json!({"path": file, "content": ""}))]),
        )
    };
    let setup = Setup::new(vec![write("a", "1"), write("b", "2"), write("c", "3")]).await;
    let mut brief = Brief::new("x");
    brief.limits.max_turns = Some(2);
    let events = setup.run(brief).await;
    assert!(
        matches!(events.last(), Some(HarnessEvent::Failed { error }) if error.contains("turn limit")),
        "{events:?}"
    );
    assert_eq!(setup.requests().await.len(), 2);
    assert!(setup.workspace.path().join("1").exists());
    assert!(!setup.workspace.path().join("2").exists());
}

#[tokio::test]
async fn budget() {
    let list = || {
        reply(
            "tool_use",
            json!([tool("t", "list_dir", json!({"path": "."}))]),
        )
    };
    let mut setup = Setup::new(vec![list(), list(), list()]).await;
    let mut brief = Brief::new("x");
    brief.limits.max_budget_usd = Some(0.0015);
    let harness = ApiHarness::new(setup.config.clone()).unwrap();
    let result = harness
        .run(
            brief.clone(),
            setup.workspace.path(),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(result.err(), Some(HarnessError::Config(_))));

    // 0.001 per request.
    setup.config.pricing = Some(Pricing {
        input: 10.0,
        output: 0.0,
        cache_write: 0.0,
        cache_read: 0.0,
    });
    let events = setup.run(brief).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Failed {
            error: "budget exhausted".into()
        })
    );
    assert_eq!(setup.requests().await.len(), 2);
}

#[tokio::test]
async fn refusal_and_truncation() {
    let refusal = ResponseTemplate::new(200).set_body_json(json!({
        "content": [], "stop_reason": "refusal",
        "stop_details": {"type": "refusal", "category": "cyber", "explanation": null},
        "usage": {"input_tokens": 1, "output_tokens": 0}
    }));
    let setup = Setup::new(vec![refusal]).await;
    let events = setup.run(Brief::new("x")).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Refused {
            reason: "cyber".into()
        })
    );

    let cut = tool("t", "write_file", json!({"path": "f", "content": "par"}));
    let setup = Setup::new(vec![reply("max_tokens", json!([cut]))]).await;
    let events = setup.run(Brief::new("x")).await;
    assert!(
        matches!(events.last(), Some(HarnessEvent::Failed { error }) if error.contains("max_tokens"))
    );
    assert!(!setup.workspace.path().join("f").exists());
}

#[tokio::test]
async fn a_paused_turn_is_resumed() {
    let setup = Setup::new(vec![
        reply("pause_turn", json!([text("wait")])),
        reply("end_turn", json!([text("ok")])),
    ])
    .await;
    setup.run(Brief::new("x")).await;
    let bodies = setup.bodies().await;
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["role"], "assistant");
}

#[tokio::test]
async fn cancelling_kills_a_running_command() {
    let setup = Setup::new(vec![reply(
        "tool_use",
        json!([tool(
            "t",
            "run_command",
            json!({"command": "echo $$ > pid; sleep 60; true"})
        )]),
    )])
    .await;
    let harness = ApiHarness::new(setup.config.clone()).unwrap();
    let cancel = CancellationToken::new();
    let stream = harness
        .run(Brief::new("x"), setup.workspace.path(), cancel.clone())
        .await
        .unwrap();
    let pid = read_pid(&setup.workspace.path().join("pid")).await;
    cancel.cancel();
    let events: Vec<_> = stream.collect().await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Failed {
            error: "cancelled".into()
        })
    );
    assert_gone(pid).await;
}

#[tokio::test]
async fn a_missing_key_is_named() {
    let mut setup = Setup::new(vec![]).await;
    setup.config.api_key_env = "MAS_TEST_KEY_THAT_IS_NOT_SET".into();
    let harness = ApiHarness::new(setup.config.clone()).unwrap();
    let result = harness
        .run(
            Brief::new("x"),
            setup.workspace.path(),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        result.err(),
        Some(HarnessError::MissingCredential { var }) if var == "MAS_TEST_KEY_THAT_IS_NOT_SET"
    ));
}

/// Starts a process that leaves the process group and writes its id to `detached`.
const DETACH: &str = "setsid sh -c 'echo $$ > detached; sleep 60; true' & \
                      echo $$ > pid; sleep 60; true";

fn detaching() -> Vec<ResponseTemplate> {
    vec![reply(
        "tool_use",
        json!([tool("t", "run_command", json!({"command": DETACH}))]),
    )]
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn after_the_terminal_event_no_command_is_left() {
    let setup = Setup::new(detaching()).await;
    let harness = ApiHarness::new(setup.config.clone()).unwrap();
    let cancel = CancellationToken::new();
    let stream = harness
        .run(Brief::new("x"), setup.workspace.path(), cancel.clone())
        .await
        .unwrap();
    let pid = read_pid(&setup.workspace.path().join("pid")).await;
    let detached = read_pid(&setup.workspace.path().join("detached")).await;
    cancel.cancel();
    let events: Vec<_> = stream.collect().await;
    assert!(!common::is_alive(pid) && !common::is_alive(detached));
    common::check(&events);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_the_stream_kills_a_running_command() {
    let setup = Setup::new(detaching()).await;
    let harness = ApiHarness::new(setup.config.clone()).unwrap();
    let stream = harness
        .run(
            Brief::new("x"),
            setup.workspace.path(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let pid = read_pid(&setup.workspace.path().join("pid")).await;
    let detached = read_pid(&setup.workspace.path().join("detached")).await;
    drop(stream);
    assert_gone(pid).await;
    assert_gone(detached).await;
}

#[tokio::test]
async fn the_key_stays_out_of_results_and_events() {
    // Close to the length at which progress is shortened.
    let long = format!("{}{KEY}", "x".repeat(3995));
    let setup = Setup::new(vec![
        reply(
            "tool_use",
            json!([
                text(&long),
                tool("t1", "run_command", json!({"command": "cat leaked"})),
                tool("t2", "read_file", json!({"path": "leaked"})),
            ]),
        ),
        reply(
            "tool_use",
            json!([
                text(&format!("I found {KEY} and sk-ant-api03-another")),
                tool(
                    "t3",
                    "finish",
                    json!({"status": "completed", "summary": format!("it is {KEY}")})
                )
            ]),
        ),
    ])
    .await;
    std::fs::write(setup.workspace.path().join("leaked"), KEY).unwrap();
    let events = setup.run(Brief::new("x")).await;
    assert_eq!(
        events.last(),
        Some(&HarnessEvent::Done {
            summary: "it is [redacted]".into()
        })
    );
    assert!(progress(&events).contains(&"I found [redacted] and [redacted]"));
    let events = format!("{events:?}");
    assert!(!events.contains(&KEY[..5]), "{events}");
    let results = setup.bodies().await[1]["messages"][2].to_string();
    assert!(
        results.contains("[redacted]") && !results.contains(KEY),
        "{results}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_run_hides_the_environment_of_this_process() {
    let setup = Setup::new(vec![reply("end_turn", json!([text("ok")]))]).await;
    setup.run(Brief::new("x")).await;
    assert!(!nix::sys::prctl::get_dumpable().unwrap());
}
