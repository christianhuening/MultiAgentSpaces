use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Content-addressed bytes in a directory. The blob `sha256:<hex>` is the file
/// `sha256/<first two digits>/<hex>`, the layout of the file store in `mas-vocab`.
#[derive(Debug, Clone)]
pub struct BlobDir(PathBuf);

/// The file name for a digest. Only `sha256:` and 64 lowercase hexadecimal digits are
/// accepted, so a digest can never name anything outside the directory.
fn file_name(digest: &str) -> Option<&str> {
    let hex = digest.strip_prefix("sha256:")?;
    let ok = hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ok.then_some(hex)
}

/// Begins the name of a file whose content is still being written.
const UNFINISHED: &str = ".incoming-";

fn error(kind: ErrorKind, text: String) -> std::io::Error {
    std::io::Error::new(kind, text)
}

/// Makes the names in a directory survive a power failure.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    // The parent of a relative name without a slash is the empty path.
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    std::fs::File::open(dir)?.sync_all()
}

/// Like [`std::fs::create_dir_all`], but the new directories survive a power failure.
fn create_dirs(dir: &Path) -> std::io::Result<()> {
    let is_missing = |d: &&Path| !d.as_os_str().is_empty() && !d.exists();
    let missing: Vec<&Path> = dir.ancestors().take_while(is_missing).collect();
    std::fs::create_dir_all(dir)?;
    missing
        .iter()
        .filter_map(|d| d.parent())
        .try_for_each(sync_dir)
}

impl BlobDir {
    /// Uses a directory, creating it if necessary.
    pub fn open(dir: impl Into<PathBuf>) -> std::io::Result<BlobDir> {
        let dir = dir.into();
        create_dirs(&dir)?;
        Ok(BlobDir(dir))
    }

    /// Removes the files that a server left behind when it was killed while it stored them.
    /// For the start of a server: should another process be storing a blob in the directory
    /// at this moment, that would fail, though never leave a damaged blob.
    pub fn remove_unfinished(&self) -> std::io::Result<()> {
        let shards = match std::fs::read_dir(self.0.join("sha256")) {
            Ok(shards) => shards,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        for shard in shards {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for file in std::fs::read_dir(shard.path())? {
                let file = file?;
                if file.file_name().to_string_lossy().starts_with(UNFINISHED) {
                    std::fs::remove_file(file.path())?;
                }
            }
        }
        Ok(())
    }

    /// Where the blobs are.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The directory for a name accepted by [`file_name`].
    fn shard(&self, hex: &str) -> PathBuf {
        self.0.join("sha256").join(&hex[..2])
    }

    /// Whether this is a well-formed digest.
    pub fn is_digest(digest: &str) -> bool {
        file_name(digest).is_some()
    }

    /// Stores bytes and returns their digest. The file appears complete or not at all,
    /// and once this returns it survives a power failure.
    /// Storing what is already there replaces it, which repairs a damaged file.
    pub fn put(&self, data: &[u8]) -> std::io::Result<String> {
        let hex = hex::encode(Sha256::digest(data));
        let dir = self.shard(&hex);
        std::fs::create_dir_all(&dir)?;
        let mut file = tempfile::Builder::new()
            .prefix(UNFINISHED)
            .tempfile_in(&dir)?;
        file.write_all(data)?;
        file.as_file().sync_all()?;
        file.persist(dir.join(&hex)).map_err(|e| e.error)?;
        // Up to the root and always: whoever has just created one of the directories may
        // not have got round to syncing it yet.
        for dir in dir.ancestors().take(3) {
            sync_dir(dir)?;
        }
        Ok(format!("sha256:{hex}"))
    }

    /// Reads a blob; `None` if there is none with this digest. The content is hashed
    /// again on every read, and a file that does not match its name is an error.
    pub fn get(&self, digest: &str) -> std::io::Result<Option<Vec<u8>>> {
        let hex = file_name(digest)
            .ok_or_else(|| error(ErrorKind::InvalidInput, "malformed digest".into()))?;
        let data = match std::fs::read(self.shard(hex).join(hex)) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if hex::encode(Sha256::digest(&data)) != hex {
            return Err(error(
                ErrorKind::InvalidData,
                format!("the stored content of {digest} is damaged"),
            ));
        }
        Ok(Some(data))
    }
}
