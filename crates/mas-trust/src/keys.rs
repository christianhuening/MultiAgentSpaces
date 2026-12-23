use crate::error::TrustError;
use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fmt;
use std::io::Write;
use std::path::Path;

/// Identifier of a key: `ed25519:` plus the lowercase hex SHA-256 of the 32 public key
/// bytes. Strings of any other form are refused, also in JSON.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KeyId(String);

impl KeyId {
    /// The id as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for KeyId {
    type Error = TrustError;
    fn try_from(s: String) -> Result<Self, TrustError> {
        let ok = s.strip_prefix("ed25519:").is_some_and(|h| {
            h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if ok {
            Ok(KeyId(s))
        } else {
            Err(TrustError::InvalidKey(format!("not a key id: {s:?}")))
        }
    }
}

impl From<KeyId> for String {
    fn from(id: KeyId) -> String {
        id.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An Ed25519 public key; in JSON and text it is 64 hex digits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    /// Parses 64 hex digits. Points of small order are refused.
    pub fn from_hex(s: &str) -> Result<Self, TrustError> {
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(s.trim(), &mut bytes)
            .map_err(|_| TrustError::InvalidKey("public key is not 64 hex digits".into()))?;
        let key = VerifyingKey::from_bytes(&bytes)
            .map_err(|_| TrustError::InvalidKey("not an Ed25519 public key".into()))?;
        if key.is_weak() {
            return Err(TrustError::InvalidKey("weak public key".into()));
        }
        Ok(PublicKey(key))
    }

    /// The key as 64 hex digits.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0.as_bytes())
    }

    /// The key's identifier.
    pub fn key_id(&self) -> KeyId {
        KeyId(format!(
            "ed25519:{}",
            hex::encode(Sha256::digest(self.0.as_bytes()))
        ))
    }

    /// Whether `sig` is a valid signature by this key over `message`.
    pub fn verify(&self, message: &[u8], sig: &[u8]) -> bool {
        ed25519_dalek::Signature::from_slice(sig)
            .is_ok_and(|sig| self.0.verify_strict(message, &sig).is_ok())
    }
}

impl TryFrom<String> for PublicKey {
    type Error = TrustError;
    fn try_from(s: String) -> Result<Self, TrustError> {
        Self::from_hex(&s)
    }
}

impl From<PublicKey> for String {
    fn from(k: PublicKey) -> String {
        k.to_hex()
    }
}

/// An Ed25519 key pair. The secret is never printed by `Debug`.
#[derive(Clone)]
pub struct KeyPair(SigningKey);

/// On-disk form of a key pair.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    key_id: KeyId,
    public: PublicKey,
    secret: String,
}

impl fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "KeyPair({})", self.key_id())
    }
}

impl KeyPair {
    /// Generates a key from the operating system's random source.
    pub fn generate() -> Self {
        KeyPair(SigningKey::generate(&mut rand_core::OsRng))
    }

    /// Derives the key pair of a fixed 32-byte seed. For reproducible tests and demos.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        KeyPair(SigningKey::from_bytes(&seed))
    }

    /// The public half.
    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.verifying_key())
    }

    /// The identifier of the public half.
    pub fn key_id(&self) -> KeyId {
        self.public().key_id()
    }

    /// Signs raw bytes. Statements go through [`crate::sign_statement`] instead.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }

    /// Writes the key file `{key_id, public, secret}` (hex). The file is created with
    /// mode 0600 on unix. An existing file is never overwritten.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), TrustError> {
        let path = path.as_ref();
        let file = KeyFile {
            key_id: self.key_id(),
            public: self.public(),
            secret: hex::encode(self.0.to_bytes()),
        };
        let mut text = serde_json::to_string_pretty(&file)?;
        text.push('\n');
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(path)
            .and_then(|mut f| {
                f.write_all(text.as_bytes())?;
                f.sync_all()
            })
            .map_err(|source| io_error(path, source))
    }

    /// Reads a key file and checks that its three fields belong together.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, TrustError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|source| io_error(path, source))?;
        let file: KeyFile = serde_json::from_str(&text)?;
        let mut seed = [0u8; 32];
        hex::decode_to_slice(&file.secret, &mut seed)
            .map_err(|_| TrustError::InvalidKey("secret is not 64 hex digits".into()))?;
        let pair = Self::from_seed(seed);
        if pair.public() != file.public || pair.key_id() != file.key_id {
            return Err(TrustError::InvalidKey(
                "key id, public and secret do not belong together".into(),
            ));
        }
        Ok(pair)
    }
}

fn io_error(path: &Path, source: std::io::Error) -> TrustError {
    TrustError::Io {
        path: path.display().to_string(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.json");
        let key = KeyPair::generate();
        key.save(&path).unwrap();
        assert_eq!(KeyPair::load(&path).unwrap().key_id(), key.key_id());
        assert!(key.key_id().as_str().starts_with("ed25519:"));
        assert_eq!(key.key_id().as_str().len(), 8 + 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Never clobbers a key.
        assert!(matches!(
            KeyPair::generate().save(&path),
            Err(TrustError::Io { .. })
        ));
    }

    #[test]
    fn inconsistent_key_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.json");
        let file = KeyFile {
            key_id: KeyPair::from_seed([1; 32]).key_id(),
            public: KeyPair::from_seed([1; 32]).public(),
            secret: hex::encode([2; 32]),
        };
        std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
        assert!(matches!(
            KeyPair::load(&path),
            Err(TrustError::InvalidKey(_))
        ));
    }

    #[test]
    fn debug_hides_the_secret() {
        let key = KeyPair::from_seed([7; 32]);
        assert!(!format!("{key:?}").contains(&hex::encode([7; 32])));
    }
}
