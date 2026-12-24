use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::header;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::Router;
use http_body_util::BodyExt;
use mas_core::{Claimed, OutOpts, Space, SpaceError, Step, Template, Tuple, Verb};
use mas_kernel::{Handle, Kernel};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{oneshot, watch};

use crate::auth::TokenTable;
use crate::error::ApiError;
use crate::{BlobDir, Limits, ServerError, TokenEntry};

/// How much of a refused body is read and thrown away, and for how long. A client in
/// the middle of sending would otherwise see a broken connection instead of the answer.
const DRAIN_BYTES: usize = 16 << 20;
const DRAIN_TIME: Duration = Duration::from_secs(5);

/// What the front end needs besides the kernel. Cheap to clone.
#[derive(Clone)]
pub struct ServerState(Arc<Shared>);

struct Shared {
    blobs: BlobDir,
    tokens: TokenTable,
    limits: Limits,
    stopping: watch::Sender<bool>,
}

impl ServerState {
    /// Checks the tokens and limits.
    pub fn new(
        blobs: BlobDir,
        tokens: &[TokenEntry],
        limits: Limits,
    ) -> Result<ServerState, ServerError> {
        limits.validate()?;
        Ok(ServerState(Arc::new(Shared {
            blobs,
            tokens: TokenTable::new(tokens)?,
            limits,
            stopping: watch::Sender::new(false),
        })))
    }

    /// Fails if a token belongs to a principal the kernel does not know.
    pub(crate) fn check(&self, kernel: &Kernel) -> Result<(), ServerError> {
        for name in self.0.tokens.principals() {
            kernel.handle(name)?;
        }
        Ok(())
    }

    /// Ends all waiting requests, now and from now on.
    pub(crate) fn stop(&self) {
        self.0.stopping.send_replace(true);
    }

    /// Returns once [`ServerState::stop`] was called.
    pub(crate) fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stopping = self.0.stopping.subscribe();
        async move {
            // An error means the sender is gone, and the server with it.
            let _ = stopping.wait_for(|stop| *stop).await;
        }
    }

    /// The wait granted to a client asking for this many milliseconds.
    fn wait(&self, asked_ms: u64) -> Duration {
        Duration::from_millis(asked_ms.min(self.0.limits.max_wait_ms))
    }

    /// Runs a blocking operation, but not beyond the life of the server. If the client
    /// disconnects, the request's future is dropped and the operation withdrawn.
    async fn blocking<T>(
        &self,
        op: impl Future<Output = mas_core::Result<T>>,
    ) -> Result<T, ApiError> {
        tokio::select! {
            biased;
            result = op => Ok(result?),
            () = self.stopped() => {
                Err(SpaceError::unavailable("the server is shutting down").into())
            }
        }
    }
}

#[derive(Clone)]
struct App {
    kernel: Kernel,
    state: ServerState,
}

/// The HTTP service over a kernel, for embedding and in-process tests. See the crate
/// documentation for the endpoints.
pub fn router(kernel: Kernel, state: ServerState) -> Router {
    let app = App { kernel, state };
    Router::new()
        .route("/v1/space/out", post(out))
        .route("/v1/space/rd", post(rd))
        .route("/v1/space/scan", post(scan))
        .route("/v1/space/events", post(events))
        .route("/v1/space/claim", post(claim))
        .route("/v1/space/renew", post(renew))
        .route("/v1/space/release", post(release))
        .route("/v1/space/fail", post(fail))
        .route("/v1/space/step", post(step))
        .route("/v1/info", get(info))
        .route("/v1/log", get(log))
        .route("/v1/blobs", put(put_blob))
        .route("/v1/blobs/{digest}", get(get_blob))
        .route_layer(middleware::from_fn_with_state(app.clone(), authenticate))
        .route("/healthz", get(healthz))
        .fallback(|| async { ApiError::NotFound })
        .method_not_allowed_fallback(|| async { ApiError::MethodNotAllowed })
        .with_state(app)
}

/// Runs before anything of the body is looked at.
async fn authenticate(State(app): State<App>, mut request: Request, next: Next) -> Response {
    let tokens = &app.state.0.tokens;
    match tokens.authenticate(&app.kernel, request.headers()) {
        Ok(space) => {
            request.extensions_mut().insert(space);
            next.run(request).await
        }
        Err(e) => {
            drain(request.into_body()).await;
            e.into_response()
        }
    }
}

