use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Timestamp, Value};

/// A tuple as its producer writes it: matchable scalar fields plus an opaque payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tuple {
    /// Flat named space.
    pub space: String,
    /// Plays the role of Linda's arity and type signature.
    pub kind: String,
    /// Matchable fields.
    #[serde(default)]
    pub fields: BTreeMap<String, Value>,
    /// Never matched; opaque to the kernel.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub payload: serde_json::Value,
}

impl Tuple {
    /// A tuple with no fields and a null payload.
    pub fn new(space: impl Into<String>, kind: impl Into<String>) -> Self {
        Tuple {
            space: space.into(),
            kind: kind.into(),
            fields: BTreeMap::new(),
            payload: serde_json::Value::Null,
        }
    }

    /// Sets a field.
    pub fn field(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(name.into(), value.into());
        self
    }

    /// Sets the payload.
    pub fn payload(mut self, payload: impl Into<serde_json::Value>) -> Self {
        self.payload = payload.into();
        self
    }

    /// Reads a field.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    /// Reads a string field.
    pub fn get_str(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(Value::as_str)
    }

    /// Reads an integer field.
    pub fn get_int(&self, name: &str) -> Option<i64> {
        self.get(name).and_then(Value::as_int)
    }

    /// Reads a boolean field.
    pub fn get_bool(&self, name: &str) -> Option<bool> {
        self.get(name).and_then(Value::as_bool)
    }
}

/// A time-limited exclusive claim on a tuple.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// Name of the principal holding the lease.
    pub holder: String,
    pub expires_at: Timestamp,
    /// Fencing token, strictly increasing over the life of the space.
    pub fence: u64,
}

/// Attributes stamped by the kernel, never supplied by a client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    /// Unique and monotonic.
    pub id: u64,
    /// Revision of the commit that created the tuple.
    pub rev: u64,
    /// Authenticated principal.
    pub author: String,
    /// Person the principal acts for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub role: String,
    /// Self-declared provenance: a claim, not evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Self-declared provenance: a claim, not evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Ids of the tuples consumed or read by the creating step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<String>,
    pub created_at: Timestamp,
    /// Number of leases on this tuple that expired or that their holder ended as failed.
    pub attempt: u32,
    pub max_attempts: u32,
    /// Backoff: not claimable or takeable before this instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<Timestamp>,
    /// Time to live: the tuple is removed at this instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    /// Dead-lettered: attempts exhausted.
    #[serde(default)]
    pub dead: bool,
}

/// A tuple in the space together with its envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    pub envelope: Envelope,
    pub tuple: Tuple,
}

impl Stored {
    /// The tuple's id.
    pub fn id(&self) -> u64 {
        self.envelope.id
    }

    /// Whether `take` or `claim` may select this tuple at `now`: not leased, not dead
    /// and past its backoff.
    pub fn available(&self, now: Timestamp) -> bool {
        let e = &self.envelope;
        !e.dead && e.lease.is_none() && e.not_before.map_or(true, |t| t <= now)
    }
}
