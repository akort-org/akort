//! Checksummed copies of the state database.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, params};

use super::scrub::checkpoint_truncate;
use crate::error::DaemonError;

/// SHA-256 hex digest of a file's bytes, streamed.
pub fn sha256_file_hex(path: &Path) -> Result<String, DaemonError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Fully checkpoints `db_path` (every other connection must be closed) and atomically writes a `VACUUM INTO` copy to `dest_path`, returning its SHA-256.
pub fn checkpoint_and_snapshot_db(db_path: &Path, dest_path: &Path) -> Result<String, DaemonError> {
    let dest_dir = dest_path
        .parent()
        .ok_or_else(|| DaemonError::Invalid("snapshot path has no parent directory".into()))?;
    let dest_name = dest_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| DaemonError::Invalid("snapshot path has no valid file name".into()))?;
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    checkpoint_truncate(&conn)?;
    let tmp = dest_dir.join(format!(".{dest_name}.tmp.{}", uuid::Uuid::now_v7()));
    let tmp_text = tmp
        .to_str()
        .ok_or_else(|| DaemonError::Invalid("snapshot path is not valid UTF-8".into()))?;
    let written = (|| -> Result<String, DaemonError> {
        conn.execute("VACUUM INTO ?1", params![tmp_text])?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.sync_all()?;
        drop(file);
        let digest = sha256_file_hex(&tmp)?;
        std::fs::rename(&tmp, dest_path)?;
        Ok(digest)
    })();
    drop(conn);
    match written {
        Ok(digest) => {
            crate::updater::stage::fsync_dir(dest_dir)?;
            Ok(digest)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(error)
        }
    }
}