async fn drain(mut body: Body) {
    let discard = async {
        let mut left = DRAIN_BYTES;
        while let Some(Ok(frame)) = body.frame().await {
            let size = frame.data_ref().map_or(0, Bytes::len);
            match left.checked_sub(size) {
                Some(rest) => left = rest,
                None => return,
            }
        }
    };
    let _ = tokio::time::timeout(DRAIN_TIME, discard).await;
}

async fn read_body(mut body: Body, max: usize) -> Result<Vec<u8>, ApiError> {
    let mut data = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame =
            frame.map_err(|e| SpaceError::invalid(format!("the request body ended early: {e}")))?;
        let Some(chunk) = frame.data_ref() else {
            continue;
        };
        if chunk.len() > max - data.len() {
            drop(data);
            drain(body).await;
            return Err(ApiError::TooLarge(max));
        }
        data.extend_from_slice(chunk);
    }
    Ok(data)
}

/// Reads a JSON request, whatever content type it claims.
async fn input<T: DeserializeOwned>(app: &App, body: Body) -> Result<T, ApiError> {
    let data = read_body(body, app.state.0.limits.max_request_bytes).await?;
    serde_json::from_slice(&data)
        .map_err(|e| SpaceError::invalid(format!("request body: {e}")).into())
}

type Answer = Result<Response, ApiError>;

