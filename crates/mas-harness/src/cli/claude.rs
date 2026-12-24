use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{describe_exit, EventMapper, ExitInfo, MAX_PROGRESS};
use crate::error::clip;
use crate::{BillingPath, HarnessEvent, LimitKind};

/// Most shown of what a denied call was given.
const MAX_DENIED: usize = 300;
/// Providers in `modelUsage` that bill neither a subscription nor an Anthropic API key.
const CLOUD_PROVIDERS: &[&str] = &["bedrock", "vertex", "foundry", "anthropicAws", "mantle"];

/// Mapper for Claude Code's `--output-format stream-json --verbose`.
///
/// Written against the "Run Claude Code programmatically" page and the message types of
/// the Agent SDK reference (read 2026-12-23), and tolerant: unknown messages are ignored,
/// lines that are not JSON become `Progress`, missing fields never fail a run.
///
/// A run may contain several `result` messages, since finished background work can start
/// another turn. So the outcome is decided when the process exits, from the last result.
#[derive(Debug)]
pub struct ClaudeMapper {
    billing_path: BillingPath,
    /// See [`Self::key_source_unreported`].
    key_source_unreported: bool,
    /// The latest limit rejection that no later message has lifted.
    limit: Option<(Option<DateTime<Utc>>, LimitKind)>,
    /// `error` of the latest assistant message.
    assistant_error: Option<String>,
    /// Outcome according to the latest result.
    outcome: Option<HarnessEvent>,
    /// Running totals already reported.
    reported: Totals,
    /// Usage by message id, reported only if the run ends without any result.
    unconfirmed: HashMap<String, Totals>,
    /// Something was used. Messages the CLI makes up itself, such as the one about an
    /// expired login, come with zeros.
    worked: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Totals {
    input: u64,
    output: u64,
    cost: Option<f64>,
}

impl Totals {
    fn is_nothing(&self) -> bool {
        self.input == 0 && self.output == 0 && self.cost.unwrap_or(0.0) == 0.0
    }
}

impl ClaudeMapper {
    /// A mapper for one run that is expected to be paid through `billing_path`.
    pub fn new(billing_path: BillingPath) -> Self {
        Self {
            billing_path,
            key_source_unreported: false,
            limit: None,
            assistant_error: None,
            outcome: None,
            reported: Totals::default(),
            unconfirmed: HashMap::new(),
            worked: false,
        }
    }

    /// For a credential that the CLI does not report as an API key. Version 2.1.357 says
    /// `apiKeySource: "none"` for `ANTHROPIC_AUTH_TOKEN`, just as for a subscription, so
    /// that value no longer counts as a mismatch. [`super::CliHarness::claude`] sets this
    /// where it is needed.
    #[must_use]
    pub fn key_source_unreported(mut self) -> Self {
        self.key_source_unreported = true;
        self
    }

    fn usage(&self, totals: Totals) -> HarnessEvent {
        HarnessEvent::Usage {
            input_tokens: totals.input,
            output_tokens: totals.output,
            cost_usd: totals.cost,
            billing_path: self.billing_path,
        }
    }

    fn system(&mut self, message: &Value) -> Vec<HarnessEvent> {
        match str_at(message, "/subtype") {
            Some("init") => {
                let source = str_at(message, "/apiKeySource");
                if let Some(source) = source {
                    let has_key = !matches!(source, "none" | "oauth");
                    let wants_key = self.billing_path == BillingPath::Api;
                    if has_key != wants_key && !(wants_key && self.key_source_unreported) {
                        return vec![HarnessEvent::failed(format!(
                            "billing path mismatch: expected {}, but the CLI reports API key \
                             source {source:?}",
                            self.billing_path
                        ))];
                    }
                }
                let model = str_at(message, "/model").unwrap_or("unknown");
                let mut events = vec![HarnessEvent::progress(format!(
                    "session started, model {model}"
                ))];
                if source.is_none() {
                    events.push(HarnessEvent::progress(
                        "warning: the CLI does not report its API key source, so the billing \
                         path is not confirmed",
                    ));
                }
                events
            }
            Some("api_retry") => {
                if let Some(limit) = message.get("usage_limit").filter(|v| v.is_object()) {
                    // The CLI would now sleep until the reset, possibly for days.
                    let mut events = self.interrupted();
                    events.push(HarnessEvent::LimitHit {
                        resets_at: limit.get("resets_at").and_then(timestamp),
                        kind: LimitKind::UsageLimit,
                    });
                    return events;
                }
                vec![HarnessEvent::progress(format!(
                    "API request failed ({}), retrying",
                    str_at(message, "/error").unwrap_or("unknown")
                ))]
            }
            _ => Vec::new(),
        }
    }

