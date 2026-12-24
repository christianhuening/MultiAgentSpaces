//! Files that hold secrets.

use std::fs;
use std::io::Write;
use std::path::Path;

use crate::{Error, Result};

/// Writes a new file that only its owner may read (mode 0600). Never overwrites one.
pub fn create_private(path: &Path, contents: &[u8]) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).map_err(Error::io(path))?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(Error::io(path))
}

/// Creates a directory, with its parents, that only its owner may enter. One that exists is
/// left as it is.
pub fn create_private_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(Error::io(parent))?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path).map_err(Error::io(path))
}

/// Refuses a file that others than its owner may read or write.
pub fn check_private(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)
            .map_err(Error::io(path))?
            .permissions()
            .mode()
            & 0o777;
        if mode & 0o077 != 0 {
            return Err(Error::new(format!(
                "{} holds a secret but has mode {mode:04o}; run: chmod 600 {0}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// A new random token: 256 bits in hexadecimal.
pub fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| Error::new(format!("no randomness available: {e}")))?;
    Ok(hex::encode(bytes))
}
