//! Request and answer bodies that are not themselves types of `mas-core`.

use std::time::Duration;

use mas_core::{OutOpts, Principal, Step, Template, Tuple};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub struct Out {
    pub tuple: Tuple,
    pub opts: OutOpts,
}

#[derive(Serialize)]
pub struct Rd<'a> {
    pub template: &'a Template,
    pub timeout_ms: u64,
}

#[derive(Serialize)]
pub struct Scan<'a> {
    pub template: &'a Template,
    pub limit: usize,
}

#[derive(Serialize)]
pub struct Events<'a> {
    pub template: &'a Template,
    pub from_rev: u64,
    pub max: usize,
    pub timeout_ms: u64,
}

#[derive(Serialize)]
pub struct Claim<'a> {
    pub template: &'a Template,
    pub ttl_ms: u64,
    pub timeout_ms: u64,
}

#[derive(Serialize)]
pub struct Renew {
    pub id: u64,
    pub fence: u64,
    pub ttl_ms: u64,
}

/// Body of `release` and of `fail`.
#[derive(Serialize)]
pub struct Release<'a> {
    pub id: u64,
    pub fence: u64,
    pub reason: &'a str,
}

#[derive(Serialize)]
pub struct StepIn<'a> {
    pub step: &'a Step,
    pub timeout_ms: u64,
}

#[derive(Deserialize)]
pub struct BlobRef {
    pub digest: String,
}

/// What a server says about itself and the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    /// Identifies the space.
    pub space_id: String,
    /// The revision of the last commit.
    pub rev: u64,
    /// The caller as the kernel sees it.
    pub principal: Principal,
}

/// Whole milliseconds, rounded up: zero has a meaning of its own.
pub fn millis(d: Duration) -> u64 {
    let ms = d.as_nanos().div_ceil(1_000_000);
    u64::try_from(ms).unwrap_or(u64::MAX)
}