    fn rate_limit(&mut self, message: &Value) -> Vec<HarnessEvent> {
        let Some(info) = message.get("rate_limit_info") else {
            return Vec::new();
        };
        if str_at(info, "/status") != Some("rejected") {
            self.limit = None;
            return Vec::new();
        }
        let kind = if str_at(info, "/errorCode") == Some("credits_required") {
            LimitKind::Billing
        } else {
            LimitKind::UsageLimit
        };
        self.limit = Some((info.get("resetsAt").and_then(timestamp), kind));
        // Not terminal yet: the run goes on if the account has usage credits.
        vec![HarnessEvent::progress("a usage limit was reached")]
    }

    fn assistant(&mut self, message: &Value) -> Vec<HarnessEvent> {
        let main_thread = message
            .get("parent_tool_use_id")
            .map_or(true, Value::is_null);
        if main_thread {
            self.assistant_error = str_at(message, "/error").map(String::from);
        }
        let usage = message.pointer("/message/usage").map(api_usage);
        self.worked |= match usage {
            Some(usage) => !usage.is_nothing(),
            None => str_at(message, "/error").is_none(),
        };
        if let (Some(id), Some(usage)) = (str_at(message, "/message/id"), usage) {
            // One API message can be split over several lines that repeat its usage.
            self.unconfirmed.insert(id.to_owned(), usage);
        }
        let blocks = message
            .pointer("/message/content")
            .and_then(Value::as_array);
        blocks
            .into_iter()
            .flatten()
            .filter_map(|block| match str_at(block, "/type")? {
                "text" if main_thread => {
                    let text = str_at(block, "/text")?.trim();
                    (!text.is_empty()).then(|| clip(text, MAX_PROGRESS))
                }
                "tool_use" => Some(format!("tool: {}", str_at(block, "/name")?)),
                _ => None,
            })
            .map(HarnessEvent::progress)
            .collect()
    }

    fn result(&mut self, message: &Value) -> Vec<HarnessEvent> {
        if self.billing_path == BillingPath::Subscription {
            if let Some(provider) = cloud_provider(message) {
                self.worked = true;
                // Reporting this as subscription usage would be false.
                return vec![HarnessEvent::failed(format!(
                    "billing path mismatch: expected subscription, but provider {provider:?} \
                     served the run"
                ))];
            }
        }
        let mut events: Vec<_> = self.result_usage(message).into_iter().collect();
        events.extend(denials(message));
        let numbers = ["usage", "modelUsage", "total_cost_usd"];
        // Whoever reached a limit of the run has worked, and without numbers nobody knows.
        self.worked |= !self.reported.is_nothing()
            || str_at(message, "/subtype").is_some_and(|s| s.starts_with("error_max"))
            || numbers.iter().all(|name| message.get(name).is_none());
        let outcome = self.result_outcome(message);
        self.outcome = Some(match (outcome, self.outcome.take()) {
            // An empty follow-up result must not hide the answer.
            (HarnessEvent::Done { summary }, Some(HarnessEvent::Done { summary: earlier }))
                if summary.is_empty() =>
            {
                HarnessEvent::Done { summary: earlier }
            }
            (outcome, _) => outcome,
        });
        events
    }

