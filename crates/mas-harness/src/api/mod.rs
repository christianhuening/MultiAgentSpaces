mod tools;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::stream::BoxStream;
use reqwest::header::{HeaderValue, RETRY_AFTER};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;

use crate::error::clip;
use crate::redact::Secrets;
use crate::run_mark::hide_own_process;
use crate::stream::{channel, check_workspace, Emitter};
use crate::{BillingPath, Brief, Caps, Harness, HarnessError, HarnessEvent, LimitKind, Mode};
use tools::Toolbox;

const API_VERSION: &str = "2026-10-21";

/// Time limit for reaching the API at all, so that a connection that goes nowhere is told
/// from an answer that takes long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

const SYSTEM_PROMPT: &str = "You are a software engineer working unattended in a source \
repository; nobody can answer questions. Use the tools to inspect and edit the files of the \
workspace and, if you can run commands, to run its build and tests. File paths are relative \
to the workspace root. When the work is complete, or you find that it cannot be completed, call the finish tool.";

/// Request fields the harness controls itself, plus `fallbacks`, whose replies need
/// handling that this loop does not have.
const RESERVED: &[&str] = &[
    "model",
    "max_tokens",
    "system",
    "messages",
    "tools",
    "stream",
    "fallbacks",
];

/// Prices in US dollars per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pricing {
    /// Uncached input.
    pub input: f64,
    /// Output.
    pub output: f64,
    /// Input written to the prompt cache.
    pub cache_write: f64,
    /// Input read from the prompt cache.
    pub cache_read: f64,
}

/// How often and how long to retry a request that was rejected for load reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retries after the first attempt.
    pub max_retries: u32,
    /// First delay if the server names none; doubles with every retry.
    pub base_delay: Duration,
    /// Longest delay. If the server asks for more, the run ends with `LimitHit` at once.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(60),
        }
    }
}

/// Argument of a [`CommandAccess::Wrapped`] command that is replaced by the absolute path
/// of the workspace.
pub const WORKSPACE_PLACEHOLDER: &str = "{workspace}";

/// Whether and how the model may run commands.
///
/// Whatever is chosen, a command starts in the workspace, does not inherit variables that
/// look like credentials, start with `MAS_` or lead to the cluster that this process runs in,
/// gets those of [`ApiHarness::env`] and [`Brief::env`], and is limited in time and output.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CommandAccess {
    /// Not at all: the model only has the file tools, which cannot leave the workspace except
    /// to read what [`ApiConfig::readable`] names.
    #[default]
    Disabled,
    /// With all rights of the current user: a command can read and change everything the
    /// user can, and use the network. For workers that are themselves confined.
    Unconfined,
    /// Behind a program that confines it: `sh -c <command>` is appended to this argument
    /// list. An argument equal to [`WORKSPACE_PLACEHOLDER`] is replaced. For example, with
    /// bubblewrap: `bwrap --ro-bind /usr /usr … --bind {workspace} {workspace}
    /// --unshare-all --die-with-parent --`. How well it confines is up to the program.
    Wrapped(Vec<String>),
}

/// Configuration of an [`ApiHarness`].
#[derive(Debug, Clone, PartialEq)]
pub struct ApiConfig {
    /// Model id.
    pub model: String,
    /// Base URL, e.g. `https://api.anthropic.com`; `/v1/messages` is appended.
    pub base_url: String,
    /// `max_tokens` of each request. Requests are not streamed, so very large values
    /// risk running into `request_timeout`.
    pub max_tokens: u32,
    /// Name of the environment variable that holds the API key.
    pub api_key_env: String,
    /// Needed for `cost_usd` and for briefs with a budget.
    pub pricing: Option<Pricing>,
    /// Turn limit for briefs that set none.
    pub default_max_turns: u32,
    /// Time limit of one HTTP request.
    pub request_timeout: Duration,
    /// Whether the model may run commands. Off by default, because the harness itself
    /// cannot confine them.
    pub commands: CommandAccess,
    /// Directories outside the workspace that the file tools may read but not change, as
    /// paths relative to it, for example `../fixture`. Those that are not there are left out.
    pub readable: Vec<String>,
    /// Longest time one `run_command` call may take.
    pub command_timeout: Duration,
    /// Most bytes of a file or of command output shown to the model per call.
    pub max_tool_output: usize,
    /// Retry behaviour.
    pub retry: RetryPolicy,
    /// Further top-level request fields, e.g. `{"output_config": {"effort": "high"}}`.
    /// Fields the harness sets itself are rejected, except `cache_control`.
    pub extra_body: Map<String, Value>,
}

