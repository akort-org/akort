//! Private JSON files that belong to exact ids: the name is a digest of the ids, and the file repeats them.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use akort_mesh::canon;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::records::MobileError;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Keyed<O, T> {
    owner: O,
    content: T,
}

pub(crate) struct KeyedFile {
    path: PathBuf,
    owner: Vec<String>,
}

impl KeyedFile {
    pub(crate) fn new(dir: &Path, kind: &str, owner: &[&str]) -> Self {
        let mut framed = Vec::new();
        for id in owner {
            framed.extend((id.len() as u64).to_be_bytes());
            framed.extend(id.as_bytes());
        }
        let digest = canon::sha256(&framed);
        let key: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Self {
            path: dir.join(format!("{kind}__{key}.json")),
            owner: owner.iter().map(|&id| id.to_owned()).collect(),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The content, or `None` when there is no file; a file that names other ids is an error.
    pub(crate) fn read<T: DeserializeOwned>(&self) -> Result<Option<T>, MobileError> {
        let path = self.path.display();
        let raw = match fs::read(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error(format!("read {path}: {error}"))),
        };
        let stored: Keyed<Vec<String>, T> = serde_json::from_slice(&raw)
            .map_err(|error| storage_error(format!("decode {path}: {error}")))?;
        if stored.owner != self.owner {
            return Err(storage_error(format!(
                "{path} belongs to {:?}, not to {:?}; it is kept and not used",
                stored.owner, self.owner
            )));
        }
        Ok(Some(stored.content))
    }

    pub(crate) fn write<T: Serialize>(&self, content: &T) -> Result<(), MobileError> {
        let owner = &self.owner;
        let encoded = serde_json::to_vec(&Keyed { owner, content })
            .map_err(|error| storage_error(format!("encode {}: {error}", self.path.display())))?;
        write_atomic_private(&self.path, &encoded)
    }
}

fn storage_error(message: String) -> MobileError {
    MobileError::Storage { message }
}

/// Atomically writes `bytes` to `path` via a `0600` temp file, `sync_all`, rename, and parent dir sync.
fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), MobileError> {
    let parent = path.parent().ok_or_else(|| MobileError::Storage {
        message: format!("path {} has no parent directory", path.display()),
    })?;
    let tmp = parent.join(format!(".tmp-{}.json", Uuid::now_v7()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&tmp)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()));
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        return Err(MobileError::Storage {
            message: format!("write {}: {error}", tmp.display()),
        });
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(MobileError::Storage {
            message: format!("rename to {}: {error}", path.display()),
        });
    }
    #[cfg(unix)]
    {
        if let Err(error) = fs::File::open(parent).and_then(|dir| dir.sync_all()) {
            return Err(MobileError::Storage {
                message: format!("sync dir {}: {error}", parent.display()),
            });
        }
    }
    Ok(())
}