    /// Usage since the previous result. `modelUsage` and `total_cost_usd` are running
    /// totals of the process; `usage` covers one turn and misses subagents.
    fn result_usage(&mut self, message: &Value) -> Option<HarnessEvent> {
        let first = self.outcome.is_none();
        let mut totals = Totals::default();
        let models = message.get("modelUsage").and_then(Value::as_object);
        match models.filter(|models| !models.is_empty()) {
            Some(models) => {
                for model in models.values() {
                    totals.input = [
                        "inputTokens",
                        "cacheReadInputTokens",
                        "cacheCreationInputTokens",
                    ]
                    .iter()
                    .fold(totals.input, |sum, key| {
                        sum.saturating_add(u64_at(model, key))
                    });
                    totals.output = totals.output.saturating_add(u64_at(model, "outputTokens"));
                }
            }
            None => {
                let turn = message.get("usage").map(api_usage).unwrap_or_default();
                totals.input = self.reported.input.saturating_add(turn.input);
                totals.output = self.reported.output.saturating_add(turn.output);
            }
        }
        totals.cost = message.get("total_cost_usd").and_then(Value::as_f64);

        let before = self.reported;
        self.reported = Totals {
            input: before.input.max(totals.input),
            output: before.output.max(totals.output),
            cost: totals.cost.or(before.cost),
        };
        let delta = Totals {
            input: totals.input.saturating_sub(before.input),
            output: totals.output.saturating_sub(before.output),
            cost: totals
                .cost
                .map(|cost| (cost - before.cost.unwrap_or(0.0)).max(0.0)),
        };
        (first || !delta.is_nothing()).then(|| self.usage(delta))
    }

    fn result_outcome(&self, message: &Value) -> HarnessEvent {
        let subtype = str_at(message, "/subtype").unwrap_or("success");
        let mut text = str_at(message, "/result").unwrap_or_default().to_owned();
        if text.is_empty() {
            let errors = message.get("errors").and_then(Value::as_array);
            text = errors
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("; ");
        }
        if str_at(message, "/stop_reason") == Some("refusal") {
            let reason = if text.is_empty() {
                "the model declined the request".into()
            } else {
                text
            };
            return HarnessEvent::Refused { reason };
        }
        match subtype {
            "error_max_turns" => return HarnessEvent::failed("turn limit reached"),
            "error_max_budget_usd" => return HarnessEvent::failed("budget exhausted"),
            _ => {}
        }
        let is_error = message
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(subtype != "success");
        if !is_error {
            return HarnessEvent::Done { summary: text };
        }
        if let Some(limit) = self.limit_behind(message, &text) {
            return limit;
        }
        if text.is_empty() {
            text = subtype.to_owned();
        }
        HarnessEvent::failed(text)
    }

    /// The limit that explains an error result, if one does.
    fn limit_behind(&self, message: &Value, text: &str) -> Option<HarnessEvent> {
        let status = message.get("api_error_status").and_then(Value::as_u64);
        let error = self.assistant_error.as_deref();
        let lower = text.to_lowercase();
        let hit = lower.contains("hit your") && lower.contains("limit");
        let kind = if error == Some("billing_error")
            || status == Some(402)
            || lower.contains("spend limit")
            || lower.contains("shared budget")
        {
            LimitKind::Billing
        } else if hit || lower.contains("usage limit reached") {
            LimitKind::UsageLimit
        } else if status == Some(529) {
            LimitKind::Overloaded
        } else if error == Some("rate_limit") || status == Some(429) {
            self.limit.map_or(LimitKind::RateLimit, |(_, kind)| kind)
        } else {
            return None;
        };
        // Old versions print `Claude AI usage limit reached|<unix seconds>`.
        let from_text = || {
            let (_, seconds) = text.rsplit_once('|')?;
            DateTime::from_timestamp(seconds.trim().parse().ok()?, 0)
        };
        Some(HarnessEvent::LimitHit {
            resets_at: self.limit.and_then(|(at, _)| at).or_else(from_text),
            kind,
        })
    }
}

impl EventMapper for ClaudeMapper {
    fn line(&mut self, line: &str) -> Vec<HarnessEvent> {
        if line.trim().is_empty() {
            return Vec::new();
        }
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return vec![HarnessEvent::progress(clip(line, MAX_PROGRESS))];
        };
        match str_at(&message, "/type") {
            Some("system") => self.system(&message),
            Some("rate_limit_event") => self.rate_limit(&message),
            Some("assistant") => self.assistant(&message),
            Some("result") => self.result(&message),
            _ => Vec::new(),
        }
    }

