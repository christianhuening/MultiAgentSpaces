//! A tuple space on the other side of an HTTP connection.
//!
//! [`Client`] implements [`mas_core::Space`] against a `mas-server`, so code written
//! against the trait runs over the network unchanged. The wire format is documented in
//! `mas-server`.
//!
//! ```no_run
//! # async fn example() -> mas_core::Result<()> {
//! use std::time::Duration;
//! use mas_core::{OutOpts, Space, Template, Tuple};
//!
//! let space = mas_client::Client::new("https://space.example", "the-token")?;
//! space.out(Tuple::new("dev", "task"), OutOpts::new()).await?;
//! // Works although the server ends each single request after 30 seconds.
//! let task = space
//!     .claim(&Template::new("dev", "task"), Duration::from_secs(60), Duration::from_secs(300))
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Blocking operations
//!
//! The server caps how long one request may wait, so the client asks again until the
//! caller's timeout has passed. Each request queues anew: first come, first served
//! holds among the requests waiting at the server, not over the whole of a long wait.
//! Dropping the future closes the connection, upon which the server withdraws the
//! operation; if it had already taken effect, it stays in effect.
//!
//! # When the connection fails
//!
//! A request that failed without an answer, or that found the space unavailable, is
//! repeated with exponential backoff, at most [`ClientConfig::retries`] times in a row;
//! after that the call fails with [`SpaceError::Unavailable`]. Time is limited as well.
//! Repetitions included, an answer has to begin at the latest
//!
//! - [`ClientConfig::grace`] after the caller's timeout, for a blocking operation,
//! - [`ClientConfig::grace`] after the start of any other.
//!
//! An answer that has begun may take longer, since it can be large, but fails if nothing
//! of it arrives for the grace period. Two kinds of calls are limited from start to end:
//! `renew` to the lease time asked for if that is shorter than the grace period, so that
//! a worker learns in time that it may be losing its lease, and transfers of blobs to
//! [`ClientConfig::blob_timeout`].
//!
//! What makes a repetition safe depends on the operation:
//!
//! - `rd`, `scan`, `events`, [`Client::info`], [`Client::log`], [`Client::get_blob`]
//!   change nothing.
//! - `out` and `step` carry an idempotency key, the caller's or else a random one made
//!   once per call and reused by all its repetitions. If the first request did take
//!   effect, the repetition returns that commit. A step without ops and without `take`
//!   or `consume` guards changes nothing and gets no key.
//! - `renew` sets the lease to run from now; doing so twice is harmless. So is
//!   [`Client::put_blob`], which is content-addressed.
//! - `release` and `fail` are repeated only if no connection was made. Otherwise the
//!   call fails with `Unavailable`: the lease may or may not have been given back. A
//!   repetition could not tell, since it fails with `LeaseLost` in the first case. It
//!   can do no harm either: a fence is good for one of them, so an attempt is never
//!   counted twice.
//! - **`claim` is repeated but is not idempotent.** If the answer to a successful claim
//!   is lost, nobody knows the fence of that lease and nobody can renew, end or
//!   consume under it. The tuple stays leased until the lease expires, which counts as
//!   an attempt (and dead-letters the tuple if it was the last one). The repetition
//!   claims a different tuple or waits. Keep lease times short and renew.
//!
//! Dropping the future of a `claim`, for example in `tokio::select!` or on a timeout of
//! one's own, can cost a lease in the same way: the server gives a claim back if it sees
//! the claimer leave before it has answered, but an answer already on its way is lost.
//! Prefer the `timeout` argument to cancelling.
//!
//! `None` from a `step` means that no request known to the client committed. If a
//! connection broke during the wait, a request delayed in the network could in theory
//! still arrive and commit afterwards. A caller to whom that matters passes its own
//! idempotency key and repeats the step with it.

mod transport;
mod wire;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use mas_core::{
    Claimed, Commit, EventBatch, Guard, Lease, LogRecord, OutOpts, OutResult, Result, Snapshot,
    Space, SpaceError, Step, Stored, Template, Tuple,
};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use reqwest::{Method, Url};
use sha2::{Digest, Sha256};

