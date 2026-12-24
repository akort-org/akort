#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocKind {
    Invariant,
    Background,
}

/// One project doc whose `owns_paths` match the session's files: a pointer, never a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocHint {
    pub id: String,
    pub summary: String,
    pub kind: DocKind,
}

/// Seam for `matching_doc_ids`; project docs persistence lands in Wave 3C.
pub trait DocHintSource: Send + Sync {
    fn matching_doc_ids(&self, agent_id: &str, files: &[String]) -> Vec<DocHint>;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoDocHints;

impl DocHintSource for NoDocHints {
    fn matching_doc_ids(&self, _agent_id: &str, _files: &[String]) -> Vec<DocHint> {
        Vec::new()
    }
}