    fn finish(&mut self, exit: &ExitInfo) -> Vec<HarnessEvent> {
        match self.outcome.take() {
            Some(HarnessEvent::Done { .. }) if !exit.success => {
                vec![HarnessEvent::failed(format!(
                    "the CLI reported success but ended with {}",
                    describe_exit(exit)
                ))]
            }
            Some(outcome) => vec![outcome],
            None => {
                let mut events = self.interrupted();
                events.push(match self.limit {
                    Some((resets_at, kind)) => HarnessEvent::LimitHit { resets_at, kind },
                    None => HarnessEvent::failed(format!(
                        "the CLI ended without a result, {}",
                        describe_exit(exit)
                    )),
                });
                events
            }
        }
    }

    /// Without a result, the usage of the messages seen so far is the best lower bound.
    fn interrupted(&mut self) -> Vec<HarnessEvent> {
        if self.outcome.is_some() || self.unconfirmed.is_empty() {
            return Vec::new();
        }
        let totals = self
            .unconfirmed
            .drain()
            .fold(Totals::default(), |sum, (_, one)| Totals {
                input: sum.input.saturating_add(one.input),
                output: sum.output.saturating_add(one.output),
                cost: None,
            });
        vec![self.usage(totals)]
    }

    fn model_worked(&self) -> bool {
        self.worked
    }
}

/// What the CLI would not let the agent do, for whoever has to change its arguments.
fn denials(result: &Value) -> Option<HarnessEvent> {
    let denied = result.get("permission_denials")?.as_array()?;
    let first = denied.first()?;
    let tool = str_at(first, "/tool_name").unwrap_or("a tool");
    let input = first.get("tool_input").map(Value::to_string);
    Some(HarnessEvent::progress(format!(
        "warning: the CLI denied {} tool calls, first {tool} with {}",
        denied.len(),
        clip(&input.unwrap_or_default(), MAX_DENIED)
    )))
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer)?.as_str()
}

