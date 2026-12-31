// SPDX-License-Identifier: AGPL-3.0-only
use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;
use tonic::Status;

use super::cache::digest_fields;
use super::scope::PreviewScope;
use super::work::StoredBlob;
use crate::daemon::{Actor, AkortDaemon};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowKind {
    Picture,
    Bundle,
}

impl RowKind {
    fn name(self) -> &'static str {
        match self {
            Self::Picture => "png",
            Self::Bundle => "src",
        }
    }

    fn media_type(self) -> &'static str {
        match self {
            Self::Picture => "image/png",
            Self::Bundle => "application/vnd.akort.design-bundle",
        }
    }
}

pub(super) struct NewRow {
    pub(super) id: String,
    media_type: &'static str,
    digest: String,
    size_bytes: u64,
    author_id: String,
}

impl NewRow {
    pub(super) fn new(
        kind: RowKind,
        blob: &StoredBlob,
        author: &str,
        scope: &PreviewScope,
    ) -> Self {
        let hex = digest_fields(&[
            author.as_bytes(),
            scope.mission_id.as_deref().unwrap_or_default().as_bytes(),
            scope.project_id.as_deref().unwrap_or_default().as_bytes(),
            kind.name().as_bytes(),
            blob.sha256.as_bytes(),
        ]);
        Self {
            id: format!("design-{}-{hex}", kind.name()),
            media_type: kind.media_type(),
            digest: format!("sha256:{}", blob.sha256),
            size_bytes: blob.size_bytes,
            author_id: author.to_owned(),
        }
    }

    pub(super) fn matches(&self, row: &v1::Artifact) -> bool {
        row.author_id == self.author_id
            && row.media_type == self.media_type
            && row.digest == self.digest
    }
}

/// Who may fetch the rows of a preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Audience {
    /// The mission the preview was asked for, else the caller.
    Scope,
    /// The caller alone: the source may be attached in several missions, and then no agent may read it.
    CallerOnly,
}

impl Audience {
    pub(super) fn of(request: &v1::RenderDesignPreviewRequest) -> Self {
        use v1::render_design_preview_request::Source;
        match request.source {
            Some(Source::Attachment(_)) => Self::CallerOnly,
            Some(Source::InlineSource(_) | Source::WorkspacePath(_)) | None => Self::Scope,
        }
    }
}

/// Decides who may fetch the rows: a mission's agents see what `mission:<id>` wrote.
pub(super) fn author(actor: &Actor, scope: &PreviewScope, audience: Audience) -> String {
    if audience == Audience::CallerOnly {
        return actor.principal.clone();
    }
    match (&actor.kind, scope.mission_id.as_deref()) {
        (ActorKind::Agent { mission_id, .. }, _) => format!("mission:{mission_id}"),
        (_, Some(mission_id)) => format!("mission:{mission_id}"),
        _ => actor.principal.clone(),
    }
}

/// Writes the missing rows in one transaction, or none if an existing one says something else.
pub(super) async fn register(daemon: &AkortDaemon, rows: Vec<NewRow>) -> Result<(), Status> {
    let conflict = daemon
        .host(move |tx| {
            let mut missing = Vec::new();
            for row in rows {
                match tx.get::<v1::Artifact>(&row.id) {
                    None => missing.push(row),
                    Some(held) if row.matches(held) => {}
                    Some(_) => return Ok(Some(row.id)),
                }
            }
            for row in missing {
                tx.put(v1::Artifact {
                    r#ref: Some(tx.make_ref("artifacts", &row.id, 1)),
                    source_revision: format!("design-preview:{}", row.id),
                    digest: row.digest,
                    media_type: row.media_type.to_owned(),
                    size_bytes: row.size_bytes,
                    author_id: row.author_id,
                });
            }
            Ok(None)
        })
        .await?
        .map_err(crate::error::issue_status)?;
    if let Some(id) = conflict {
        tracing::error!(%id, "artifact row has another author, media type or digest");
        return Err(Status::internal(format!(
            "artifact {id} exists with another author, media type or digest"
        )));
    }
    Ok(())
}