impl ApiConfig {
    /// The four settings without a sensible default, and defaults for the rest.
    pub fn new(
        model: impl Into<String>,
        base_url: impl Into<String>,
        max_tokens: u32,
        api_key_env: impl Into<String>,
    ) -> Self {
        Self {
            model: model.into(),
            base_url: base_url.into(),
            max_tokens,
            api_key_env: api_key_env.into(),
            pricing: None,
            default_max_turns: 100,
            request_timeout: Duration::from_secs(600),
            commands: CommandAccess::default(),
            readable: Vec::new(),
            command_timeout: Duration::from_secs(600),
            max_tool_output: 64 * 1024,
            retry: RetryPolicy::default(),
            extra_body: Map::new(),
        }
    }
}

/// A minimal agent loop over the Anthropic Messages API.
///
/// The model gets the tools `read_file`, `write_file`, `list_dir` and `finish`, and
/// `run_command` if [`ApiConfig::commands`] allows it. The file tools cannot leave the
/// workspace, except to read the directories in [`ApiConfig::readable`]; see [`CommandAccess`] for
/// commands. The API key is masked in tool results.
///
/// With `finish`, the model can say that it was blocked, which makes the run fail. Not so if the
/// brief is for a ticket: then the agent reports in the way that the brief describes, and `finish`
/// only takes its last message.
#[derive(Debug, Clone)]
pub struct ApiHarness {
    config: ApiConfig,
    client: reqwest::Client,
    url: reqwest::Url,
    env: BTreeMap<String, String>,
}

