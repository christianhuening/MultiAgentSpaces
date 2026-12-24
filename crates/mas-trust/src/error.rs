use crate::keys::KeyId;
use crate::statement::Role;
use thiserror::Error;

/// Everything that can go wrong in this crate short of a policy decision.
#[derive(Debug, Error)]
pub enum TrustError {
    /// A key file could not be read or written.
    #[error("key file {path}: {source}")]
    Io {
        /// Path of the key file.
        path: String,
        /// Underlying error.
        source: std::io::Error,
    },
    /// Key material is malformed or inconsistent.
    #[error("invalid key: {0}")]
    InvalidKey(String),
    /// A string is not of the form `sha256:<64 lowercase hex digits>`.
    #[error("invalid digest: {0:?}")]
    InvalidDigest(String),
    /// A value cannot be expressed in canonical JSON (non-integer number).
    #[error("number {0} has no canonical form: only integers are allowed")]
    NonCanonicalNumber(String),
    /// Serialisation or deserialisation failed.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// The envelope payload is not valid standard base64.
    #[error("envelope payload is not valid base64")]
    PayloadEncoding,
    /// The envelope does not carry an in-toto statement.
    #[error("unexpected payload type {0:?}")]
    PayloadType(String),
    /// The payload is JSON but not byte-for-byte canonical.
    #[error("statement payload is not canonical JSON")]
    NonCanonicalPayload,
    /// `_type` is not in-toto Statement v1.
    #[error("unexpected statement type {0:?}")]
    StatementType(String),
    /// The predicate type is not one this crate knows, or not one accepted here.
    #[error("unexpected predicate type {0:?}")]
    PredicateType(String),
    /// The statement's `subject` contradicts its predicate or has the wrong shape.
    #[error("statement subject does not agree with its predicate")]
    SubjectMismatch,
    /// The predicate is well-formed but violates its own rules.
    #[error("invalid {what}: {why}")]
    Invalid {
        /// What was being validated.
        what: &'static str,
        /// Which rule it broke.
        why: String,
    },
    /// The trust policy carries no valid signature by the pinned root key.
    #[error("trust policy is not signed by the pinned root key")]
    NotSignedByRoot,
    /// A trust policy update would go back to an older version, or change a version in place.
    #[error("trust policy version {offered} does not supersede version {current}")]
    TrustPolicyRollback {
        /// Version in force.
        current: u64,
        /// Version offered.
        offered: u64,
    },
    /// No signature on the envelope was acceptable.
    #[error("no acceptable signature: {}", list(.0))]
    NoAcceptableSignature(Vec<(KeyId, SignatureRejection)>),
    /// The statement names an identity none of its accepted signers holds.
    #[error("statement claims identity {claimed:?}, which none of its signers holds")]
    IdentityMismatch {
        /// The identity named by the predicate.
        claimed: String,
    },
    /// The statement was issued under another trust domain.
    #[error("statement belongs to trust domain {0:?}")]
    TrustDomain(String),
    /// The statement was made for another space.
    #[error("statement was made for space {actual:?}, this is space {expected:?}")]
    Audience {
        /// The space it names.
        actual: String,
        /// The space it was offered in.
        expected: String,
    },
}

fn list(rejections: &[(KeyId, SignatureRejection)]) -> String {
    if rejections.is_empty() {
        return "envelope is unsigned".into();
    }
    let items: Vec<String> = rejections
        .iter()
        .map(|(k, r)| format!("{k}: {r}"))
        .collect();
    items.join("; ")
}

/// Why one signature on an envelope was not accepted.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SignatureRejection {
    /// The key is not listed in the trust policy.
    #[error("key is not in the trust policy")]
    UnknownKey,
    /// The signature does not verify over the envelope content.
    #[error("signature does not verify")]
    BadSignature,
    /// The key's role may not sign this predicate type.
    #[error("role {0} may not sign this statement")]
    RoleNotAllowed(Role),
    /// The key has authority, but not over the realm the statement is about.
    #[error("key has no authority over realm {0:?}")]
    RealmNotAuthorized(String),
    /// The key had expired at the statement's time.
    #[error("key was expired at the statement's time")]
    Expired,
    /// The key expires, and the caller did not say when the statement was observed.
    #[error("key expires and the time the statement was observed is unknown")]
    TimeUnknown,
    /// The key was already distrusted at the statement's revision.
    #[error("key is distrusted from revision {distrust_from_rev}, statement is at {rev}")]
    Revoked {
        /// First distrusted revision.
        distrust_from_rev: u64,
        /// Revision of the statement.
        rev: u64,
    },
    /// The key is revoked, and the caller did not say at which revision the statement was
    /// observed.
    #[error("key is revoked and the revision the statement was observed at is unknown")]
    RevisionUnknown,
}