fn u64_at(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Totals of a Messages API `usage` object.
fn api_usage(usage: &Value) -> Totals {
    Totals {
        input: u64_at(usage, "input_tokens")
            .saturating_add(u64_at(usage, "cache_read_input_tokens"))
            .saturating_add(u64_at(usage, "cache_creation_input_tokens")),
        output: u64_at(usage, "output_tokens"),
        cost: None,
    }
}

fn cloud_provider(result: &Value) -> Option<&str> {
    let models = result.get("modelUsage")?.as_object()?;
    models
        .values()
        .filter_map(|model| str_at(model, "/provider"))
        .find(|provider| CLOUD_PROVIDERS.contains(provider))
}

/// Unix seconds, or milliseconds if the number is too large for seconds.
fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    // Truncating a fraction of a second is fine.
    let number = value
        .as_i64()
        .or_else(|| value.as_f64().map(|n| n as i64))?;
    if number > 100_000_000_000 {
        DateTime::from_timestamp_millis(number)
    } else {
        DateTime::from_timestamp(number, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exit(success: bool) -> ExitInfo {
        ExitInfo {
            success,
            status: if success {
                "exit status: 0"
            } else {
                "exit status: 1"
            }
            .into(),
            stderr_tail: String::new(),
        }
    }

    fn feed(mapper: &mut ClaudeMapper, messages: &[Value]) -> Vec<HarnessEvent> {
        messages
            .iter()
            .flat_map(|message| mapper.line(&message.to_string()))
            .collect()
    }

    fn outcome(messages: &[Value]) -> HarnessEvent {
        let mut mapper = ClaudeMapper::new(BillingPath::Subscription);
        feed(&mut mapper, messages);
        mapper.finish(&exit(true)).pop().unwrap()
    }

    fn error_result(status: u64, text: &str) -> Value {
        json!({"type": "result", "subtype": "success", "is_error": true,
               "api_error_status": status, "result": text})
    }

    #[test]
    fn denied_calls_are_reported() {
        let denied = |tool: &str| json!({"tool_name": tool, "tool_input": {"command": "sh x.sh"}});
        let result = json!({"type": "result", "subtype": "success", "result": "Not tested.",
                            "permission_denials": [denied("Bash"), denied("Read")]});
        let mut mapper = ClaudeMapper::new(BillingPath::Subscription);
        let events = feed(&mut mapper, &[result]);
        let want = r#"warning: the CLI denied 2 tool calls, first Bash with {"command":"sh x.sh"}"#;
        assert!(events.contains(&HarnessEvent::progress(want)), "{events:?}");
    }

    #[test]
    fn running_totals_become_increments() {
        let result = |input: u64, cost: f64, text: &str| {
            json!({"type": "result", "subtype": "success", "is_error": false, "result": text,
                   "total_cost_usd": cost, "usage": {"input_tokens": 1, "output_tokens": 1},
                   "modelUsage": {"m": {"inputTokens": input, "outputTokens": 5,
                                        "cacheReadInputTokens": 100}}})
        };
        let mut mapper = ClaudeMapper::new(BillingPath::Subscription);
        let events = feed(
            &mut mapper,
            &[
                result(10, 0.5, "answer"),
                result(10, 0.5, ""),
                result(30, 0.75, ""),
            ],
        );
        let usage = |input_tokens, output_tokens, cost| HarnessEvent::Usage {
            input_tokens,
            output_tokens,
            cost_usd: Some(cost),
            billing_path: BillingPath::Subscription,
        };
        assert_eq!(events, [usage(110, 5, 0.5), usage(20, 0, 0.25)]);
        assert_eq!(
            mapper.finish(&exit(true)),
            [HarnessEvent::Done {
                summary: "answer".into()
            }]
        );
    }

    #[test]
    fn limits_are_told_apart() {
        let kind = |messages: &[Value]| match outcome(messages) {
            HarnessEvent::LimitHit { kind, .. } => kind,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            kind(&[error_result(
                429,
                "You've hit your session limit · resets 3:45pm"
            )]),
            LimitKind::UsageLimit
        );
        assert_eq!(
            kind(&[error_result(429, "You've hit your monthly spend limit")]),
            LimitKind::Billing
        );
        assert_eq!(
            kind(&[error_result(429, "API Error")]),
            LimitKind::RateLimit
        );
        assert_eq!(
            kind(&[error_result(529, "API Error")]),
            LimitKind::Overloaded
        );
        assert_eq!(
            outcome(&[error_result(0, "Claude AI usage limit reached|1800000000")]),
            HarnessEvent::LimitHit {
                resets_at: DateTime::from_timestamp(1_800_000_000, 0),
                kind: LimitKind::UsageLimit
            }
        );
        assert!(matches!(
            outcome(&[error_result(401, "Invalid API key")]),
            HarnessEvent::Failed { .. }
        ));
    }

    #[test]
    fn a_rejection_covered_by_credits_is_not_a_limit() {
        let rejected = json!({"type": "rate_limit_event", "rate_limit_info":
                              {"status": "rejected", "resetsAt": 1_800_000_000}});
        let done = json!({"type": "result", "subtype": "success", "is_error": false,
                          "result": "ok"});
        let turns = json!({"type": "result", "subtype": "error_max_turns", "is_error": true});
        assert!(matches!(
            outcome(&[rejected.clone(), done]),
            HarnessEvent::Done { .. }
        ));
        assert!(matches!(
            outcome(&[rejected.clone(), turns]),
            HarnessEvent::Failed { .. }
        ));
        // Without a result the rejection is the explanation.
        assert_eq!(
            outcome(&[rejected]),
            HarnessEvent::LimitHit {
                resets_at: DateTime::from_timestamp(1_800_000_000, 0),
                kind: LimitKind::UsageLimit
            }
        );
    }

    #[test]
    fn waiting_for_a_reset_ends_the_run() {
        let mut mapper = ClaudeMapper::new(BillingPath::Subscription);
        let events = feed(
            &mut mapper,
            &[
                json!({"type": "system", "subtype": "api_retry", "error": "rate_limit",
                     "usage_limit": {"resets_at": 1_800_000_000}}),
            ],
        );
        assert!(events.last().unwrap().is_terminal());
    }

    #[test]
    fn refusal_is_reported() {
        assert_eq!(
            outcome(&[
                json!({"type": "result", "subtype": "success", "is_error": false,
                             "stop_reason": "refusal", "result": ""})
            ]),
            HarnessEvent::Refused {
                reason: "the model declined the request".into()
            }
        );
    }

    #[test]
    fn a_different_billing_path_ends_the_run() {
        let init = |source| json!({"type": "system", "subtype": "init", "apiKeySource": source});
        let failed = |path, message: Value| {
            let events = feed(&mut ClaudeMapper::new(path), &[message]);
            matches!(events.last(), Some(HarnessEvent::Failed { .. }))
        };
        assert!(failed(BillingPath::Subscription, init("apiKeyHelper")));
        assert!(failed(BillingPath::Subscription, init("ANTHROPIC_API_KEY")));
        assert!(!failed(BillingPath::Subscription, init("none")));
        assert!(failed(BillingPath::Api, init("none")));
        assert!(!failed(BillingPath::Api, init("ANTHROPIC_API_KEY")));

        let bearer = |path| ClaudeMapper::new(path).key_source_unreported();
        let events = feed(&mut bearer(BillingPath::Api), &[init("none")]);
        assert!(!events.iter().any(HarnessEvent::is_terminal));
        let events = feed(
            &mut bearer(BillingPath::Subscription),
            &[init("apiKeyHelper")],
        );
        assert!(events.iter().any(HarnessEvent::is_terminal));

        let silent = json!({"type": "system", "subtype": "init", "model": "m"});
        let events = feed(&mut ClaudeMapper::new(BillingPath::Subscription), &[silent]);
        assert!(
            matches!(&events[..], [_, HarnessEvent::Progress { text }] if text.contains("not confirmed")),
            "{events:?}"
        );
        assert!(failed(
            BillingPath::Subscription,
            json!({"type": "result", "modelUsage": {"m": {"provider": "bedrock"}}})
        ));
    }

    #[test]
    fn usage_survives_a_run_without_result() {
        let assistant = |id, output| {
            json!({"type": "assistant", "message": {"id": id, "content": [],
                   "usage": {"input_tokens": 10, "output_tokens": output}}})
        };
        let mut mapper = ClaudeMapper::new(BillingPath::Subscription);
        feed(
            &mut mapper,
            &[assistant("a", 1), assistant("a", 3), assistant("b", 4)],
        );
        let events = mapper.finish(&exit(false));
        assert_eq!(
            events[0],
            HarnessEvent::Usage {
                input_tokens: 20,
                output_tokens: 7,
                cost_usd: None,
                billing_path: BillingPath::Subscription
            }
        );
        assert!(matches!(events[1], HarnessEvent::Failed { .. }));
    }

    #[test]
    fn odd_shapes_never_fail() {
        let mut mapper = ClaudeMapper::new(BillingPath::Subscription);
        for line in [
            "null",
            "[]",
            "3",
            r#"{"type":7}"#,
            r#"{"type":"assistant"}"#,
            r#"{"type":"assistant","message":{"content":"text"}}"#,
            r#"{"type":"rate_limit_event"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1e300}}"#,
            r#"{"type":"result","modelUsage":[],"usage":null,"errors":{}}"#,
            r#"{"type":"stream_event"}"#,
        ] {
            assert!(!mapper.line(line).iter().any(HarnessEvent::is_terminal));
        }
    }
}
