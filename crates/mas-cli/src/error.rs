use std::path::Path;

use mas_core::SpaceError;

/// What a command fails with. The text is meant for the person at the terminal and never
/// contains a token or a private key.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Anything that is explained by its message alone.
    #[error("{0}")]
    Other(String),
    /// A file could not be used.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: String,
        /// The cause.
        source: std::io::Error,
    },
    /// The space refused or failed an operation.
    #[error(transparent)]
    Space(#[from] SpaceError),
    /// A tuple could not be written or read.
    #[error(transparent)]
    Vocab(#[from] mas_vocab::VocabError),
    /// A key, signature or statement is unusable.
    #[error(transparent)]
    Trust(#[from] mas_trust::TrustError),
    /// The blob store failed.
    #[error(transparent)]
    Blob(#[from] mas_vocab::BlobError),
    /// A repository could not be used.
    #[error(transparent)]
    Git(#[from] mas_vocab::GitError),
    /// The demo world is unusable.
    #[error(transparent)]
    World(#[from] mas_demo::DemoError),
    /// The hub does not start or stop.
    #[error(transparent)]
    Server(#[from] mas_server::ServerError),
    /// The worker cannot go on.
    #[error(transparent)]
    Worker(#[from] mas_worker::WorkerError),
    /// The merge actor cannot go on.
    #[error(transparent)]
    Merge(#[from] mas_merge::MergeError),
    /// The bridge to GitHub cannot go on.
    #[error(transparent)]
    Bridge(#[from] mas_github::BridgeError),
    /// The runner cannot be set up.
    #[error(transparent)]
    Runner(#[from] mas_runner::RunnerError),
    /// It is not known what some tests do.
    #[error(transparent)]
    Trial(#[from] mas_runner::TrialError),
    /// The agent's harness cannot be set up.
    #[error(transparent)]
    Harness(#[from] mas_harness::HarnessError),
}

/// Result of everything in this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// An error that is only a message.
    pub fn new(message: impl Into<String>) -> Self {
        Error::Other(message.into())
    }

    pub(crate) fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error {
        let path = path.display().to_string();
        move |source| Error::Io { path, source }
    }

    /// Whether the hub could not be reached, so that trying again may help.
    pub fn is_unavailable(&self) -> bool {
        use mas_vocab::VocabError;
        matches!(
            self,
            Error::Space(SpaceError::Unavailable { .. })
                | Error::Vocab(VocabError::Space(SpaceError::Unavailable { .. }))
        )
    }

    /// Whether the hub did not accept the token.
    pub fn is_refused(&self) -> bool {
        use mas_vocab::VocabError;
        matches!(
            self,
            Error::Space(SpaceError::UnknownPrincipal { .. })
                | Error::Vocab(VocabError::Space(SpaceError::UnknownPrincipal { .. }))
        )
    }
}