impl ApiHarness {
    /// Checks the configuration. The API key is not looked at before a run.
    pub fn new(config: ApiConfig) -> Result<Self, HarnessError> {
        let url = format!("{}/v1/messages", config.base_url.trim_end_matches('/'));
        let url = reqwest::Url::parse(&url)
            .map_err(|error| HarnessError::Config(format!("base URL: {error}")))?;
        if let Some(field) = RESERVED
            .iter()
            .find(|field| config.extra_body.contains_key(**field))
        {
            return Err(HarnessError::Config(format!(
                "extra_body must not contain {field:?}"
            )));
        }
        let mut builder = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .connect_timeout(CONNECT_TIMEOUT)
            // A redirect would carry the key to another host.
            .redirect(reqwest::redirect::Policy::none());
        if matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|error| HarnessError::Config(format!("HTTP client: {error}")))?;
        Ok(Self {
            config,
            client,
            url,
            env: BTreeMap::new(),
        })
    }

    /// Sets an environment variable for the commands that the model runs, whatever its name.
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    fn key(&self) -> Result<String, HarnessError> {
        std::env::var(&self.config.api_key_env)
            .ok()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| HarnessError::MissingCredential {
                var: self.config.api_key_env.clone(),
            })
    }

    /// Runs the loop and returns the terminal event. Sets `worked` while the model may be
    /// working on a request and for good once it has answered one.
    async fn work(
        &self,
        brief: &Brief,
        key: &str,
        toolbox: &Toolbox,
        emitter: &Emitter,
        worked: &AtomicBool,
    ) -> HarnessEvent {
        let secrets = Secrets::new(key);
        let max_turns = brief
            .limits
            .max_turns
            .unwrap_or(self.config.default_max_turns);
        let tools = toolbox.definitions(brief.work);
        let mut spent = 0.0;
        // Only ever appended to: thinking blocks are valid only after an unchanged history.
        let mut messages = vec![json!({"role": "user", "content": brief.render_prompt()})];

        for turn in 1..=max_turns {
            let reply = match self.request(&messages, &tools, key, emitter, worked).await {
                Ok(reply) => reply,
                Err(end) => return end,
            };
            let usage = reply.usage.unwrap_or_default();
            let cost = self.config.pricing.map(|pricing| usage.cost(pricing));
            spent += cost.unwrap_or(0.0);
            emitter
                .emit(HarnessEvent::Usage {
                    input_tokens: usage.input(),
                    output_tokens: usage.output_tokens.unwrap_or(0),
                    cost_usd: cost,
                    billing_path: BillingPath::Api,
                })
                .await;

            // Before it is shortened, as a part of the key would not be recognised.
            let text = secrets.mask(&reply.text());
            if !text.is_empty() {
                emitter
                    .emit(HarnessEvent::progress(clip(&text, 4000)))
                    .await;
            }
            // The API rejects empty text blocks in a request.
            let mut content = reply.content;
            content.retain(|block| block["type"] != "text" || block["text"] != "");

            let calls = match reply.stop_reason.as_deref() {
                Some("tool_use") => tool_calls(&content),
                Some("pause_turn") => Vec::new(),
                Some("end_turn" | "stop_sequence") => {
                    return HarnessEvent::Done { summary: text };
                }
                Some("refusal") => {
                    return HarnessEvent::Refused {
                        reason: refusal_reason(reply.stop_details.as_ref()),
                    };
                }
                // The content may be cut off, so none of its tool calls is run.
                other => {
                    return HarnessEvent::failed(format!(
                        "the model stopped early: {}",
                        clip(other.unwrap_or("no stop reason"), 200)
                    ));
                }
            };

            // With no request left to use the results, only a finishing turn is worth
            // executing.
            if !calls.iter().any(|call| call.name == tools::FINISH) {
                if turn == max_turns {
                    break;
                }
                if brief
                    .limits
                    .max_budget_usd
                    .is_some_and(|budget| spent >= budget)
                {
                    return HarnessEvent::failed("budget exhausted");
                }
            }

            let mut results = Vec::new();
            let mut finish = None;
            for call in &calls {
                emitter
                    .emit(HarnessEvent::progress(format!(
                        "tool: {}",
                        clip(&secrets.mask(&call.name), 100)
                    )))
                    .await;
                let outcome = if call.name == tools::FINISH {
                    tools::finish(&call.input, brief.work).map(|event| {
                        finish = Some(event);
                        "ok".to_owned()
                    })
                } else {
                    toolbox.call(&call.name, &call.input).await
                };
                let (content, is_error) = match outcome {
                    Ok(content) => (content, false),
                    Err(error) => (error, true),
                };
                results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call.id,
                    "content": content,
                    "is_error": is_error,
                }));
            }
            if let Some(event) = finish {
                return event;
            }
            messages.push(json!({"role": "assistant", "content": content}));
            // All results go into one message. After pause_turn there are none, and the
            // API resumes from the assistant message.
            if !results.is_empty() {
                messages.push(json!({"role": "user", "content": results}));
            }
        }
        HarnessEvent::failed(format!("turn limit of {max_turns} reached"))
    }

    /// Sends one request, with retries. An error is the terminal event of the run.
    async fn request(
        &self,
        messages: &[Value],
        tools: &Value,
        key: &str,
        emitter: &Emitter,
        worked: &AtomicBool,
    ) -> Result<Reply, HarnessEvent> {
        let config = &self.config;
        let before = worked.load(Ordering::Relaxed);
        let mut body = Map::new();
        // Each turn resends the whole history, so caching it pays off from turn two.
        body.insert("cache_control".into(), json!({"type": "ephemeral"}));
        body.extend(config.extra_body.clone());
        body.insert("model".into(), json!(config.model));
        body.insert("max_tokens".into(), json!(config.max_tokens));
        body.insert("system".into(), json!(SYSTEM_PROMPT));
        body.insert("tools".into(), tools.clone());
        body.insert("messages".into(), json!(messages));

        let mut retries = 0;
        loop {
            let mut header = HeaderValue::from_str(key).map_err(|_| {
                HarnessEvent::failed(format!(
                    "the value of {} is not a valid header value",
                    config.api_key_env
                ))
            })?;
            header.set_sensitive(true);
            worked.store(true, Ordering::Relaxed);
            let sent = self
                .client
                .post(self.url.clone())
                .header("x-api-key", header)
                .header("anthropic-version", API_VERSION)
                .json(&body)
                .send()
                .await;
            // An answer that was not awaited to the end may have been paid for.
            let unanswered = match &sent {
                Ok(response) => !response.status().is_success(),
                Err(error) => error.is_connect() || !error.is_timeout(),
            };
            if unanswered {
                worked.store(before, Ordering::Relaxed);
            }
            let (reason, wait, limit) = match sent {
                Ok(response) if response.status().is_success() => {
                    return response.json().await.map_err(|error| {
                        HarnessEvent::failed(format!(
                            "cannot read the API response: {}",
                            error.without_url()
                        ))
                    });
                }
                Ok(response) => {
                    let status = response.status().as_u16();
                    let wait = response.headers().get(RETRY_AFTER).and_then(retry_after);
                    let error: ErrorBody = response.json().await.unwrap_or_default();
                    let error = error.error;
                    // The key should never be echoed, but this text leaves the process.
                    let message = Secrets::new(key).scrub(&error.message);
                    let reason = format!("HTTP {status} {}: {}", error.kind, clip(&message, 1000));
                    let spend_cap = error.details.and_then(|details| details.error_code)
                        == Some("enforced_spend_limit_reached".into());
                    match status {
                        // Waiting does not help here.
                        402 => return Err(limit_hit(None, LimitKind::Billing)),
                        429 if spend_cap => return Err(limit_hit(wait, LimitKind::Billing)),
                        429 => (reason, wait, Some(LimitKind::RateLimit)),
                        529 => (reason, wait, Some(LimitKind::Overloaded)),
                        500 | 502..=504 => (reason, wait, None),
                        _ => return Err(HarnessEvent::failed(reason)),
                    }
                }
                // Nothing was sent yet. Repeating what fails later may cost tokens twice.
                Err(error) if error.is_connect() => (
                    format!("cannot connect: {}", error.without_url()),
                    None,
                    None,
                ),
                Err(error) => {
                    return Err(HarnessEvent::failed(format!(
                        "request failed: {}",
                        error.without_url()
                    )));
                }
            };

            let policy = config.retry;
            if retries >= policy.max_retries || wait.is_some_and(|wait| wait > policy.max_delay) {
                return Err(match limit {
                    Some(kind) => limit_hit(wait, kind),
                    None => HarnessEvent::failed(reason),
                });
            }
            let delay = wait.unwrap_or_else(|| {
                policy
                    .base_delay
                    .saturating_mul(2_u32.saturating_pow(retries))
                    .min(policy.max_delay)
            });
            retries += 1;
            emitter
                .emit(HarnessEvent::progress(format!(
                    "{reason}; retry {retries} of {} in {delay:?}",
                    policy.max_retries
                )))
                .await;
            tokio::time::sleep(delay).await;
        }
    }
}

