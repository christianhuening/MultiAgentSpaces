use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ServerError, TokenEntry};

/// Everything needed to run a server.
///
/// ```toml
/// listen = "127.0.0.1:7117"
/// database = "space.sqlite"
/// blobs = "blobs"
///
/// [[tokens]]
/// principal = "ann-agent"
/// sha256 = "…"             # see token_hash
///
/// [limits]
/// max_wait_ms = 30000
///
/// [kernel]                 # mas_kernel::Config
/// space_id = "reference"
/// [[kernel.principals]]
/// name = "ann-agent"
/// role = "worker"
/// owner = "ann"
/// [[kernel.rules]]
/// role = "worker"
/// space = "dev"
/// kind = "*"
/// verbs = ["read", "claim"]
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Address to listen on; port 0 picks a free one.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// The kernel's SQLite file; created if missing.
    pub database: PathBuf,
    /// Directory of the blob store; created if missing.
    pub blobs: PathBuf,
    /// Who may connect.
    #[serde(default)]
    pub tokens: Vec<TokenEntry>,
    /// Limits on requests.
    #[serde(default)]
    pub limits: Limits,
    /// Space id, principals, rules, open mode and the kernel's own limits.
    pub kernel: mas_kernel::Config,
}

fn default_listen() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, 7117).into()
}

/// Limits on what a single HTTP request may cost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Longest wait of one request, whatever the client asks for.
    pub max_wait_ms: u64,
    /// Size of the JSON body of a request.
    pub max_request_bytes: usize,
    /// Size of a blob. Blobs are held in memory while they are transferred.
    pub max_blob_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_wait_ms: 30_000,
            max_request_bytes: 8 << 20,
            max_blob_bytes: 64 << 20,
        }
    }
}

impl Limits {
    pub(crate) fn validate(&self) -> Result<(), ServerError> {
        if self.max_wait_ms == 0 || self.max_request_bytes == 0 || self.max_blob_bytes == 0 {
            return Err(ServerError::Config("a limit is zero".into()));
        }
        Ok(())
    }
}

/// The number of the line a byte position is in, from 1.
fn line_of(text: &str, at: usize) -> usize {
    let before = text.bytes().take(at);
    before.filter(|b| *b == b'\n').count() + 1
}

/// Takes the string out of messages like `invalid type: string "x", expected a map`: it
/// may be a token in the wrong place, and errors end up in logs.
fn without_value(message: &str) -> String {
    match (message.find("string \""), message.rfind("\", expected ")) {
        (Some(start), Some(end)) if start < end => {
            format!("{}string{}", &message[..start], &message[end + 1..])
        }
        _ => message.to_owned(),
    }
}

impl ServerConfig {
    /// Reads a `.toml` or `.json` file. Relative paths in it are relative to the
    /// directory the file is in. Errors do not repeat strings from the file other than
    /// names of settings, so a token put there by mistake does not reach a log.
    pub fn load(path: impl AsRef<Path>) -> Result<ServerConfig, ServerError> {
        let path = path.as_ref();
        let shown = path.display();
        let text = std::fs::read_to_string(path)
            .map_err(ServerError::io(format!("cannot read {shown}")))?;
        let bad = |e: String| ServerError::Config(format!("{shown}: {e}"));
        let mut config: ServerConfig = match path.extension().and_then(|e| e.to_str()) {
            Some("toml") => toml::from_str(&text).map_err(|e| {
                // Not the error's own Display form, which quotes the line.
                let line = e.span().map(|s| line_of(&text, s.start));
                let line = line.map_or(String::new(), |n| format!(" at line {n}"));
                bad(format!("{}{line}", without_value(e.message())))
            })?,
            Some("json") => {
                serde_json::from_str(&text).map_err(|e| bad(without_value(&e.to_string())))?
            }
            _ => return Err(bad("the name must end in .toml or .json".into())),
        };
        if let Some(dir) = path.parent() {
            config.database = dir.join(&config.database);
            config.blobs = dir.join(&config.blobs);
        }
        Ok(config)
    }
}
