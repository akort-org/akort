use std::sync::Arc;

use akort_proto::v1;
use rusqlite::Connection;

use crate::daemon::AkortDaemon;
use crate::docs::{FOR_FILES_CAP, docs_for_paths, project_for_agent};
use crate::mcp::preamble::{DocHint, DocHintSource, DocKind};

/// Turn-1 doc hints from the docs index.
pub struct DocHints {
    daemon: Arc<AkortDaemon>,
    reader: parking_lot::Mutex<Option<Connection>>,
}

impl DocHints {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            daemon,
            reader: parking_lot::Mutex::new(None),
        }
    }

    fn query(
        &self,
        project_id: &str,
        files: &[String],
    ) -> Result<Vec<DocHint>, crate::error::DaemonError> {
        let mut reader = self.reader.lock();
        if reader.is_none() {
            let conn = Connection::open_with_flags(
                self.daemon.database_path(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.busy_timeout(std::time::Duration::from_millis(250))?;
            *reader = Some(conn);
        }
        let Some(conn) = reader.as_ref() else {
            return Ok(Vec::new());
        };
        let (rows, _) = docs_for_paths(conn, project_id, files, FOR_FILES_CAP)?;
        Ok(rows
            .into_iter()
            .map(|meta| DocHint {
                kind: if meta.kind == Some(v1::DocKind::Invariant as i32) {
                    DocKind::Invariant
                } else {
                    DocKind::Background
                },
                id: meta.id,
                summary: meta.summary,
            })
            .collect())
    }
}

impl DocHintSource for DocHints {
    /// Metadata only: prefix matches on `files`, or the project's invariant docs when `files` is empty.
    fn matching_doc_ids(&self, agent_id: &str, files: &[String]) -> Vec<DocHint> {
        let Some(project) = self.daemon.read(|state| project_for_agent(state, agent_id)) else {
            return Vec::new();
        };
        self.query(&project, files).unwrap_or_else(|error| {
            tracing::warn!(%error, agent_id, "doc hints unavailable");
            Vec::new()
        })
    }
}
