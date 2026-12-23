use crate::error::TrustError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::fmt;
use std::str::FromStr;

/// A content digest in the form `sha256:<64 lowercase hex digits>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(String);

impl Digest {
    /// Digest of raw bytes.
    pub fn of_bytes(bytes: impl AsRef<[u8]>) -> Self {
        Digest(format!("sha256:{}", hex::encode(Sha256::digest(bytes))))
    }

    /// Digest of a value's [`canonical_json`] encoding.
    pub fn of_json<T: Serialize + ?Sized>(value: &T) -> Result<Self, TrustError> {
        Ok(Self::of_bytes(canonical_json(value)?))
    }

    /// The full `sha256:<hex>` string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Only the hex digits, as in-toto digest sets want them.
    pub fn hex(&self) -> &str {
        self.0.trim_start_matches("sha256:")
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<Digest> for String {
    fn from(d: Digest) -> String {
        d.0
    }
}

impl TryFrom<String> for Digest {
    type Error = TrustError;
    fn try_from(s: String) -> Result<Self, TrustError> {
        let ok = s.strip_prefix("sha256:").is_some_and(|h| {
            h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if ok {
            Ok(Digest(s))
        } else {
            Err(TrustError::InvalidDigest(s))
        }
    }
}

impl FromStr for Digest {
    type Err = TrustError;
    fn from_str(s: &str) -> Result<Self, TrustError> {
        s.to_owned().try_into()
    }
}

/// Encodes a value as canonical JSON.
///
/// The encoding is defined as follows; it is what every digest and signature in the
/// system is computed over.
///
/// - UTF-8, no byte-order mark, no whitespace outside strings, no trailing newline.
/// - Object members are sorted by key, comparing the keys' UTF-8 bytes (which is
///   Unicode code point order). RFC 8785 sorts by UTF-16 code units instead; the two
///   differ only for keys mixing characters above U+FFFF with U+E000..U+FFFF.
/// - Array order is preserved. `null` members are kept, not dropped.
/// - Strings escape `"` and `\` with a backslash, U+0008, U+0009, U+000A, U+000C and
///   U+000D as `\b \t \n \f \r`, other characters below U+0020 as `\u00xx` in lowercase
///   hex, and nothing else (no `\/`, no escaping of non-ASCII). No Unicode normalisation.
/// - Numbers are integers in `i64::MIN..=u64::MAX`, in decimal without leading zeros,
///   fraction or exponent. Any other number is an error, because float formatting is
///   where canonical forms diverge between implementations.
pub fn canonical_json<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, TrustError> {
    let mut out = Vec::new();
    write_value(&serde_json::to_value(value)?, &mut out)?;
    Ok(out)
}

fn write_value(value: &Value, out: &mut Vec<u8>) -> Result<(), TrustError> {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(n) => {
            if !(n.is_i64() || n.is_u64()) {
                return Err(TrustError::NonCanonicalNumber(n.to_string()));
            }
            out.extend_from_slice(n.to_string().as_bytes());
        }
        // serde_json's compact string escaping is exactly the one documented above.
        Value::String(s) => serde_json::to_writer(&mut *out, s)?,
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_value(item, out)?;
            }
            out.push(b']');
        }
        Value::Object(map) => {
            // Sorted explicitly: serde_json keeps insertion order when any crate in the
            // build enables its `preserve_order` feature.
            let mut members: Vec<_> = map.iter().collect();
            members.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push(b'{');
            for (i, (key, item)) in members.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, key)?;
                out.push(b':');
                write_value(item, out)?;
            }
            out.push(b'}');
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_form_is_exactly_as_documented() {
        let v: Value = serde_json::from_str(
            r#" { "b" : [ 3, -1, 18446744073709551615 ], "a" : { "z" : null, "é" : "\u00e9\/\u0001\n\"\\\u007f", "Z": true }, "" : false } "#,
        )
        .unwrap();
        let want = "{\"\":false,\"a\":{\"Z\":true,\"z\":null,\"é\":\"é/\\u0001\\n\\\"\\\\\u{7f}\"},\"b\":[3,-1,18446744073709551615]}";
        assert_eq!(
            String::from_utf8(canonical_json(&v).unwrap()).unwrap(),
            want
        );
    }

    #[test]
    fn digest_is_stable_across_key_order_and_whitespace() {
        let a: Value = serde_json::from_str(r#"{"a":1,"b":{"c":2,"d":3}}"#).unwrap();
        let b: Value = serde_json::from_str("{\"b\": {\"d\":3, \"c\":2},\n \"a\":1}").unwrap();
        assert_eq!(Digest::of_json(&a).unwrap(), Digest::of_json(&b).unwrap());
        // Pinned value: a change here breaks every existing signature.
        assert_eq!(
            Digest::of_json(&json!({"b": 1, "a": 2})).unwrap(),
            Digest::of_bytes(br#"{"a":2,"b":1}"#)
        );
        assert_eq!(
            Digest::of_bytes("").as_str(),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn floats_are_refused() {
        assert!(matches!(
            canonical_json(&json!({"a": 1.5})),
            Err(TrustError::NonCanonicalNumber(_))
        ));
    }

    #[test]
    fn malformed_digests_are_refused() {
        let good = Digest::of_bytes("x");
        assert_eq!(good.as_str().parse::<Digest>().unwrap(), good);
        for bad in [
            "",
            "sha256:",
            "sha256:zz",
            good.hex(),
            &good.as_str().to_uppercase(),
        ] {
            assert!(bad.parse::<Digest>().is_err(), "{bad}");
        }
    }
}