use transport::{decode, within, Call, Failure, Repeat, Retries, Wait};
pub use wire::Info;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How a [`Client`] waits and repeats. The defaults suit a server on the internet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    /// Longest wait asked of the server in one request.
    pub max_poll: Duration,
    /// How long a call may take beyond the caller's timeout until its answer begins,
    /// and how long an answer may stall, before the server counts as unavailable. See
    /// the crate documentation.
    pub grace: Duration,
    /// Time limit for storing or fetching a blob, repetitions included.
    pub blob_timeout: Duration,
    /// Repetitions of a failing request before the call fails.
    pub retries: u32,
    /// Pause before the first repetition; doubles with each further one.
    pub backoff_base: Duration,
    /// Longest pause between repetitions.
    pub backoff_max: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            max_poll: Duration::from_secs(30),
            grace: Duration::from_secs(15),
            blob_timeout: Duration::from_secs(300),
            retries: 6,
            backoff_base: Duration::from_millis(100),
            backoff_max: Duration::from_secs(2),
        }
    }
}

/// A space reached over HTTP, as the principal the token belongs to. Cheap to clone.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// Without a trailing slash.
    base: Arc<str>,
    config: ClientConfig,
}

/// Shows neither the token nor anything derived from it.
impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client authenticating with a bearer token. Does not connect yet. The base URL
    /// is that of the server, possibly with a path in front of `/v1`.
    pub fn new(base_url: &str, token: &str) -> Result<Client> {
        Self::build(base_url, AUTHORIZATION, &format!("Bearer {token}"), "token")
    }

    /// **For tests only.** A client without a token that merely states who it is, which
    /// a server accepts only if its kernel runs in open mode.
    pub fn open_mode(base_url: &str, principal: &str) -> Result<Client> {
        let name = HeaderName::from_static("x-mas-principal");
        Self::build(base_url, name, principal, "principal")
    }

    fn build(base_url: &str, name: HeaderName, value: &str, what: &str) -> Result<Client> {
        // Neither message repeats its input: a URL can carry a password.
        let url = Url::parse(base_url)
            .map_err(|e| SpaceError::invalid(format!("the server's URL is malformed: {e}")))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(SpaceError::invalid(
                "the server's URL must be http or https, without credentials, query or fragment",
            ));
        }
        let mut value = HeaderValue::from_str(value).map_err(|_| {
            SpaceError::invalid(format!("the {what} has characters not allowed in a header"))
        })?;
        value.set_sensitive(true);
        let mut builder = reqwest::Client::builder()
            .default_headers(HeaderMap::from_iter([(name, value)]))
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        let host = url.host_str().unwrap_or_default();
        if matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            // A proxy from the environment cannot reach this machine's loopback, and
            // would be shown the token.
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|e| {
            SpaceError::internal(format!("cannot set up HTTP: {}", e.without_url()))
        })?;
        Ok(Client {
            http,
            base: url.as_str().trim_end_matches('/').into(),
            config: ClientConfig::default(),
        })
    }

    /// Replaces the settings for waiting and repeating.
    pub fn with_config(mut self, config: ClientConfig) -> Client {
        self.config = config;
        self
    }

    /// Which space this is, its revision and who the caller is to it.
    pub async fn info(&self) -> Result<Info> {
        self.get("/v1/info".into()).await
    }

    /// Raw log records after `from_rev`, at most `max`. Only for principals with the
    /// role `admin`; others are denied.
    pub async fn log(&self, from_rev: u64, max: usize) -> Result<Vec<LogRecord>> {
        self.get(format!("/v1/log?from={from_rev}&max={max}")).await
    }

    /// Stores bytes and returns their digest, `sha256:<hex>`.
    pub async fn put_blob(&self, data: impl Into<Bytes>) -> Result<String> {
        let data = data.into();
        let digest = digest_of(&data);
        let call = Call {
            method: Method::PUT,
            path: "/v1/blobs".into(),
            body: data,
            timeout: self.config.blob_timeout,
        };
        let answer = within(call.timeout, self.repeat(&call, Repeat::Always)).await?;
        let stored: wire::BlobRef = decode(&answer)?;
        if stored.digest != digest {
            return Err(SpaceError::internal(format!(
                "the server stored {digest} as {}",
                stored.digest
            )));
        }
        Ok(digest)
    }

    /// Fetches the bytes with this digest; `None` if the server does not have them. The
    /// content is checked against the digest, so the server need not be trusted.
    pub async fn get_blob(&self, digest: &str) -> Result<Option<Bytes>> {
        let hex = digest.strip_prefix("sha256:").unwrap_or_default();
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(SpaceError::invalid(
                "a blob digest is sha256: and 64 lowercase hexadecimal digits",
            ));
        }
        let call = Call {
            method: Method::GET,
            path: format!("/v1/blobs/{digest}"),
            body: Bytes::new(),
            timeout: self.config.blob_timeout,
        };
        let fetch = async {
            let mut retries = Retries::new(&self.config, call.timeout);
            loop {
                match self.send(&call, &retries).await {
                    Ok(data) => return Ok(Some(data)),
                    Err(Failure::BlobNotFound) => return Ok(None),
                    Err(failure) => retries.pause(failure, Repeat::Always).await?,
                }
            }
        };
        let Some(data) = within(call.timeout, fetch).await? else {
            return Ok(None);
        };
        if digest_of(&data) != digest {
            return Err(SpaceError::internal(format!(
                "the server returned other content for {digest}"
            )));
        }
        Ok(Some(data))
    }
}

