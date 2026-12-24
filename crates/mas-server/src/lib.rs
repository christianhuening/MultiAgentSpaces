//! HTTP/JSON front end over a [`mas_kernel::Kernel`].
//!
//! **There is no TLS.** Tokens and tuples travel in the clear, so anything but loopback
//! must sit behind a TLS terminator or a tunnel. A reverse proxy in front has to allow
//! requests that last as long as [`Limits::max_wait_ms`], and should close its
//! connection to this server when its client goes away.
//!
//! # Endpoints
//!
//! Every operation of [`mas_core::Space`] is a `POST` with a JSON body. Types named
//! below are the JSON forms of the `mas-core` types; times are in milliseconds.
//!
//! | Endpoint | Request | Answer |
//! |---|---|---|
//! | `POST /v1/space/out` | `{tuple, opts?}` | `OutResult` |
//! | `POST /v1/space/rd` | `{template, timeout_ms?}` | `Stored` or `null` |
//! | `POST /v1/space/scan` | `{template, limit}` | `Snapshot` |
//! | `POST /v1/space/events` | `{template, from_rev, max, timeout_ms?}` | `EventBatch` |
//! | `POST /v1/space/claim` | `{template, ttl_ms?, timeout_ms?}` | `Claimed` or `null` |
//! | `POST /v1/space/renew` | `{id, fence, ttl_ms?}` | `Lease` |
//! | `POST /v1/space/release` | `{id, fence, reason?}` | `null` |
//! | `POST /v1/space/fail` | `{id, fence, reason?}` | `null` |
//! | `POST /v1/space/step` | `{step, timeout_ms?}` | `Commit` or `null` |
//! | `GET /v1/info` | | `{space_id, rev, principal: Principal}` |
//! | `GET /v1/log?from=0&max=100` | role `admin` only | `[LogRecord]` with `rev > from` |
//! | `PUT /v1/blobs` | raw bytes | `{"digest": "sha256:<hex>"}` |
//! | `GET /v1/blobs/sha256:<hex>` | | raw bytes |
//! | `GET /healthz` | no authentication | `ok` |
//!
//! `timeout_ms` is capped at [`Limits::max_wait_ms`]. `null`, or an empty batch of
//! events, therefore means "not yet": ask again as long as you care to wait. When the
//! client disconnects, a waiting operation is withdrawn without effect, and a claim
//! granted at that moment is released. An answer that was already sent cannot be taken
//! back: a claim in it stays leased until the lease expires. Clients should send nothing
//! after the body of a waiting request, since that hides a disconnect from the server.
//!
//! # Authentication
//!
//! `Authorization: Bearer <token>`. The server knows tokens only by their SHA-256
//! ([`token_hash`]). The hash is not salted or slow, so tokens must be random strings of
//! at least 128 bits, not passwords.
//!
//! **For tests only:** if the kernel runs in open mode, a request without an
//! `Authorization` header may name its principal in `X-MAS-Principal`, without any
//! proof. Outside open mode the header is ignored.
//!
//! # Errors
//!
//! The body is always `{"code", "message", ...}`. For a [`mas_core::SpaceError`] it is
//! the error's own JSON form, with the text added as `message` where the variant has
//! none, so it deserializes to the same variant.
//!
//! | Status | `code` |
//! |---|---|
//! | 400 | `invalid` |
//! | 401 | `unauthorized`, `unknown_principal` |
//! | 403 | `denied` |
//! | 404 | `not_found`, `blob_not_found` |
//! | 405 | `method_not_allowed` |
//! | 409 | `lease_lost`, `idem_conflict` |
//! | 413 | `limit`: the request body is too large |
//! | 429 | `limit` |
//! | 500 | `internal` |
//! | 503 | `unavailable` |

mod auth;
mod blobs;
mod config;
mod error;
mod http;
mod serve;

pub use auth::{token_hash, TokenEntry};
pub use blobs::BlobDir;
pub use config::{Limits, ServerConfig};
pub use error::ServerError;
pub use http::{router, ServerState};
pub use serve::{serve, serve_on, ServerHandle};
