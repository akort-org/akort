//! What a row says about itself beyond its key: its import scope, marker id and the ids it references.

use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;

use crate::import::{IMPORT_THREAD_PREFIX, ImportedThreadScope, parse_imported_author};
use crate::staging::STAGED_BATCH_KIND;

/// Which lookup a reference serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum RefRole {
    Artifact,
    /// A text continuation held in a staged batch.
    Staged,
}

impl RefRole {
    /// `transcript_refs.ref_kind`.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::Staged => "staged",
        }
    }
}

/// Every stored column computed from a row's body; live writes and the 0020 backfill share it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Columns<'a> {
    pub ordinal: i64,
    pub marker_id: &'a str,
    pub import_scope: &'a str,
    pub refs: BTreeSet<(RefRole, &'a str)>,
}

impl<'a> Columns<'a> {
    pub(super) fn of(item: &'a v1::TranscriptItem) -> Result<Self, String> {
        let marker_id = marker_id(item);
        if marker_id == Some("") {
            let id = item.r#ref.as_ref().map_or("", |r| &r.id);
            tracing::warn!(%id, thread_id = %item.thread_id, "a marker row without a marker id is not listed as a marker");
        }
        Ok(Self {
            ordinal: stored_ordinal(item.ordinal)?,
            marker_id: marker_id.unwrap_or_default(),
            import_scope: match (&item.body, item_import_scope(item)) {
                (Some(Body::Text(text)), Some(_)) => &text.author_id,
                _ => "",
            },
            refs: references(item).collect(),
        })
    }
}

/// SQLite stores `i64`; an ordinal past it is refused, never clamped.
pub(super) fn stored_ordinal(ordinal: u64) -> Result<i64, String> {
    i64::try_from(ordinal).map_err(|_| format!("ordinal {ordinal} exceeds {}", i64::MAX))
}

fn marker_id(item: &v1::TranscriptItem) -> Option<&str> {
    match &item.body {
        Some(Body::Marker(marker)) => Some(&marker.marker_id),
        _ => None,
    }
}

#[doc(hidden)]
pub fn is_imported_thread(thread_id: &str) -> bool {
    thread_id.starts_with(IMPORT_THREAD_PREFIX)
}

/// The scrubbed import scope a text row carries, if it names the row's own thread.
#[doc(hidden)]
pub fn item_import_scope(item: &v1::TranscriptItem) -> Option<ImportedThreadScope> {
    let Some(Body::Text(text)) = item.body.as_ref() else {
        return None;
    };
    author_import_scope(&item.thread_id, &text.author_id)
}

/// The scope a raw `author_id` proves for a row of `thread_id`.
pub(super) fn author_import_scope(thread_id: &str, author_id: &str) -> Option<ImportedThreadScope> {
    let import_id = thread_id.strip_prefix(IMPORT_THREAD_PREFIX)?;
    let scope = parse_imported_author(author_id)?;
    (scope.scrubbed && scope.import_id == import_id).then_some(scope)
}

/// Every non-empty id `item` references; an attachment without an artifact ref counts under its own id.
fn references(item: &v1::TranscriptItem) -> impl Iterator<Item = (RefRole, &str)> {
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