fn digest_of(data: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(data)))
}

/// An idempotency key for one logical call.
fn fresh_key() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| SpaceError::internal(format!("no randomness available: {e}")))?;
    Ok(format!("mas-client:{}", hex::encode(bytes)))
}

/// Whether committing this step twice would differ from committing it once.
fn has_effect(step: &Step) -> bool {
    let consumes = |g: &Guard| matches!(g, Guard::Take(_) | Guard::Consume { .. });
    !step.ops.is_empty() || step.guards.iter().any(consumes)
}

/// See the crate documentation for how each operation behaves when the connection fails.
#[async_trait]
impl Space for Client {
    async fn out(&self, tuple: Tuple, mut opts: OutOpts) -> Result<OutResult> {
        if opts.idem.is_none() {
            opts.idem = Some(fresh_key()?);
        }
        let body = wire::Out { tuple, opts };
        self.post("out", &body, Repeat::Always).await
    }

    async fn rd(&self, template: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.poll("rd", timeout, |timeout_ms| wire::Rd {
            template,
            timeout_ms,
        })
        .await
    }

    async fn scan(&self, template: &Template, limit: usize) -> Result<Snapshot> {
        let body = wire::Scan { template, limit };
        self.post("scan", &body, Repeat::Always).await
    }

    async fn events(
        &self,
        template: &Template,
        from_rev: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        let mut wait = Wait::new(timeout, &self.config);
        let mut from_rev = from_rev;
        loop {
            let ask = wait.next();
            let body = wire::Events {
                template,
                from_rev,
                max,
                timeout_ms: wire::millis(ask),
            };
            let answer = self
                .poll_once::<EventBatch>("events", ask, &body, &wait.retries)
                .await;
            if let Some(batch) = wait.answer(answer).await? {
                if !batch.events.is_empty() || wait.is_over() {
                    return Ok(batch);
                }
                from_rev = batch.next_rev;
            }
        }
    }

    async fn claim(
        &self,
        template: &Template,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<Option<Claimed>> {
        self.poll("claim", timeout, |timeout_ms| wire::Claim {
            template,
            ttl_ms: wire::millis(ttl),
            timeout_ms,
        })
        .await
    }

    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        let body = wire::Renew {
            id,
            fence,
            ttl_ms: wire::millis(ttl),
        };
        let renewal = self.post("renew", &body, Repeat::Always);
        if ttl.is_zero() {
            // The kernel's default, which is not known here.
            return renewal.await;
        }
        within(ttl, renewal).await
    }

    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        let body = wire::Release { id, fence, reason };
        self.post("release", &body, Repeat::IfNotSent).await
    }

    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        let body = wire::Release { id, fence, reason };
        self.post("fail", &body, Repeat::IfNotSent).await
    }

    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        let mut step = step.clone();
        if step.idem.is_none() && has_effect(&step) {
            step.idem = Some(fresh_key()?);
        }
        self.poll("step", timeout, |timeout_ms| wire::StepIn {
            step: &step,
            timeout_ms,
        })
        .await
    }
}
