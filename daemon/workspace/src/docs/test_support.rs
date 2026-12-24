use std::path::Path;

use akort_proto::v1;
use rusqlite::Connection;

use crate::error::{DaemonError, Rejection};

#[doc(hidden)]
pub const LEAF_TOKEN_CAP: u64 = super::LEAF_TOKEN_CAP;

#[doc(hidden)]
pub fn doc_text(id: &str, kind: &str, owns: &str, body: &str) -> String {
    format!(
        "---\nid: {id}\nkind: {kind}\ntitle: Title {id}\nsummary: About {id}\nowns_paths: [{owns}]\ntags: [t]\nlast_verified_commit: \n---\n{body}"
    )
}

#[doc(hidden)]
pub fn sql_failed(error: rusqlite::Error) -> Rejection {
    super::sql_failed(error)
}

#[doc(hidden)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    super::sha256_hex(bytes)
}

#[doc(hidden)]
pub fn is_temp_name(name: &str) -> bool {
    super::is_temp_name(name)
}

/// The indexed row of one doc path.
#[derive(Debug)]
#[doc(hidden)]
pub struct IndexedRow {
    pub doc_id: String,
    pub revision: u64,
    pub sha256: String,
}

#[doc(hidden)]
pub fn row_by_path(
    sql: &Connection,
    project_id: &str,
    rel: &str,
) -> Result<Option<IndexedRow>, rusqlite::Error> {
    let row = super::row_by_path(sql, project_id, rel)?;
    Ok(row.map(|row| IndexedRow {
        doc_id: row.doc_id,
        revision: row.revision,
        sha256: row.sha256,
    }))
}

/// A doc that passed validation, ready to index.
#[doc(hidden)]
pub struct ValidDoc(super::ValidDoc);

#[doc(hidden)]
pub fn validate_doc(bytes: &[u8]) -> Option<ValidDoc> {
    super::validate_doc(bytes).ok().map(ValidDoc)
}

#[doc(hidden)]
pub fn write_index(
    sql: &Connection,
    project_id: &str,
    rel: &str,
    doc: &ValidDoc,
    revision: u64,
) -> Result<(), rusqlite::Error> {
    super::write_index(sql, project_id, rel, &doc.0, revision)
}

#[doc(hidden)]
pub fn refresh_stale(
    sql: &Connection,
    project_id: &str,
    root: &Path,
    head: &str,
) -> Result<u64, rusqlite::Error> {
    super::stale::refresh_stale(sql, project_id, root, head)
}

/// The prefix probes and SQLite VM steps of one counted query.
#[derive(Debug)]
#[doc(hidden)]
pub struct QueryWork {
    pub prefixes: usize,
    pub vm_steps: i64,
}

#[doc(hidden)]
pub fn docs_for_paths_counted(
    sql: &Connection,
    project_id: &str,
    paths: &[String],
    limit: usize,
) -> Result<(Vec<v1::DocMeta>, bool, QueryWork), DaemonError> {
    let (docs, truncated, work) = super::docs_for_paths_counted(sql, project_id, paths, limit)?;
    let (prefixes, vm_steps) = (work.prefixes, work.vm_steps);
    Ok((docs, truncated, QueryWork { prefixes, vm_steps }))
}
