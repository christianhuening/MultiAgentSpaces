use std::path::PathBuf;

/// Why a run could not be started.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HarnessError {
    /// The harness configuration cannot serve this brief.
    #[error("harness configuration: {0}")]
    Config(String),
    /// The environment variable that should hold the API key is unset or empty.
    #[error("environment variable {var} must hold an API key for this billing path")]
    MissingCredential {
        /// Name of the variable. Its value is never reported.
        var: String,
    },
    /// The workspace is not a usable directory.
    #[error("workspace {path}: {source}")]
    Workspace {
        /// The workspace as given.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The configured program could not be started.
    #[error("cannot start {program}: {source}")]
    Spawn {
        /// The program as configured.
        program: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
}

/// Shortens `text` to at most `max` bytes on a character boundary.
pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_on_char_boundary() {
        assert_eq!(clip("aé", 2), "a… [truncated]");
        assert_eq!(clip("aé", 3), "aé");
    }
}
