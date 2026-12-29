//! Preflight, projection load and environment identity at open.

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use rusqlite::{Connection, params};
use tokio::sync::Notify;

use super::codec;
use super::flush::INTERNAL_SNAPSHOT_KEY;
use super::migrations::LATEST_SCHEMA_VERSION;
use super::scrub::schema_version_conn;
use super::store::Store;
use super::writer::Writer;
use crate::error::DaemonError;
use crate::state::DaemonState;

pub const DATABASE_FILE: &str = "akortd.sqlite3";

pub(super) fn load_state(conn: &Connection) -> Result<DaemonState, DaemonError> {
    let mut state = DaemonState::default();
    {
        let mut stmt = conn.prepare("SELECT kind, body FROM entities ORDER BY kind, id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(0)?;
            let body: Vec<u8> = row.get(1)?;
            state.tables.load_row(&kind, &body)?;
        }
    }
    {
        let mut stmt = conn.prepare("SELECT body FROM recovery_batches ORDER BY recovery_id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let body: Vec<u8> = row.get(0)?;
            state.tables.load_row("recovery_batches", &body)?;
        }
    }
    {
        let mut stmt =
            conn.prepare("SELECT body FROM recovery_leads ORDER BY recovery_id, lead_id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let body: Vec<u8> = row.get(0)?;
            state.tables.load_row("recovery_leads", &body)?;
        }
    }
    {
        let mut stmt = conn.prepare("SELECT body, codec FROM state_snapshots WHERE key = ?1")?;
        let mut rows = stmt.query([INTERNAL_SNAPSHOT_KEY])?;
        if let Some(row) = rows.next()? {
            let name = format_args!("state snapshot {INTERNAL_SNAPSHOT_KEY}");
            let stored = row.get_ref(0)?.as_bytes().map_err(rusqlite::Error::from)?;
            let body = codec::decode(&name, row.get(1)?, stored)?;
            state.internal =
                serde_json::from_slice(&body).map_err(|error| malformed(&name, &error))?;
        }
    }
    state.internal.pipelining =
        std::sync::Arc::new(crate::plan_engine::pipelining::store::load(conn)?);
    Ok(state)
}

/// Never passes the error's own text on: it can quote the snapshot, and preflight prints it.
fn malformed(row: &dyn Display, error: &serde_json::Error) -> DaemonError {
    let (category, line, column) = (error.classify(), error.line(), error.column());
    tracing::warn!(%row, ?category, line, column, "a stored snapshot is malformed");
    DaemonError::Corrupt(format!(
        "{row}: malformed JSON ({category:?}) at line {line} column {column}"
    ))
}

#[doc(hidden)]
pub struct OpenOptions<'a> {
    pub state_dir: &'a Path,
    pub environment_id: Option<&'a str>,
    pub clock: Arc<dyn crate::clock::Clock>,
    pub outbox_notify: Arc<Notify>,
    pub mesh: crate::mesh::MeshRuntime,
}

/// What a read-only preflight of a state database found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightReport {
    pub schema_version: u32,
    pub environment_id: Option<String>,
    pub head: u64,
}

/// A migrated, projection-loaded state database that has run no boot writer transaction yet.
#[doc(hidden)]
pub struct PreflightStore {
    pub(super) conn: Connection,
    pub(super) path: PathBuf,
    pub(super) environment_id: Option<String>,
    pub(super) existing: Option<(String, String)>,
    pub(super) head: u64,
    pub(super) state: DaemonState,
}

impl PreflightStore {
    /// `PRAGMA quick_check` plus schema and identity sanity; writes nothing.
    pub(crate) fn validate_health(&self) -> Result<PreflightReport, DaemonError> {
        let verdicts: Vec<String> = self
            .conn
            .prepare("PRAGMA quick_check")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        if verdicts.as_slice() != ["ok"] {
            return Err(DaemonError::Invalid(format!(
                "state database failed quick_check: {}",
                verdicts.join("; ")
            )));
        }
        let schema_version = schema_version_conn(&self.conn)?;
        if i64::from(schema_version) != LATEST_SCHEMA_VERSION {
            return Err(DaemonError::Invalid(format!(
                "state database is at schema {schema_version}, expected {LATEST_SCHEMA_VERSION}"
            )));
        }
        Ok(PreflightReport {
            schema_version,
            environment_id: self.existing.as_ref().map(|(env, _)| env.clone()),
            head: self.head,
        })
    }

    /// Resolves the environment identity, runs `prepare` and starts the writer: the boot half of [`Store::open`].
    pub(crate) fn finalize_open(
        self,
        runtime: StoreRuntime,
        prepare: impl FnOnce(&mut Writer) -> Result<(), DaemonError>,
    ) -> Result<Store, DaemonError> {
        let identity = match self.existing.clone() {
            Some(found) => found,
            None => {
                let env = self
                    .environment_id
                    .clone()
                    .unwrap_or_else(|| format!("env-{}", uuid::Uuid::now_v7()));
                let epoch = uuid::Uuid::now_v7().to_string();
                self.conn.execute(
                    "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
                    params![env, epoch, Utc::now().to_rfc3339()],
                )?;
                (env, epoch)
            }
        };
        Store::start(self, identity, runtime, prepare)
    }
}

/// The runtime handles a finalized [`Store`] wires into its writer.
pub(crate) struct StoreRuntime {
    pub clock: Arc<dyn crate::clock::Clock>,
    pub outbox_notify: Arc<Notify>,
    pub mesh: crate::mesh::MeshRuntime,
}

/// Migrates, loads and health-checks the existing database in `state_dir` without any boot write, then closes it.
pub fn preflight_state_dir(
    state_dir: &Path,
    environment_id: Option<&str>,
) -> Result<PreflightReport, DaemonError> {
    let db_path = state_dir.join(DATABASE_FILE);
    if !db_path.is_file() {
        return Err(DaemonError::Invalid(format!(
            "no state database at {}",
            db_path.display()
        )));
    }
    let preflight = Store::open_preflight(state_dir, environment_id)?;
    let report = preflight.validate_health()?;
    if report.environment_id.is_none() {
        return Err(DaemonError::Invalid(
            "state database has no environment identity".into(),
        ));
    }
    Ok(report)
}