fn answer(value: &impl Serialize) -> Answer {
    let data = serde_json::to_vec(value)
        .map_err(|e| SpaceError::internal(format!("cannot write the answer: {e}")))?;
    Ok(([(header::CONTENT_TYPE, "application/json")], data).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutIn {
    tuple: Tuple,
    #[serde(default)]
    opts: OutOpts,
}

async fn out(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: OutIn = input(&app, body).await?;
    answer(&space.out(r.tuple, r.opts).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RdIn {
    template: Template,
    #[serde(default)]
    timeout_ms: u64,
}

async fn rd(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: RdIn = input(&app, body).await?;
    let op = space.rd(&r.template, app.state.wait(r.timeout_ms));
    answer(&app.state.blocking(op).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScanIn {
    template: Template,
    limit: usize,
}

async fn scan(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: ScanIn = input(&app, body).await?;
    answer(&space.scan(&r.template, r.limit).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsIn {
    template: Template,
    from_rev: u64,
    max: usize,
    #[serde(default)]
    timeout_ms: u64,
}

async fn events(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: EventsIn = input(&app, body).await?;
    let wait = app.state.wait(r.timeout_ms);
    let op = space.events(&r.template, r.from_rev, r.max, wait);
    answer(&app.state.blocking(op).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimIn {
    template: Template,
    #[serde(default)]
    ttl_ms: u64,
    #[serde(default)]
    timeout_ms: u64,
}

async fn claim(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: ClaimIn = input(&app, body).await?;
    let ttl = Duration::from_millis(r.ttl_ms);
    let wait = app.state.wait(r.timeout_ms);
    let granted = app
        .state
        .blocking(claim_for_caller(space, r.template, ttl, wait))
        .await?;
    let response = answer(&granted.as_ref().and_then(|g| g.claimed.as_ref()))?;
    if let Some(granted) = granted {
        granted.delivered();
    }
    Ok(response)
}

/// A claim on its way to the claimer. Dropped before it is delivered, it is given back;
/// otherwise the tuple would stay leased to somebody who does not know it.
struct Granted {
    space: Handle,
    claimed: Option<Claimed>,
}

impl Granted {
    fn delivered(mut self) {
        self.claimed = None;
    }
}

impl Drop for Granted {
    fn drop(&mut self) {
        let Some(claimed) = self.claimed.take() else {
            return;
        };
        // Without a runtime the server is gone, and the lease runs out by itself.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let space = self.space.clone();
        runtime.spawn(async move {
            let (id, fence) = (claimed.id(), claimed.fence);
            if let Err(e) = space.release(id, fence, "claimer went away").await {
                tracing::warn!("releasing an undelivered claim: {e}");
            }
        });
    }
}

/// Claims in a task of its own. The kernel gives a claim back only if the claimer is gone
/// at the moment it is granted. The request's future can also be dropped between then and
/// its next turn; the task survives that and finds out that nobody wants the claim.
async fn claim_for_caller(
    space: Handle,
    template: Template,
    ttl: Duration,
    wait: Duration,
) -> mas_core::Result<Option<Granted>> {
    let (mut reply, granted) = oneshot::channel();
    tokio::spawn(async move {
        let result = tokio::select! {
            // A claim that was granted has to be seen before the claimer's absence.
            biased;
            result = space.claim(&template, ttl, wait) => result,
            () = reply.closed() => return,
        };
        let granted = result.map(|claimed| {
            claimed.map(|claimed| Granted {
                space,
                claimed: Some(claimed),
            })
        });
        // If this fails, the claim comes back and is dropped.
        let _ = reply.send(granted);
    });
    granted
        .await
        .map_err(|_| SpaceError::internal("the claiming task failed"))?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenewIn {
    id: u64,
    fence: u64,
    #[serde(default)]
    ttl_ms: u64,
}

async fn renew(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: RenewIn = input(&app, body).await?;
    let ttl = Duration::from_millis(r.ttl_ms);
    answer(&space.renew(r.id, r.fence, ttl).await?)
}

/// Body of `release` and of `fail`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseIn {
    id: u64,
    fence: u64,
    #[serde(default)]
    reason: String,
}

async fn release(
    State(app): State<App>,
    Extension(space): Extension<Handle>,
    body: Body,
) -> Answer {
    let r: ReleaseIn = input(&app, body).await?;
    answer(&space.release(r.id, r.fence, &r.reason).await?)
}

async fn fail(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: ReleaseIn = input(&app, body).await?;
    answer(&space.fail(r.id, r.fence, &r.reason).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepIn {
    step: Step,
    #[serde(default)]
    timeout_ms: u64,
}

async fn step(State(app): State<App>, Extension(space): Extension<Handle>, body: Body) -> Answer {
    let r: StepIn = input(&app, body).await?;
    let op = space.step(&r.step, app.state.wait(r.timeout_ms));
    answer(&app.state.blocking(op).await?)
}

async fn info(State(app): State<App>, Extension(space): Extension<Handle>) -> Answer {
    answer(&json!({
        "space_id": app.kernel.space_id(),
        "rev": app.kernel.rev().await?,
        "principal": space.principal(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, default)]
struct LogIn {
    from: u64,
    max: usize,
}

impl Default for LogIn {
    fn default() -> Self {
        LogIn { from: 0, max: 100 }
    }
}

async fn log(
    State(app): State<App>,
    Extension(space): Extension<Handle>,
    query: Result<Query<LogIn>, QueryRejection>,
) -> Answer {
    let who = space.principal();
    if who.role != "admin" {
        return Err(SpaceError::Denied {
            principal: who.name.clone(),
            verb: Verb::Read,
            space: "/v1".into(),
            kind: "log".into(),
        }
        .into());
    }
    let Query(r) = query.map_err(|e| SpaceError::invalid(e.body_text()))?;
    answer(&app.kernel.log(r.from, r.max).await?)
}

/// Runs file access where it may block.
async fn on_disk<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    let result = tokio::task::spawn_blocking(f).await;
    let result = result.map_err(|e| SpaceError::internal(format!("blob store: {e}")))?;
    result.map_err(|e| SpaceError::internal(format!("blob store: {e}")).into())
}

async fn put_blob(State(app): State<App>, body: Body) -> Answer {
    let data = read_body(body, app.state.0.limits.max_blob_bytes).await?;
    let blobs = app.state.0.blobs.clone();
    let digest = on_disk(move || blobs.put(&data)).await?;
    answer(&json!({ "digest": digest }))
}

async fn get_blob(State(app): State<App>, digest: Result<Path<String>, PathRejection>) -> Answer {
    let digest = digest
        .map(|Path(digest)| digest)
        .ok()
        .filter(|digest| BlobDir::is_digest(digest))
        .ok_or_else(|| {
            SpaceError::invalid("a blob digest is sha256: and 64 lowercase hexadecimal digits")
        })?;
    let blobs = app.state.0.blobs.clone();
    let data = on_disk(move || blobs.get(&digest)).await?;
    let data = data.ok_or(ApiError::BlobNotFound)?;
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, data).into_response())
}

/// Healthy as long as the kernel answers.
async fn healthz(State(app): State<App>) -> Answer {
    app.kernel.rev().await?;
    Ok("ok".into_response())
}
