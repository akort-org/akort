//! Authorization answers that depend on transcript rows; a missing or failing reader always denies.

use std::cell::RefCell;
use std::collections::HashMap;

use akort_proto::v1;

use super::{
    ActorKind, BuiltInTool, Viewer, canonical_agent_mission, canonical_node_mission,
    canonical_thread_agent, mission_from_identifier, non_empty,
};
use crate::import::ImportedThreadScope;
use crate::staging::STAGED_BATCH_KIND;
use crate::state::{DaemonState, ref_id};
use crate::transcript::{ImportScope, Transcripts, is_imported_thread, item_import_scope};

/// Import scopes one viewer already read, by thread; failures are never kept.
#[derive(Default)]
pub(super) struct ImportMemo(RefCell<HashMap<String, ImportScope>>);

impl Viewer<'_> {
    /// `None` when the scope could not be read.
    fn import_scope(&self, thread_id: &str) -> Option<ImportScope> {
        if let Some(known) = self.imports.0.borrow().get(thread_id) {
            return Some(known.clone());
        }
        let scope = read_import_scope(self.transcripts, thread_id)?;
        let mut memo = self.imports.0.borrow_mut();
        memo.insert(thread_id.to_owned(), scope.clone());
        Some(scope)
    }
}

fn read_import_scope(transcripts: Option<Transcripts<'_>>, thread_id: &str) -> Option<ImportScope> {
    let Some(transcripts) = transcripts else {
        tracing::warn!(%thread_id, "no transcript reader; hiding an imported thread");
        return None;
    };
    transcripts
        .import_scope(thread_id)
        .inspect_err(|error| {
            tracing::warn!(%thread_id, %error, "import scope unreadable; hiding an imported thread");
        })
        .ok()
}

/// The creator and mission scope every row of an imported thread agrees on.
pub(super) fn verified_import_scope(
    transcripts: Option<Transcripts<'_>>,
    thread_id: &str,
) -> Option<ImportedThreadScope> {
    match read_import_scope(transcripts, thread_id)? {
        ImportScope::Verified(scope) => Some(scope),
        ImportScope::Empty | ImportScope::Hidden => None,
    }
}

pub(super) fn imported_thread_visible_to(viewer: &Viewer<'_>, thread_id: &str) -> bool {
    match viewer.import_scope(thread_id) {
        Some(ImportScope::Verified(scope)) => imported_scope_visible_to(viewer, &scope),
        Some(ImportScope::Empty | ImportScope::Hidden) | None => false,
    }
}

fn imported_scope_visible_to(viewer: &Viewer<'_>, scope: &ImportedThreadScope) -> bool {
    if !scope.scrubbed {
        return false;
    }
    match &viewer.actor.kind {
        ActorKind::Owner => true,
        ActorKind::Device => viewer.actor.principal == scope.creator,
        ActorKind::Agent { mission_id, .. } => {
            scope.mission_id.as_deref() == Some(mission_id.as_str())
                && viewer.has(BuiltInTool::SubtreeRead)
        }
        ActorKind::Bridge { .. } => false,
    }
}

/// `SyncEvents` gate for one event: its own import scope must be scrubbed and agree with the thread's rows.
#[doc(hidden)]
pub fn imported_transcript_item_visible_to(viewer: &Viewer<'_>, item: &v1::TranscriptItem) -> bool {
    if !is_imported_thread(&item.thread_id) {
        return true;
    }
    let Some(scope) = item_import_scope(item) else {
        return false;
    };
    let live = match viewer.import_scope(&item.thread_id) {
        // Its rows were removed with the import; the event speaks for itself.
        Some(ImportScope::Empty) => true,
        Some(ImportScope::Verified(live)) => live == scope,
        Some(ImportScope::Hidden) | None => false,
    };
    live && imported_scope_visible_to(viewer, &scope)
}

/// Rows that may link the artifact, or `None` when they could not be read.
fn artifact_candidates(
    transcripts: Option<Transcripts<'_>>,
    artifact_id: &str,
) -> Option<Vec<v1::TranscriptItem>> {
    let Some(transcripts) = transcripts else {
        tracing::warn!(%artifact_id, "no transcript reader; denying an artifact whose links are unknown");
        return None;
    };
    transcripts
        .artifact_candidates(artifact_id)
        .inspect_err(|error| {
            tracing::warn!(%artifact_id, %error, "artifact links unreadable; denying the artifact");
        })
        .ok()
}

/// Links that disagree on the mission, or a transcript that cannot be read, deny.
fn artifact_linked_to_mission(
    state: &DaemonState,
    transcripts: Option<Transcripts<'_>>,
    mission_id: &str,
    artifact_id: &str,
) -> bool {
    if artifact_id.is_empty() {
        return false;
    }
    artifact_candidates(transcripts, artifact_id)
        .is_some_and(|items| linked_through(state, &items, mission_id, artifact_id))
}

