//! Sending requests, telling failures apart and repeating.

use std::future::Future;
use std::time::{Duration, Instant};

use bytes::Bytes;
use mas_core::{Result, SpaceError};
use reqwest::header::CONTENT_TYPE;
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{Client, ClientConfig};

/// One request, ready to be sent any number of times.
pub struct Call {
    pub method: Method,
    /// With the query, if any.
    pub path: String,
    pub body: Bytes,
    /// How long it may take to send the request and for the answer to begin.
    pub timeout: Duration,
}

/// Why a request got no usable answer.
pub enum Failure {
    /// The server's verdict; asking again will not change it.
    Final(SpaceError),
    /// The server has no such blob.
    BlobNotFound,
    /// No connection was made, so nothing can have happened.
    NotSent(SpaceError),
    /// The request may or may not have taken effect.
    Unknown(SpaceError),
}

/// After which failures a request may be sent again.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    Always,
    IfNotSent,
}

/// Bounds the repetitions of one call, by number and by time, and pauses between them.
pub struct Retries {
    /// By when an answer must have begun; `None` is beyond the reach of the clock.
    deadline: Option<Instant>,
    /// In a row.
    failures: u32,
    max: u32,
    base: Duration,
    cap: Duration,
}

impl Retries {
    /// `limit` is the time for all requests of the call together.
    pub fn new(config: &ClientConfig, limit: Duration) -> Retries {
        Retries {
            deadline: Instant::now().checked_add(limit),
            failures: 0,
            max: config.retries,
            base: config.backoff_base,
            cap: config.backoff_max,
        }
    }

    /// How much of a timeout the deadline leaves.
    fn clip(&self, timeout: Duration) -> Duration {
        self.deadline.map_or(timeout, |d| {
            timeout.min(d.saturating_duration_since(Instant::now()))
        })
    }

    /// Returns when it is time to try again, or the error if one should not.
    pub async fn pause(&mut self, failure: Failure, repeat: Repeat) -> Result<()> {
        let error = match failure {
            Failure::Final(e) => return Err(e),
            Failure::BlobNotFound => return Err(SpaceError::invalid("no such blob")),
            Failure::Unknown(e) if repeat == Repeat::IfNotSent => return Err(e),
            Failure::NotSent(e) | Failure::Unknown(e) => e,
        };
        if self.failures >= self.max {
            return Err(error);
        }
        let factor = 1u32.checked_shl(self.failures).unwrap_or(u32::MAX);
        let pause = self.base.saturating_mul(factor).min(self.cap);
        if self.clip(pause) < pause {
            return Err(error);
        }
        self.failures += 1;
        tokio::time::sleep(pause).await;
        Ok(())
    }
}

/// Splits a caller's timeout into requests the server is willing to hold.
pub struct Wait {
    started: Instant,
    timeout: Duration,
    max_poll: Duration,
    pub retries: Retries,
}

impl Wait {
    pub fn new(timeout: Duration, config: &ClientConfig) -> Wait {
        Wait {
            started: Instant::now(),
            timeout,
            max_poll: config.max_poll,
            retries: Retries::new(config, timeout.saturating_add(config.grace)),
        }
    }

    /// How long the next request should wait.
    pub fn next(&self) -> Duration {
        self.timeout
            .saturating_sub(self.started.elapsed())
            .min(self.max_poll)
    }

    pub fn is_over(&self) -> bool {
        self.started.elapsed() >= self.timeout
    }

    /// Passes an answer on. After a failure worth repeating, pauses and returns `None`.
    pub async fn answer<T>(&mut self, answer: Result<T, Failure>) -> Result<Option<T>> {
        match answer {
            Ok(value) => {
                self.retries.failures = 0;
                Ok(Some(value))
            }
            Err(failure) => {
                self.retries.pause(failure, Repeat::Always).await?;
                Ok(None)
            }
        }
    }
}

pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    // Not `Internal`: that would promise that nothing was applied.
    serde_json::from_slice(body)
        .map_err(|e| SpaceError::unavailable(format!("cannot read the server's answer: {e}")))
}

fn encode(body: &impl Serialize) -> Result<Bytes> {
    serde_json::to_vec(body)
        .map(Bytes::from)
        .map_err(|e| SpaceError::invalid(format!("cannot be written as JSON: {e}")))
}

/// Describes an error with its causes; reqwest's own text stops at the first.
fn unavailable(e: reqwest::Error) -> SpaceError {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(cause) = source {
        text = format!("{text}: {cause}");
        source = cause.source();
    }
    SpaceError::unavailable(text)
}

/// Fails a call that is not over in time, whatever it is doing.
pub async fn within<T>(limit: Duration, call: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(limit, call)
        .await
        .unwrap_or_else(|_| Err(late(limit)))
}

fn late(limit: Duration) -> SpaceError {
    SpaceError::unavailable(format!("no complete answer within {limit:?}"))
}

