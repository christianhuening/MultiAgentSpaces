//! Content-addressed storage for what is too large for a tuple.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use mas_trust::Digest;

/// Why a blob operation failed.
#[derive(Debug, thiserror::Error)]
pub enum BlobError {
    /// There is no such blob.
    #[error("blob {0} not found")]
    NotFound(Digest),
    /// The stored bytes are not the ones that were put.
    #[error("blob {0} is corrupt")]
    Corrupt(Digest),
    /// The store failed.
    #[error("blob store: {0}")]
    Io(#[from] io::Error),
    /// A remote store cannot be reached or refused the request.
    #[error("blob store: {0}")]
    Remote(String),
}

/// Stores bytes under their digest. A [`Digest`] is valid by construction, so a store
/// never sees a malformed one.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Stores bytes. Storing them again is harmless.
    async fn put(&self, bytes: &[u8]) -> Result<Digest, BlobError>;

    /// Reads a blob. What is returned has the digest asked for.
    async fn get(&self, digest: &Digest) -> Result<Vec<u8>, BlobError>;

    /// Whether the blob is there. Says nothing about corruption.
    async fn contains(&self, digest: &Digest) -> Result<bool, BlobError>;
}

#[async_trait]
impl<S: BlobStore + ?Sized> BlobStore for Arc<S> {
    async fn put(&self, bytes: &[u8]) -> Result<Digest, BlobError> {
        (**self).put(bytes).await
    }
    async fn get(&self, digest: &Digest) -> Result<Vec<u8>, BlobError> {
        (**self).get(digest).await
    }
    async fn contains(&self, digest: &Digest) -> Result<bool, BlobError> {
        (**self).contains(digest).await
    }
}

/// Blobs as files `<root>/sha256/<first two digits>/<hex>`.
#[derive(Debug, Clone)]
pub struct FsBlobStore {
    root: PathBuf,
}

impl FsBlobStore {
    /// Opens a store, creating the directory if need be.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, BlobError> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        Ok(FsBlobStore { root })
    }

    fn path(&self, digest: &Digest) -> PathBuf {
        let hex = digest.hex();
        self.root.join("sha256").join(&hex[..2]).join(hex)
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(io::Error::other)?
}

/// Writes to a temporary file in the same directory and renames it into place, so that a
/// blob is there completely or not at all.
fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("blob path has no parent"))?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // The rename itself must survive a crash too.
    std::fs::File::open(dir)?.sync_all()
}

#[async_trait]
impl BlobStore for FsBlobStore {
    async fn put(&self, bytes: &[u8]) -> Result<Digest, BlobError> {
        let digest = Digest::of_bytes(bytes);
        let (path, bytes) = (self.path(&digest), bytes.to_vec());
        blocking(move || {
            // Comparing, rather than looking only for the file, repairs a corrupt blob.
            if std::fs::read(&path).is_ok_and(|old| old == bytes) {
                return Ok(());
            }
            write_atomically(&path, &bytes)
        })
        .await?;
        Ok(digest)
    }

    async fn get(&self, digest: &Digest) -> Result<Vec<u8>, BlobError> {
        let path = self.path(digest);
        match blocking(move || std::fs::read(path)).await {
            Ok(bytes) if Digest::of_bytes(&bytes) == *digest => Ok(bytes),
            Ok(_) => Err(BlobError::Corrupt(digest.clone())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(BlobError::NotFound(digest.clone()))
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn contains(&self, digest: &Digest) -> Result<bool, BlobError> {
        let path = self.path(digest);
        Ok(blocking(move || path.try_exists()).await?)
    }
}

/// Blobs in memory, for tests.
#[derive(Debug, Default)]
pub struct MemBlobStore {
    blobs: Mutex<HashMap<Digest, Vec<u8>>>,
}

impl MemBlobStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Digest, Vec<u8>>> {
        // A panic elsewhere cannot leave the map half-changed.
        self.blobs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl BlobStore for MemBlobStore {
    async fn put(&self, bytes: &[u8]) -> Result<Digest, BlobError> {
        let digest = Digest::of_bytes(bytes);
        self.lock().insert(digest.clone(), bytes.to_vec());
        Ok(digest)
    }

    async fn get(&self, digest: &Digest) -> Result<Vec<u8>, BlobError> {
        self.lock()
            .get(digest)
            .cloned()
            .ok_or_else(|| BlobError::NotFound(digest.clone()))
    }

    async fn contains(&self, digest: &Digest) -> Result<bool, BlobError> {
        Ok(self.lock().contains_key(digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn round_trip(store: &dyn BlobStore) {
        let digest = store.put(b"hello").await.unwrap();
        assert_eq!(digest, Digest::of_bytes("hello"));
        assert_eq!(store.put(b"hello").await.unwrap(), digest);
        assert_eq!(store.get(&digest).await.unwrap(), b"hello");
        assert!(store.contains(&digest).await.unwrap());

        let other = Digest::of_bytes("other");
        assert!(!store.contains(&other).await.unwrap());
        assert!(matches!(store.get(&other).await, Err(BlobError::NotFound(d)) if d == other));

        let empty = store.put(b"").await.unwrap();
        assert_eq!(store.get(&empty).await.unwrap(), b"");
    }

    #[tokio::test]
    async fn both_stores_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        round_trip(&FsBlobStore::open(dir.path().join("blobs")).unwrap()).await;
        round_trip(&MemBlobStore::new()).await;
    }

    #[tokio::test]
    async fn corruption_is_detected_and_repaired_by_putting_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBlobStore::open(dir.path()).unwrap();
        let digest = store.put(b"hello").await.unwrap();
        std::fs::write(store.path(&digest), b"hellO").unwrap();
        assert!(matches!(
            store.get(&digest).await,
            Err(BlobError::Corrupt(d)) if d == digest
        ));
        store.put(b"hello").await.unwrap();
        assert_eq!(store.get(&digest).await.unwrap(), b"hello");
        // No temporary files are left behind.
        let files = std::fs::read_dir(store.path(&digest).parent().unwrap()).unwrap();
        assert_eq!(files.count(), 1);
    }

    #[test]
    fn malformed_digests_cannot_reach_a_store() {
        for bad in ["sha256:../../etc/passwd", "sha256:", "../x", "md5:00"] {
            assert!(bad.parse::<Digest>().is_err(), "{bad}");
        }
    }
}
