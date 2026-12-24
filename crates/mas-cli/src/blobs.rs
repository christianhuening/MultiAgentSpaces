use async_trait::async_trait;
use mas_client::Client;
use mas_trust::Digest;
use mas_vocab::{BlobError, BlobStore};

/// The hub's blob store, for participants that do not share a disk with it.
///
/// What is fetched is held against the digest asked for, so the hub cannot pass off other
/// content.
#[derive(Debug, Clone)]
pub struct HttpBlobStore {
    client: Client,
}

impl HttpBlobStore {
    /// Uses the client's connection and token.
    pub fn new(client: Client) -> Self {
        HttpBlobStore { client }
    }

    async fn fetch(&self, digest: &Digest) -> Result<Option<Vec<u8>>, BlobError> {
        let found = self.client.get_blob(digest.as_str()).await;
        match found.map_err(|e| BlobError::Remote(e.to_string()))? {
            Some(bytes) if Digest::of_bytes(&bytes) == *digest => Ok(Some(bytes.into())),
            Some(_) => Err(BlobError::Corrupt(digest.clone())),
            None => Ok(None),
        }
    }
}

#[async_trait]
impl BlobStore for HttpBlobStore {
    async fn put(&self, bytes: &[u8]) -> Result<Digest, BlobError> {
        let digest = Digest::of_bytes(bytes);
        let stored = self.client.put_blob(bytes.to_vec()).await;
        match stored.map_err(|e| BlobError::Remote(e.to_string()))? {
            stored if stored == digest.as_str() => Ok(digest),
            stored => Err(BlobError::Remote(format!("stored {digest} as {stored}"))),
        }
    }

    async fn get(&self, digest: &Digest) -> Result<Vec<u8>, BlobError> {
        let found = self.fetch(digest).await?;
        found.ok_or_else(|| BlobError::NotFound(digest.clone()))
    }

    async fn contains(&self, digest: &Digest) -> Result<bool, BlobError> {
        Ok(self.fetch(digest).await?.is_some())
    }
}