#[async_trait]
impl Harness for ApiHarness {
    fn caps(&self) -> Caps {
        Caps {
            mode: Mode::Api,
            provider: "anthropic".into(),
            model: Some(self.config.model.clone()),
            billing_path: BillingPath::Api,
            runs_programs: self.config.commands != CommandAccess::Disabled,
        }
    }

    async fn run(
        &self,
        brief: Brief,
        workspace: &Path,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, HarnessEvent>, HarnessError> {
        check_workspace(workspace)?;
        let key = self.key()?;
        if brief.limits.max_budget_usd.is_some() && self.config.pricing.is_none() {
            return Err(HarnessError::Config(
                "the brief sets a budget, which needs pricing in the configuration".into(),
            ));
        }
        let secrets = Secrets::new(&key);
        let mut env = self.env.clone();
        env.extend(brief.env.clone());
        let toolbox = Toolbox::open(workspace, &self.config, env, secrets.clone())?;
        let (emitter, stream) = channel(cancel, brief.limits.max_wall_clock, secrets);
        hide_own_process();
        let harness = self.clone();
        tokio::spawn(async move {
            let worked = AtomicBool::new(false);
            let mut last = tokio::select! {
                biased;
                stop = emitter.stopped() => stop.event(),
                // Dropping this future kills a running command.
                last = harness.work(&brief, &key, &toolbox, &emitter, &worked) => last,
            };
            if !worked.load(Ordering::Relaxed) {
                last = last.without_work();
            }
            toolbox.settle().await;
            emitter.emit(last).await;
        });
        Ok(stream)
    }
}

fn limit_hit(wait: Option<Duration>, kind: LimitKind) -> HarnessEvent {
    HarnessEvent::LimitHit {
        resets_at: wait
            .and_then(|wait| chrono::TimeDelta::from_std(wait).ok())
            .and_then(|wait| Utc::now().checked_add_signed(wait)),
        kind,
    }
}

/// `retry-after` is a number of seconds or an HTTP date.
fn retry_after(value: &HeaderValue) -> Option<Duration> {
    let value = value.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return Duration::try_from_secs_f64(seconds).ok();
    }
    let at = DateTime::parse_from_rfc2822(value).ok()?;
    Some((at.to_utc() - Utc::now()).to_std().unwrap_or_default())
}

