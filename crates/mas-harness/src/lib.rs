//! Harnesses: the one place where a model or an external coding agent is driven.
//!
//! A [`Harness`] takes a [`Brief`] and a workspace directory, lets an agent edit files
//! in that directory and reports what happens as a stream of [`HarnessEvent`]s. It never
//! talks to the space; the worker turns the changed workspace into a patch.
//!
//! Three implementations are provided:
//!
//! - [`MockHarness`] runs a configured command or an in-process closure.
//! - [`CliHarness`] spawns the owner's own, unmodified agent CLI in headless mode, either
//!   on the owner's subscription ("seat") or on an API key, and pins which one pays.
//! - [`ApiHarness`] is a minimal tool loop over the Anthropic Messages API.
//!
//! # Stream contract
//!
//! Every stream ends with exactly one terminal event ([`HarnessEvent::is_terminal`]):
//! `Done`, `Failed`, `Unavailable`, `Refused` or `LimitHit`. `Usage` events are increments:
//! add them up for the total. Cancelling the token or dropping the stream ends the run.
//!
//! `Unavailable` tells a run that never got as far as the model from one that `Failed`. Who
//! counts attempts at a task must not count it, or an outage of the provider or an expired
//! login uses up the task. In doubt it is `Failed`, so that a run that costs something is
//! always counted: an [`ApiHarness`] says `Unavailable` as long as no request has been
//! answered, except for a request that was sent and not answered in time; a [`CliHarness`]
//! as long as its [`EventMapper::model_worked`] denies it.
//!
//! When the terminal event arrives, the harness no longer changes files and the processes
//! of the run have been killed: the process group, and on Linux also descendants that left
//! it, for example with `setsid`. Not found are descendants that cleared their environment
//! or changed their user and, on other systems, any that left the group. If an agent may
//! do that on purpose, run it in a container and end that. A [`CliHarness`] or
//! [`MockHarness`] child gets SIGTERM and two seconds first; a command of an
//! [`ApiHarness`] is killed at once. After dropping a stream, the same happens shortly
//! afterwards, without a signal to the caller.
//!
//! # Credentials
//!
//! In the text of all events, the API key of the run and anything that looks like an
//! `sk-…` key are masked. This is a safety net against accidents. It cannot recognise a
//! key that an agent has encoded, nor other kinds of secrets, and it does not cover the
//! files an agent writes. On Linux, running an [`ApiHarness`] or [`CliHarness`] also makes
//! the current process non-dumpable, so that agents cannot read its environment through
//! `/proc`; this has no effect against root, and it disables core dumps.
//!
//! # Isolation
//!
//! This crate does not sandbox. Commands run by an agent have the rights of the current
//! user, including network access; run workers in a container where that matters, or give
//! [`ApiHarness`] a confining wrapper ([`CommandAccess::Wrapped`]).

mod api;
mod brief;
mod cli;
mod error;
mod event;
#[cfg(unix)]
mod guard;
mod mock;
mod process;
mod redact;
mod run_mark;
mod stream;

use std::path::Path;

use async_trait::async_trait;
pub use futures_util::stream::BoxStream;
pub use tokio_util::sync::CancellationToken;

pub use api::{ApiConfig, ApiHarness, CommandAccess, Pricing, RetryPolicy, WORKSPACE_PLACEHOLDER};
pub use brief::{Brief, ContextDoc, Limits, Work};
pub use cli::{
    ClaudeMapper, CliBilling, CliHarness, CommandTemplate, EventMapper, ExitInfo, MapperFactory,
    PlainTextMapper, PROMPT_PLACEHOLDER,
};
pub use error::HarnessError;
pub use event::{BillingPath, Caps, HarnessEvent, LimitKind, Mode};
pub use mock::MockHarness;
pub use process::exit_status;

/// Something that can work on a [`Brief`] inside a workspace directory.
#[async_trait]
pub trait Harness: Send + Sync {
    /// What this harness is and who pays for it.
    fn caps(&self) -> Caps;

    /// Starts a run. An `Err` means nothing was started; everything that goes wrong later
    /// is reported by the terminal event of the stream (see the crate documentation).
    ///
    /// Must be called from within a Tokio runtime.
    async fn run(
        &self,
        brief: Brief,
        workspace: &Path,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, HarnessEvent>, HarnessError>;
}
