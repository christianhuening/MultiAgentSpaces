use crate::digest::Digest;
use crate::error::TrustError;
use crate::keys::{KeyId, KeyPair, PublicKey};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

/// Payload type of every envelope this system produces.
pub const IN_TOTO_PAYLOAD_TYPE: &str = "application/vnd.in-toto+json";

/// DSSE pre-authentication encoding:
/// `"DSSEv1" SP len(type) SP type SP len(payload) SP payload`, lengths in bytes, decimal.
pub fn pae(payload_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "DSSEv1 {} {} {} ",
        payload_type.len(),
        payload_type,
        payload.len()
    )
    .into_bytes();
    out.extend_from_slice(payload);
    out
}

/// A DSSE envelope. Untrusted until a [`crate::Verifier`] has accepted it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DsseEnvelope {
    /// Media type of the payload; authenticated.
    #[serde(rename = "payloadType")]
    pub payload_type: String,
    /// Payload bytes in standard, padded base64.
    pub payload: String,
    /// Signatures over [`pae`] of the two fields above.
    pub signatures: Vec<DsseSignature>,
}

/// One signature of a [`DsseEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DsseSignature {
    /// Which key claims to have signed. A lookup hint, not authenticated by itself.
    pub keyid: KeyId,
    /// Signature bytes in standard, padded base64.
    pub sig: String,
}

impl DsseEnvelope {
    /// Wraps payload bytes in an envelope without signatures.
    pub fn unsigned(payload_type: impl Into<String>, payload: &[u8]) -> Self {
        DsseEnvelope {
            payload_type: payload_type.into(),
            payload: STANDARD.encode(payload),
            signatures: Vec::new(),
        }
    }

    /// Adds a signature by `key`, replacing an earlier one by the same key.
    pub fn add_signature(&mut self, key: &KeyPair) -> Result<(), TrustError> {
        let message = pae(&self.payload_type, &self.payload_bytes()?);
        let keyid = key.key_id();
        self.signatures.retain(|s| s.keyid != keyid);
        self.signatures.push(DsseSignature {
            keyid,
            sig: STANDARD.encode(key.sign(&message)),
        });
        Ok(())
    }

    /// The decoded payload.
    pub fn payload_bytes(&self) -> Result<Vec<u8>, TrustError> {
        STANDARD
            .decode(&self.payload)
            .map_err(|_| TrustError::PayloadEncoding)
    }

    /// Digest of the payload: the identity of the statement, whoever signed it.
    pub fn statement_digest(&self) -> Result<Digest, TrustError> {
        Ok(Digest::of_bytes(self.payload_bytes()?))
    }

    /// Whether the envelope carries a valid signature by exactly this key.
    pub fn is_signed_by(&self, key: &PublicKey) -> bool {
        let Ok(payload) = self.payload_bytes() else {
            return false;
        };
        let message = pae(&self.payload_type, &payload);
        let id = key.key_id();
        self.signatures
            .iter()
            .any(|s| s.keyid == id && s.verifies(key, &message))
    }
}

impl DsseSignature {
    pub(crate) fn verifies(&self, key: &PublicKey, message: &[u8]) -> bool {
        STANDARD
            .decode(&self.sig)
            .is_ok_and(|sig| key.verify(message, &sig))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pae_matches_the_dsse_vector() {
        assert_eq!(
            pae("http://example.com/HelloWorld", b"hello world"),
            b"DSSEv1 29 http://example.com/HelloWorld 11 hello world"
        );
        // Lengths count bytes, not characters.
        assert_eq!(pae("é", b""), "DSSEv1 2 é 0 ".as_bytes());
    }

    #[test]
    fn several_keys_may_sign_and_resigning_replaces() {
        let (a, b) = (KeyPair::from_seed([1; 32]), KeyPair::from_seed([2; 32]));
        let mut env = DsseEnvelope::unsigned("t", b"p");
        env.add_signature(&a).unwrap();
        env.add_signature(&b).unwrap();
        env.add_signature(&a).unwrap();
        assert_eq!(env.signatures.len(), 2);
        assert!(env.is_signed_by(&a.public()) && env.is_signed_by(&b.public()));
        assert!(!env.is_signed_by(&KeyPair::from_seed([3; 32]).public()));
    }

    #[test]
    fn wire_field_names() {
        let mut env = DsseEnvelope::unsigned("t", b"p");
        env.add_signature(&KeyPair::from_seed([1; 32])).unwrap();
        let v = serde_json::to_value(&env).unwrap();
        assert_eq!(v["payloadType"], "t");
        assert_eq!(v["payload"], "cA==");
        assert!(v["signatures"][0]["keyid"].is_string());
        assert!(v["signatures"][0]["sig"].is_string());
    }
}
