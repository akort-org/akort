//! Fixtures of the bridge-token and socket tests.

use std::path::{Path, PathBuf};

use super::{BRIDGE_PENDING_PREFIX, BridgeTokenRecord};
use crate::error::DaemonError;

#[doc(hidden)]
pub struct TempDir(pub PathBuf);

impl TempDir {
    #[doc(hidden)]
    pub fn new(label: &str) -> Self {
        // Socket paths must fit SUN_LEN (~108 bytes), so stay off a possibly deep $TMPDIR.
        let root = if cfg!(unix) {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let unique = uuid::Uuid::now_v7().simple().to_string();
        let path = root.join(format!("akipc-{label}-{}", &unique[20..]));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[doc(hidden)]
pub fn pending_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(|entry| entry.expect("entry").file_name().into_string().ok())
        .filter(|name| name.starts_with(BRIDGE_PENDING_PREFIX))
        .collect();
    names.sort();
    names
}

#[doc(hidden)]
pub fn meta_conn() -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    conn
}

#[doc(hidden)]
pub fn write_bridge_token(
    conn: &rusqlite::Connection,
    record: &BridgeTokenRecord,
) -> Result<(), DaemonError> {
    super::write_bridge_token(conn, record)
}
