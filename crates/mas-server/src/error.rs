use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use mas_core::SpaceError;
use serde_json::json;

/// Why a server could not start or stop cleanly.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// The configuration is unusable.
    #[error("configuration: {0}")]
    Config(String),
    /// A file, directory or socket could not be used.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// What the system said.
        source: std::io::Error,
    },
    /// The kernel failed.
    #[error(transparent)]
    Space(#[from] SpaceError),
}

impl ServerError {
    pub(crate) fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> ServerError {
        let context = context.into();
        move |source| ServerError::Io { context, source }
    }
}

/// Anything a request can be answered with other than its result.
#[derive(Debug)]
pub(crate) enum ApiError {
    Space(SpaceError),
    Unauthorized,
    /// The request body has more than this many bytes.
    TooLarge(usize),
    NotFound,
    BlobNotFound,
    MethodNotAllowed,
}

impl From<SpaceError> for ApiError {
    fn from(e: SpaceError) -> Self {
        ApiError::Space(e)
    }
}

fn status(e: &SpaceError) -> StatusCode {
    match e {
        SpaceError::Invalid { .. } => StatusCode::BAD_REQUEST,
        SpaceError::UnknownPrincipal { .. } => StatusCode::UNAUTHORIZED,
        SpaceError::Denied { .. } => StatusCode::FORBIDDEN,
        SpaceError::LeaseLost { .. } | SpaceError::IdemConflict { .. } => StatusCode::CONFLICT,
        SpaceError::Limit { .. } => StatusCode::TOO_MANY_REQUESTS,
        SpaceError::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        SpaceError::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
    }
}

/// The error's JSON form, with a `message` in any case.
fn body(e: &SpaceError) -> serde_json::Value {
    let mut body = serde_json::to_value(e).unwrap_or_else(|_| json!({"code": "internal"}));
    if let Some(map) = body.as_object_mut() {
        map.entry("message").or_insert_with(|| e.to_string().into());
    }
    body
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let other = |code: &str, message: &str| json!({"code": code, "message": message});
        let (status, body) = match self {
            ApiError::Space(e) => {
                if matches!(e, SpaceError::Internal { .. }) {
                    tracing::error!("{e}");
                }
                (status(&e), body(&e))
            }
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                other("unauthorized", "the bearer token is missing or not known"),
            ),
            ApiError::TooLarge(max) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                body(&SpaceError::limit(format!(
                    "the request body has more than {max} bytes"
                ))),
            ),
            ApiError::NotFound => (
                StatusCode::NOT_FOUND,
                other("not_found", "there is no such endpoint"),
            ),
            ApiError::BlobNotFound => (
                StatusCode::NOT_FOUND,
                other("blob_not_found", "there is no blob with this digest"),
            ),
            ApiError::MethodNotAllowed => (
                StatusCode::METHOD_NOT_ALLOWED,
                other("method_not_allowed", "this endpoint has another method"),
            ),
        };
        let json = [(header::CONTENT_TYPE, "application/json")];
        (status, json, body.to_string()).into_response()
    }
}
