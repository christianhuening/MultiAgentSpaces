use axum::http::header::AUTHORIZATION;
use axum::http::HeaderMap;
use mas_kernel::{Handle, Kernel};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::ApiError;
use crate::ServerError;

const PRINCIPAL_HEADER: &str = "x-mas-principal";

/// Maps one token, known by its hash, to a principal. A principal may have several.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenEntry {
    /// Name of the principal in the kernel's configuration.
    pub principal: String,
    /// SHA-256 of the token in hexadecimal, as [`token_hash`] returns it.
    pub sha256: String,
}

impl TokenEntry {
    /// The entry for a token at hand.
    pub fn new(principal: impl Into<String>, token: &str) -> TokenEntry {
        TokenEntry {
            principal: principal.into(),
            sha256: token_hash(token),
        }
    }
}

/// The form in which the server's configuration holds a token.
pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Who a token belongs to.
pub(crate) struct TokenTable(Vec<([u8; 32], String)>);

impl TokenTable {
    pub fn new(entries: &[TokenEntry]) -> Result<TokenTable, ServerError> {
        let mut table: Vec<([u8; 32], String)> = Vec::with_capacity(entries.len());
        for entry in entries {
            let mut hash = [0; 32];
            hex::decode_to_slice(&entry.sha256, &mut hash).map_err(|_| {
                ServerError::Config(format!(
                    "a token of {} is not given as 64 hexadecimal digits",
                    entry.principal
                ))
            })?;
            if let Some((_, other)) = table.iter().find(|(h, _)| *h == hash) {
                return Err(ServerError::Config(format!(
                    "{other} and {} have the same token",
                    entry.principal
                )));
            }
            table.push((hash, entry.principal.clone()));
        }
        Ok(TokenTable(table))
    }

    pub fn principals(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(_, principal)| principal.as_str())
    }

    /// Compares with every entry, each in constant time.
    fn principal(&self, token: &[u8]) -> Option<&str> {
        let hash = Sha256::digest(token);
        let mut found = None;
        for (known, principal) in &self.0 {
            if bool::from(known.ct_eq(hash.as_slice())) {
                found = Some(principal.as_str());
            }
        }
        found
    }

    /// The kernel as seen by whoever sent these headers.
    pub fn authenticate(&self, kernel: &Kernel, headers: &HeaderMap) -> Result<Handle, ApiError> {
        if let Some(value) = headers.get(AUTHORIZATION) {
            let name = value
                .as_bytes()
                .split_at_checked(b"Bearer ".len())
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case(b"Bearer "))
                .and_then(|(_, token)| self.principal(token))
                .ok_or(ApiError::Unauthorized)?;
            return Ok(kernel.handle(name)?);
        }
        match headers.get(PRINCIPAL_HEADER) {
            Some(name) if kernel.config().open_mode => {
                let name = name.to_str().map_err(|_| ApiError::Unauthorized)?;
                Ok(kernel.handle(name)?)
            }
            _ => Err(ApiError::Unauthorized),
        }
    }
}
