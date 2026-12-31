use crate::error::DaemonError;
use crate::storage::read_meta;

pub const IMPORT_THREAD_PREFIX: &str = "import-";
pub(crate) const IMPORT_AUTHOR_PREFIX: &str = "import:v1:";

/// Canonical scope metadata carried by every scrubbed imported session `TranscriptItem`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportedThreadScope {
    pub import_id: String,
    pub creator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<String>,
    pub scrubbed: bool,
}

pub fn encode_imported_author(scope: &ImportedThreadScope) -> String {
    let json = serde_json::to_string(scope).unwrap_or_default();
    format!("{IMPORT_AUTHOR_PREFIX}{json}")
}

pub fn parse_imported_author(author_id: &str) -> Option<ImportedThreadScope> {
    let raw = author_id.strip_prefix(IMPORT_AUTHOR_PREFIX)?;
    let scope: ImportedThreadScope = serde_json::from_str(raw).ok()?;
    if scope.import_id.is_empty()
        || scope.creator.is_empty()
        || scope.mission_id.as_deref().is_some_and(str::is_empty)
    {
        return None;
    }
    Some(scope)
}

/// Which import created a thread or project, and for whom; stored in `meta` under [`import_origin_key`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportOrigin {
    pub import_id: String,
    pub creator: String,
}

/// The `meta` key of the origin of the row `id` of `kind`, `missions` or `projects`.
pub fn import_origin_key(kind: &str, id: &str) -> String {
    format!("import_origin:{kind}/{id}")
}

/// The `meta` value [`read_import_origin`] reads back.
pub fn encode_import_origin(origin: &ImportOrigin) -> Result<String, DaemonError> {
    Ok(serde_json::to_string(origin)?)
}

/// The import that created the row `id` of `kind`, `None` when none did; an unreadable origin is an error.
pub fn read_import_origin(
    conn: &rusqlite::Connection,
    kind: &str,
    id: &str,
) -> Result<Option<ImportOrigin>, DaemonError> {
    let key = import_origin_key(kind, id);
    let Some(value) = read_meta(conn, &key)? else {
        return Ok(None);
    };
    let origin: ImportOrigin = serde_json::from_str(&value)?;
    if origin.import_id.is_empty() || origin.creator.is_empty() {
        return Err(DaemonError::Corrupt(format!(
            "{key} names no import or creator"
        )));
    }
    Ok(Some(origin))
}