/// What an answer other than success means.
fn refusal(status: StatusCode, body: &[u8]) -> Failure {
    #[derive(Deserialize)]
    struct Other {
        code: String,
        message: String,
    }
    match serde_json::from_slice::<SpaceError>(body) {
        Ok(e @ SpaceError::Unavailable { .. }) => return Failure::Unknown(e),
        Ok(e) => return Failure::Final(e),
        Err(_) => {}
    }
    let other = serde_json::from_slice::<Other>(body).ok();
    if other.as_ref().is_some_and(|o| o.code == "blob_not_found") {
        return Failure::BlobNotFound;
    }
    let text = match other {
        Some(o) => format!("the server answered {status}: {}", o.message),
        None => format!("the server answered {status}"),
    };
    if status == StatusCode::UNAUTHORIZED {
        // The hub does not know whose token it is, and neither does the client.
        let name = "(this token is not known to the server)".into();
        return Failure::Final(SpaceError::UnknownPrincipal { name });
    }
    // Not from a mas-server but from something in front of it.
    if status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
    {
        Failure::Unknown(SpaceError::unavailable(text))
    } else {
        Failure::Final(SpaceError::invalid(text))
    }
}

impl Client {
    /// Sends a request once. The answer must begin within the call's timeout and the time
    /// `retries` has left. Once it has begun it may take any time, since it can be
    /// large, as long as it does not stall for longer than the grace period.
    pub(crate) async fn send(&self, call: &Call, retries: &Retries) -> Result<Bytes, Failure> {
        let mut request = self
            .http
            .request(call.method.clone(), format!("{}{}", self.base, call.path));
        if call.method == Method::POST {
            request = request.header(CONTENT_TYPE, "application/json");
        }
        if call.method != Method::GET {
            request = request.body(call.body.clone());
        }
        let limit = retries.clip(call.timeout);
        let response = tokio::time::timeout(limit, request.send())
            .await
            .map_err(|_| Failure::Unknown(late(limit)))?;
        let mut response = response.map_err(|e| {
            if e.is_builder() {
                Failure::Final(SpaceError::invalid(e.without_url().to_string()))
            } else if e.is_connect() {
                Failure::NotSent(unavailable(e))
            } else {
                Failure::Unknown(unavailable(e))
            }
        })?;
        let status = response.status();
        let grace = self.config.grace;
        let mut body = Vec::new();
        while let Some(chunk) = tokio::time::timeout(grace, response.chunk())
            .await
            .map_err(|_| {
                let text = format!("the answer stalled for {grace:?}");
                Failure::Unknown(SpaceError::unavailable(text))
            })?
            .map_err(|e| Failure::Unknown(unavailable(e)))?
        {
            body.extend_from_slice(&chunk);
        }
        if status.is_success() {
            Ok(body.into())
        } else {
            Err(refusal(status, &body))
        }
    }

    /// Sends a request, again if need be, until the call's timeout has passed.
    pub(crate) async fn repeat(&self, call: &Call, repeat: Repeat) -> Result<Bytes> {
        let mut retries = Retries::new(&self.config, call.timeout);
        loop {
            match self.send(call, &retries).await {
                Ok(body) => return Ok(body),
                Err(failure) => retries.pause(failure, repeat).await?,
            }
        }
    }

    pub(crate) async fn get<T: DeserializeOwned>(&self, path: String) -> Result<T> {
        let call = Call {
            method: Method::GET,
            path,
            body: Bytes::new(),
            timeout: self.config.grace,
        };
        decode(&self.repeat(&call, Repeat::Always).await?)
    }

    /// An operation of the space that does not block.
    pub(crate) async fn post<T: DeserializeOwned>(
        &self,
        op: &str,
        body: &(impl Serialize + Sync),
        repeat: Repeat,
    ) -> Result<T> {
        let call = self.space_call(op, body, Duration::ZERO)?;
        decode(&self.repeat(&call, repeat).await?)
    }

    fn space_call(&self, op: &str, body: &impl Serialize, wait: Duration) -> Result<Call> {
        Ok(Call {
            method: Method::POST,
            path: format!("/v1/space/{op}"),
            body: encode(body)?,
            timeout: wait.saturating_add(self.config.grace),
        })
    }

    /// One request of a blocking operation.
    pub(crate) async fn poll_once<T: DeserializeOwned>(
        &self,
        op: &str,
        wait: Duration,
        body: &(impl Serialize + Sync),
        retries: &Retries,
    ) -> Result<T, Failure> {
        let call = self.space_call(op, body, wait).map_err(Failure::Final)?;
        let answer = self.send(&call, retries).await?;
        decode(&answer).map_err(Failure::Unknown)
    }

    /// A blocking operation answered by `null` as long as there is no result.
    /// `body` makes the request from the number of milliseconds to wait.
    pub(crate) async fn poll<T: DeserializeOwned, B: Serialize + Sync>(
        &self,
        op: &str,
        timeout: Duration,
        body: impl Fn(u64) -> B,
    ) -> Result<Option<T>> {
        let mut wait = Wait::new(timeout, &self.config);
        loop {
            let ask = wait.next();
            let body = body(crate::wire::millis(ask));
            let answer = self
                .poll_once::<Option<T>>(op, ask, &body, &wait.retries)
                .await;
            if let Some(result) = wait.answer(answer).await? {
                if result.is_some() || wait.is_over() {
                    return Ok(result);
                }
            }
        }
    }
}
