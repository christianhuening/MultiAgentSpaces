use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// How a harness reaches a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Pay-per-token with an API key.
    Api,
    /// The owner's logged-in subscription.
    Seat,
    /// No model.
    Mock,
}

/// Who pays for the tokens of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingPath {
    /// The owner's subscription.
    Subscription,
    /// The owner's API key.
    Api,
    /// Nobody: synthetic usage from [`crate::MockHarness`].
    Mock,
}

impl BillingPath {
    /// The value recorded in tuples: `subscription`, `api` or `mock`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::Api => "api",
            Self::Mock => "mock",
        }
    }
}

impl std::fmt::Display for BillingPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a harness is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    /// How it reaches a model.
    pub mode: Mode,
    /// Provider name, e.g. `anthropic`.
    pub provider: String,
    /// Configured model, or `None` if the CLI's own default applies.
    pub model: Option<String>,
    /// Who pays.
    pub billing_path: BillingPath,
    /// Whether the agent can run programs, such as the tests of what it works on.
    pub runs_programs: bool,
}

/// Which kind of limit stopped a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    /// A subscription usage window is used up.
    UsageLimit,
    /// Too many requests or tokens per unit of time.
    RateLimit,
    /// The provider is at capacity.
    Overloaded,
    /// A spend cap was reached, or payment or credits are needed.
    Billing,
}

/// What happens during a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    /// Human-readable progress. Untrusted text.
    Progress {
        /// The text.
        text: String,
    },
    /// Tokens used since the previous `Usage` event.
    Usage {
        /// All input tokens, including those read from or written to a prompt cache.
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
        /// Cost if known. On a subscription this is the CLI's list-price estimate, not a
        /// charge.
        cost_usd: Option<f64>,
        /// Who pays.
        billing_path: BillingPath,
    },
    /// Terminal: a limit of the account or provider stopped the run.
    LimitHit {
        /// When it makes sense to try again, if known.
        resets_at: Option<DateTime<Utc>>,
        /// Which limit.
        kind: LimitKind,
    },
    /// Terminal: the model declined the task.
    Refused {
        /// The reason, as far as given.
        reason: String,
    },
    /// Terminal: the agent finished.
    Done {
        /// The agent's own summary. A claim, not evidence.
        summary: String,
    },
    /// Terminal: the run failed, was cancelled, or hit a limit of the [`crate::Brief`]
    /// after the model had, or may have, worked on it.
    Failed {
        /// What went wrong.
        error: String,
    },
    /// Terminal: the run ended before the model did anything, so it cost nothing and says
    /// nothing about the task: the provider is out of reach, the credentials were turned
    /// down, the CLI does not start.
    Unavailable {
        /// What went wrong.
        error: String,
    },
}

impl HarnessEvent {
    /// Whether this event ends the stream.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Progress { .. } | Self::Usage { .. })
    }

    pub(crate) fn progress(text: impl Into<String>) -> Self {
        Self::Progress { text: text.into() }
    }

    pub(crate) fn failed(error: impl Into<String>) -> Self {
        Self::Failed {
            error: error.into(),
        }
    }

    /// The same event at the end of a run in which the model did nothing.
    pub(crate) fn without_work(self) -> Self {
        match self {
            Self::Failed { error } => Self::Unavailable { error },
            other => other,
        }
    }
}