fn refusal_reason(details: Option<&Value>) -> String {
    let field = |name| details?.get(name)?.as_str();
    match (field("category"), field("explanation")) {
        (Some(category), Some(explanation)) => format!("{category}: {explanation}"),
        (Some(one), None) | (None, Some(one)) => one.to_owned(),
        (None, None) => "the model declined the request".to_owned(),
    }
}

struct ToolCall {
    id: String,
    name: String,
    input: Value,
}

fn tool_calls(content: &[Value]) -> Vec<ToolCall> {
    let text = |block: &Value, key| block[key].as_str().unwrap_or_default().to_owned();
    content
        .iter()
        .filter(|block| block["type"] == "tool_use")
        .map(|block| ToolCall {
            id: text(block, "id"),
            name: text(block, "name"),
            input: block["input"].clone(),
        })
        .collect()
}

/// The parts of a Messages API response the loop needs. Content stays raw because it has
/// to be sent back unchanged.
#[derive(Debug, Deserialize)]
struct Reply {
    content: Vec<Value>,
    stop_reason: Option<String>,
    stop_details: Option<Value>,
    usage: Option<ApiUsage>,
}

impl Reply {
    fn text(&self) -> String {
        self.content
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<String>()
            .trim()
            .to_owned()
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct ApiUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}

impl ApiUsage {
    fn input(self) -> u64 {
        [
            self.input_tokens,
            self.cache_creation_input_tokens,
            self.cache_read_input_tokens,
        ]
        .into_iter()
        .flatten()
        .fold(0, u64::saturating_add)
    }

    fn cost(self, pricing: Pricing) -> f64 {
        // Token counts are far below the range where f64 loses integers.
        let part = |tokens: Option<u64>, price: f64| tokens.unwrap_or(0) as f64 * price / 1e6;
        part(self.input_tokens, pricing.input)
            + part(self.output_tokens, pricing.output)
            + part(self.cache_creation_input_tokens, pricing.cache_write)
            + part(self.cache_read_input_tokens, pricing.cache_read)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ErrorBody {
    error: ApiError,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ApiError {
    #[serde(rename = "type")]
    kind: String,
    message: String,
    details: Option<ErrorDetails>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ErrorDetails {
    error_code: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_forms() {
        let parse = |text| retry_after(&HeaderValue::from_static(text));
        assert_eq!(parse("7"), Some(Duration::from_secs(7)));
        assert_eq!(parse("0.5"), Some(Duration::from_millis(500)));
        assert_eq!(parse("Wed, 21 Oct 2015 07:28:00 GMT"), Some(Duration::ZERO));
        assert!(parse("Fri, 01 Jan 2100 00:00:00 GMT") > Some(Duration::from_secs(1_000_000)));
        assert_eq!(parse("-1"), None);
        assert_eq!(parse("NaN"), None);
        assert_eq!(parse("soon"), None);
    }

    #[test]
    fn cost_covers_cache_traffic() {
        let usage = ApiUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            cache_creation_input_tokens: Some(1_000_000),
            cache_read_input_tokens: Some(1_000_000),
        };
        let pricing = Pricing {
            input: 1.0,
            output: 2.0,
            cache_write: 4.0,
            cache_read: 8.0,
        };
        assert_eq!(usage.cost(pricing), 15.0);
        assert_eq!(usage.input(), 3_000_000);
    }

    #[test]
    fn reserved_fields_are_rejected() {
        let mut config = ApiConfig::new("m", "http://localhost", 10, "K");
        config
            .extra_body
            .insert("fallbacks".into(), json!("default"));
        assert!(matches!(
            ApiHarness::new(config),
            Err(HarnessError::Config(_))
        ));
        let config = ApiConfig::new("m", "not a url", 10, "K");
        assert!(ApiHarness::new(config).is_err());
    }
}
