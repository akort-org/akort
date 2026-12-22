//! What a row says about itself beyond its key: its import scope and the ids it references.

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;

use crate::import::{IMPORT_THREAD_PREFIX, ImportedThreadScope, parse_imported_author};
use crate::staging::STAGED_BATCH_KIND;

/// Which lookup a reference serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefRole {
    Artifact,
    /// A text continuation held in a staged batch.
    Staged,
}

pub(crate) fn is_imported_thread(thread_id: &str) -> bool {
    thread_id.starts_with(IMPORT_THREAD_PREFIX)
}

/// The scrubbed import scope a text row carries, if it names the row's own thread.
pub(crate) fn item_import_scope(item: &v1::TranscriptItem) -> Option<ImportedThreadScope> {
    let import_id = item.thread_id.strip_prefix(IMPORT_THREAD_PREFIX)?;
    let Some(Body::Text(text)) = item.body.as_ref() else {
        return None;
    };
    let scope = parse_imported_author(&text.author_id)?;
    (scope.scrubbed && scope.import_id == import_id).then_some(scope)
}

/// Every non-empty id `item` references; an attachment without an artifact ref counts under its own id.
pub(super) fn references(item: &v1::TranscriptItem) -> impl Iterator<Item = (RefRole, &str)> {
    let body = match item.body.as_ref() {
        Some(Body::Text(text)) => text.continuation_ref.as_ref().map(|reference| {
            let staged = reference.kind == STAGED_BATCH_KIND;
            let role = if staged {
                RefRole::Staged
            } else {
                RefRole::Artifact
            };
            (role, reference.id.as_str())
        }),
        Some(Body::Tool(tool)) => artifact(tool.detail_ref.as_ref()),
        Some(Body::Handoff(handoff)) => artifact(handoff.artifact_ref.as_ref()),
        _ => None,
    };
    let attachments = item.attachments.iter().map(|attachment| {
        let id = attachment
            .artifact
            .as_ref()
            .map_or(&attachment.id, |artifact| &artifact.id);
        (RefRole::Artifact, id.as_str())
    });
    body.into_iter()
        .chain(attachments)
        .filter(|(_, id)| !id.is_empty())
}

fn artifact(reference: Option<&v1::Ref>) -> Option<(RefRole, &str)> {
    reference.map(|reference| (RefRole::Artifact, reference.id.as_str()))
}
