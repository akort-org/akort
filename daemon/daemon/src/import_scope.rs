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