/// Whether the projection and `items`, which hold every row linking the artifact, link it to this mission alone.
fn linked_through(
    state: &DaemonState,
    items: &[v1::TranscriptItem],
    mission_id: &str,
    artifact_id: &str,
) -> bool {
    let mut matched = false;
    let mut record = |linked: Option<&str>| -> bool {
        match linked {
            Some(found) if found == mission_id => {
                matched = true;
                true
            }
            Some(_) => false,
            None => true,
        }
    };
    let artifact_ref = state
        .tables
        .artifacts
        .get(artifact_id)
        .and_then(|artifact| artifact.r#ref.as_ref());
    let matches_ref = |r: &Option<v1::Ref>| {
        r.as_ref().is_some_and(|v| {
            let kind_ok = matches!(v.kind.as_str(), "artifact" | "artifacts")
                || artifact_ref.is_some_and(|ar| !ar.kind.is_empty() && v.kind == ar.kind);
            let env_ok = match artifact_ref {
                Some(ar) if !ar.environment_id.is_empty() && !v.environment_id.is_empty() => {
                    v.environment_id == ar.environment_id
                }
                _ => true,
            };
            kind_ok && env_ok && v.kind != STAGED_BATCH_KIND && v.id == artifact_id
        })
    };

    for ms in state.tables.milestones.values() {
        if matches_ref(&ms.evidence_ref)
            && !record(canonical_node_mission(state, &ms.boundary_node_id))
        {
            return false;
        }
    }
    for ms in state.tables.tree_milestones.values() {
        if matches_ref(&ms.evidence_ref)
            && !record(canonical_agent_mission(state, &ms.root_agent_id))
        {
            return false;
        }
    }
    for item in items {
        let body_linked = match item.body.as_ref() {
            Some(v1::transcript_item::Body::Text(text)) => matches_ref(&text.continuation_ref),
            Some(v1::transcript_item::Body::Tool(tool)) => matches_ref(&tool.detail_ref),
            Some(v1::transcript_item::Body::Handoff(handoff)) => matches_ref(&handoff.artifact_ref),
            _ => false,
        };
        let attachment_linked = item.attachments.iter().any(|att| {
            att.artifact
                .as_ref()
                .map_or(att.id == artifact_id, |_| matches_ref(&att.artifact))
        });
        if body_linked || attachment_linked {
            let thread_mission = canonical_thread_agent(state, &item.thread_id)
                .and_then(|owner| canonical_agent_mission(state, owner));
            if !record(thread_mission) {
                return false;
            }
        }
    }
    for pin in state.tables.pins.values() {
        if matches_ref(&pin.checkpoint_ref)
            && !record(canonical_agent_mission(state, &pin.agent_id))
        {
            return false;
        }
    }
    for handoff in state.tables.handoffs.values() {
        if matches_ref(&handoff.checkpoint_ref)
            && !record((!handoff.mission_id.is_empty()).then_some(handoff.mission_id.as_str()))
        {
            return false;
        }
    }
    for req in state.tables.requests.values() {
        let linked_here = matches!(
            req.body.as_ref(),
            Some(v1::owner_request::Body::Approval(approval)) if matches_ref(&approval.detail_ref)
        );
        if linked_here {
            let req_mission = canonical_agent_mission(state, &req.source_id)
                .or_else(|| non_empty(req.source_mission_id.as_ref()));
            if !record(req_mission) {
                return false;
            }
        }
    }
    for meta in state.internal.nodes.values() {
        if meta
            .attestation
            .as_ref()
            .and_then(|att| att.artifact_ref.as_deref())
            == Some(artifact_id)
            && !record((!meta.mission_id.is_empty()).then_some(meta.mission_id.as_str()))
        {
            return false;
        }
    }
    matched
}

#[doc(hidden)]
pub fn artifact_readable_by_mission(
    state: &DaemonState,
    transcripts: Option<Transcripts<'_>>,
    mission_id: &str,
    agent_id: &str,
    artifact: &v1::Artifact,
) -> bool {
    if !agent_id.is_empty() && artifact.author_id == agent_id {
        return true;
    }
    if let Some(author_mission) = mission_from_identifier(state, &artifact.author_id) {
        return author_mission == mission_id;
    }
    let unattributed_author = artifact.author_id.is_empty()
        || matches!(artifact.author_id.as_str(), "owner" | "host")
        || state.rows::<v1::Device>().values().any(|device| {
            device.principal_id == artifact.author_id || ref_id(&device.r#ref) == artifact.author_id
        });
    if !unattributed_author {
        return false;
    }
    let artifact_id = ref_id(&artifact.r#ref);
    artifact_linked_to_mission(state, transcripts, mission_id, &artifact_id)
}

#[cfg(test)]
mod tests;
