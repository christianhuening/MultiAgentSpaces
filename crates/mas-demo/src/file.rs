//! What [`DemoWorld::create`](crate::DemoWorld::create) writes down for
//! [`DemoWorld::open`](crate::DemoWorld::open).

use std::fs;
use std::path::{Path, PathBuf};

use mas_core::Tuple;
use mas_trust::{KeyId, PublicKey};
use mas_vocab::CommitId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{DemoError, DemoOptions};

/// Changes with every change to [`WorldFile`].
pub(crate) const FORMAT: u32 = 1;

/// The file `world.json`. Contains no secrets.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorldFile {
    /// [`FORMAT`].
    pub(crate) format: u32,
    /// Where the world was created. The repositories' URLs contain this path.
    pub(crate) work_dir: PathBuf,
    pub(crate) options: DemoOptions,
    /// The directory with the scripted agents.
    pub(crate) agents: PathBuf,
    pub(crate) trust_policy: Tuple,
    pub(crate) realms: Vec<RealmFile>,
    pub(crate) kits: KitFiles,
    pub(crate) d0: String,
    /// The contract file at d1.
    pub(crate) new_contract: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RealmFile {
    pub(crate) realm: Tuple,
    pub(crate) head: CommitId,
    pub(crate) policy: Tuple,
    pub(crate) source_paths: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KitFiles {
    pub(crate) v1: Tuple,
    pub(crate) v2: Tuple,
    pub(crate) qty_removed: Tuple,
}

/// The file `keys/root.pub.json`: a key file without the secret.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PublicKeyFile {
    key_id: KeyId,
    public: PublicKey,
}

impl WorldFile {
    fn path(work_dir: &Path) -> PathBuf {
        work_dir.join("world.json")
    }

    /// Writes the file so that it is there completely or not at all.
    pub(crate) fn write(&self, work_dir: &Path) -> Result<(), DemoError> {
        let path = Self::path(work_dir);
        let new = work_dir.join("world.json.new");
        write(&new, self)?;
        fs::rename(&new, &path).map_err(DemoError::io(&path))
    }

    pub(crate) fn read(work_dir: &Path) -> Result<Self, DemoError> {
        let path = Self::path(work_dir);
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        // First, since a file of another format can differ in everything else.
        let Format { format } = read(&path)?;
        if format != FORMAT {
            let reason = format!("format {format} instead of {FORMAT}");
            return Err(DemoError::world(&path, reason));
        }
        read(&path)
    }
}

fn public_key_path(work_dir: &Path) -> PathBuf {
    work_dir.join("keys/root.pub.json")
}

pub(crate) fn write_public_key(work_dir: &Path, key: &PublicKey) -> Result<(), DemoError> {
    let file = PublicKeyFile {
        key_id: key.key_id(),
        public: key.clone(),
    };
    write(&public_key_path(work_dir), &file)
}

pub(crate) fn read_public_key(work_dir: &Path) -> Result<PublicKey, DemoError> {
    let path = public_key_path(work_dir);
    let file: PublicKeyFile = read(&path)?;
    if file.public.key_id() != file.key_id {
        let reason = "key id and public key do not belong together";
        return Err(DemoError::world(&path, reason));
    }
    Ok(file.public)
}

fn write(path: &Path, value: &impl Serialize) -> Result<(), DemoError> {
    let mut text = serde_json::to_string_pretty(value).map_err(|e| DemoError::world(path, e))?;
    text.push('\n');
    fs::write(path, text).map_err(DemoError::io(path))
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T, DemoError> {
    let text = fs::read(path).map_err(DemoError::io(path))?;
    serde_json::from_slice(&text).map_err(|e| DemoError::world(path, e))
}
