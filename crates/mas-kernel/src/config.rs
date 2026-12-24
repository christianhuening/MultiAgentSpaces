use std::collections::BTreeSet;
use std::time::Duration;

use mas_core::{Principal, Result, Rule, SpaceError};
use serde::{Deserialize, Serialize};

/// Kernel configuration. The default admits nobody: configure principals and rules, or
/// use [`Config::open`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Identifies this space. Stored on first open; opening the same database under
    /// another id is refused.
    pub space_id: String,
    pub principals: Vec<Principal>,
    /// Anything no rule permits is denied.
    pub rules: Vec<Rule>,
    /// Admit any principal name, with role `anon` unless it is configured, and permit
    /// everything. For tests and local experiments; excludes `rules`.
    pub open_mode: bool,
    /// Lease time when a claim or renewal asks for zero.
    pub default_lease_ms: u64,
    /// Longer lease requests are cut to this.
    pub max_lease_ms: u64,
    pub default_max_attempts: u32,
    /// Backoff after the first expiry; doubles with each further one.
    pub backoff_base_ms: u64,
    pub backoff_max_ms: u64,
    /// How often the kernel records that it is alive while something is timed. After a
    /// crash, leases gain at most this much.
    pub heartbeat_ms: u64,
    /// Let the kernel's thread expire leases by itself. When off, time moves only when
    /// an operation is issued or [`crate::Kernel::tick`] is called.
    pub auto_tick: bool,
    pub limits: Limits,
}

/// Limits on what a request may cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Living tuples in the space per author; unlimited if absent. Dead-lettered tuples
    /// do not count.
    pub max_tuples_per_author: Option<usize>,
    /// Size of a tuple in JSON.
    pub max_tuple_bytes: usize,
    /// Guards plus ops of a step.
    pub max_step_parts: usize,
    /// Tuples examined while looking for one way to satisfy a step.
    pub max_step_work: usize,
    /// Blocking operations a principal may have waiting at the same time. One that
    /// can be answered at once is never refused.
    pub max_waiters_per_principal: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_tuples_per_author: None,
            max_tuple_bytes: 1 << 20,
            max_step_parts: 256,
            max_step_work: 1_000_000,
            max_waiters_per_principal: 1_000,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            space_id: "default".into(),
            principals: Vec::new(),
            rules: Vec::new(),
            open_mode: false,
            default_lease_ms: 60_000,
            max_lease_ms: 24 * 60 * 60 * 1000,
            default_max_attempts: 5,
            backoff_base_ms: 1_000,
            backoff_max_ms: 5 * 60 * 1000,
            heartbeat_ms: 1_000,
            auto_tick: true,
            limits: Limits::default(),
        }
    }
}

impl Config {
    /// An open-mode configuration for tests and experiments.
    pub fn open(space_id: impl Into<String>) -> Self {
        Config {
            space_id: space_id.into(),
            open_mode: true,
            ..Config::default()
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.space_id.is_empty() {
            return Err(SpaceError::invalid("config: space_id is empty"));
        }
        if self.default_max_attempts == 0 {
            return Err(SpaceError::invalid("config: default_max_attempts is zero"));
        }
        if self.default_lease_ms == 0 || self.max_lease_ms == 0 {
            return Err(SpaceError::invalid("config: a lease time is zero"));
        }
        if self.open_mode && !self.rules.is_empty() {
            return Err(SpaceError::invalid(
                "config: open_mode permits everything, so it cannot be combined with rules",
            ));
        }
        let mut names = BTreeSet::new();
        for p in &self.principals {
            if p.name.is_empty() || !names.insert(&p.name) {
                return Err(SpaceError::invalid(format!(
                    "config: principal name \"{}\" is empty or repeated",
                    p.name
                )));
            }
        }
        if self
            .rules
            .iter()
            .any(|r| r.role.is_none() && r.principal.is_none())
        {
            return Err(SpaceError::invalid(
                "config: a rule must name a role or a principal",
            ));
        }
        Ok(())
    }

    pub(crate) fn resolve(&self, name: &str) -> Result<Principal> {
        match self.principals.iter().find(|p| p.name == name) {
            Some(p) => Ok(p.clone()),
            None if self.open_mode && !name.is_empty() => Ok(Principal::new(name, "anon")),
            None => Err(SpaceError::UnknownPrincipal { name: name.into() }),
        }
    }

    pub(crate) fn lease(&self, asked: Duration) -> Duration {
        let max = Duration::from_millis(self.max_lease_ms);
        if asked.is_zero() {
            Duration::from_millis(self.default_lease_ms).min(max)
        } else {
            asked.min(max)
        }
    }

    /// Backoff after the `attempt`-th expiry or failure (counted from 1).
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        let factor = 1u64
            .checked_shl(attempt.saturating_sub(1))
            .unwrap_or(u64::MAX);
        Duration::from_millis(
            self.backoff_base_ms
                .saturating_mul(factor)
                .min(self.backoff_max_ms),
        )
    }
}
