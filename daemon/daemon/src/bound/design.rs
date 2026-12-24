use std::ffi::OsStr;
use std::path::Path;

use akort_proto::v1;
use akort_proto::v1::render_design_preview_request::Source;
use tonic::Status;

use crate::authz::{ActorKind, ReadScope};
use crate::daemon::{Actor, AkortDaemon};
use crate::design::akd_bridge::config::PreviewScope;
use crate::design::akd_bridge::exec::scoped_artifact_id;
use crate::design::akd_bridge::workspace::{
    MAX_INLINE_BYTES, PreparedSource, SourceKind, inv, non_empty, read_jailed_workspace_source,
    validate_rel_path,
};

pub(crate) async fn register_preview_artifact_row(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: &PreviewScope,
    png_sha256: &str,
    size_bytes: u64,
) -> Result<String, Status> {
    let id = scoped_artifact_id(scope, png_sha256);
    let author_id = match (&actor.kind, scope.mission_id.as_deref()) {
        (ActorKind::Agent { mission_id, .. }, _) => format!("mission:{mission_id}"),
        (_, Some(mid)) if !mid.is_empty() => format!("mission:{mid}"),
        _ => actor.principal.clone(),
    };
    let (row_id, digest, rev) = (
        id.clone(),
        format!("sha256:{png_sha256}"),
        format!("akd-preview:{id}"),
    );
    daemon
        .host(move |tx| {
            if tx.get::<v1::Artifact>(&row_id).is_none() {
                tx.put(v1::Artifact {
                    r#ref: Some(tx.make_ref("artifacts", &row_id, 1)),
                    source_revision: rev,
                    digest,
                    media_type: "image/png".to_owned(),
                    size_bytes,
                    author_id,
                });
            }
            Ok(())
        })
        .await?
        .map_err(crate::error::issue_status)?;
    Ok(id)
}

pub(crate) async fn prepare_source(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: &PreviewScope,
    req: &v1::RenderDesignPreviewRequest,
    max_snapshot_files: usize,
    max_snapshot_bytes: usize,
) -> Result<PreparedSource, Status> {
    let source = req
        .source
        .as_ref()
        .ok_or_else(|| inv("source is required"))?;
    match source {
        Source::InlineSource(src) => {
            if src.is_empty() || src.len() > MAX_INLINE_BYTES || src.as_bytes().contains(&0) {
                return Err(inv("inline_source must be 1..=524288 bytes without NUL"));
            }
            Ok(PreparedSource {
                kind: SourceKind::Inline,
                bytes: src.as_bytes().to_vec(),
                title: non_empty(&req.title, "Inline Design"),
                cacheable: true,
                unavailable_reason: None,
            })
        }
        Source::WorkspacePath(rel) => {
            let (segs, is_fig) = validate_rel_path(rel)?;
            let pid = match scope
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(pid) => pid,
                None if matches!(actor.kind, ActorKind::Agent { .. }) => {
                    return Err(Status::permission_denied("mission has no bound project"));
                }
                None => return Err(inv("project_id is required")),
            };
            let pid_owned = pid.to_owned();
            let mid_owned = scope.mission_id.clone();
            let workspaces = daemon.workspaces().cloned();
            let state_dir = daemon.state_dir().to_path_buf();
            let read_scope = ReadScope::Artifacts {
                artifact_id: None,
                mission_id: mid_owned.clone(),
            };
            let root = daemon
                .read_state_and_sql_authorized(actor, read_scope, move |state, sql| {
                    Ok(
                        crate::harness::workspace::resolve_mission_or_project_workspace(
                            state,
                            Some(sql),
                            workspaces.as_deref(),
                            Some(state_dir.as_path()),
                            &pid_owned,
                            mid_owned.as_deref(),
                        ),
                    )
                })
                .await?
                .map_err(|err| Status::failed_precondition(err.to_string()))?
                .cwd;
            let segs: Vec<String> = segs.into_iter().map(str::to_owned).collect();
            let rel_owned = rel.clone();
            let title = non_empty(
                &req.title,
                Path::new(rel)
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .unwrap_or("Design Preview"),
            );
            tokio::task::spawn_blocking(move || {
                read_jailed_workspace_source(
                    &root,
                    &segs,
                    rel_owned,
                    is_fig,
                    title,
                    max_snapshot_files,
                    max_snapshot_bytes,
                )
            })
            .await
            .map_err(|_| Status::internal("workspace read worker aborted"))?
        }
    }
}
