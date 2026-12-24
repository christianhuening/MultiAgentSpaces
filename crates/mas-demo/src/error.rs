use std::io;
use std::path::Path;

use mas_core::SpaceError;
use mas_trust::TrustError;
use mas_vocab::{BlobError, GitError, IdentError, TreeError, VocabError};

/// Why the world could not be built or a move not be made.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DemoError {
    /// Reading or writing failed.
    #[error("{path}: {source}")]
    Io {
        /// The file or directory.
        path: String,
        /// The cause.
        source: io::Error,
    },
    /// The world has nothing of this name.
    #[error("no {what} {name:?} in the demo world")]
    Unknown {
        /// What was asked for.
        what: &'static str,
        /// The name.
        name: String,
    },
    /// The fixtures are not what this crate expects.
    #[error("unusable fixtures: {0}")]
    Fixtures(String),
    /// A file that [`DemoWorld::open`](crate::DemoWorld::open) needs is not what
    /// [`DemoWorld::create`](crate::DemoWorld::create) writes.
    #[error("{path} describes no usable world: {reason}")]
    World {
        /// The file.
        path: String,
        /// What is wrong with it.
        reason: String,
    },
    /// A signature, key or policy problem.
    #[error(transparent)]
    Trust(#[from] TrustError),
    /// A tuple could not be built or read, or the space refused it.
    #[error(transparent)]
    Vocab(#[from] VocabError),
    /// A git operation failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// A test directory could not be packed.
    #[error(transparent)]
    Tree(#[from] TreeError),
    /// The blob store failed.
    #[error(transparent)]
    Blob(#[from] BlobError),
    /// Not a valid identifier, for example a work directory whose path is not usable as a
    /// repository URL.
    #[error(transparent)]
    Ident(#[from] IdentError),
}

impl From<SpaceError> for DemoError {
    fn from(e: SpaceError) -> Self {
        DemoError::Vocab(e.into())
    }
}

impl DemoError {
    pub(crate) fn io(path: &Path) -> impl FnOnce(io::Error) -> DemoError + '_ {
        move |source| DemoError::Io {
            path: path.display().to_string(),
            source,
        }
    }

    pub(crate) fn world(path: &Path, reason: impl ToString) -> DemoError {
        DemoError::World {
            path: path.display().to_string(),
            reason: reason.to_string(),
        }
    }

    pub(crate) fn unknown(what: &'static str, name: &str) -> DemoError {
        DemoError::Unknown {
            what,
            name: name.to_owned(),
        }
    }
}
