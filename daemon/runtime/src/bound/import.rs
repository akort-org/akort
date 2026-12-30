use std::collections::BTreeMap;

use akort_daemon_import::import::source::SourceKind;
use akort_daemon_import::import::store::State;
use akort_daemon_import::import::{
    Admitted, MANIFESTS, MAX_MIGRATED_THREAD_MESSAGES, classify_workspace, source, store,
};
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{invalid, issue, not_found, revision_conflict, unsupported};

pub(crate) async fn admit_preview(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::PreviewImportRequest,
) -> Admitted {
    let source = request.source_ref.clone();
    let Some(kind) = source.as_ref().and_then(|s| SourceKind::parse(&s.kind)) else {
        return Admitted::err(invalid());
    };
    let raw = source.map(|s| s.id).unwrap_or_default();
    scan_off_writer(daemon, actor, kind, raw).await
}

pub(crate) async fn admit_stage(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::StageImportRequest,
) -> Admitted {
    rescan(daemon, actor, request.manifest_ref.as_ref()).await
}

pub(crate) async fn admit_commit(
    daemon: &AkortDaemon,
    actor: &Actor,
    request: &v1::CommitImportRequest,
) -> Admitted {
    let Some(id) = request
        .manifest_ref
        .as_ref()
        .filter(|r| r.kind == MANIFESTS && !r.id.is_empty())
        .map(|r| r.id.clone())
    else {
        return Admitted::err(invalid());
    };
    if matches!(
        actor.kind,
        akort_daemon_authz::authz::ActorKind::Agent { .. }
    ) {
        return Admitted::err(issue(IssueCode::PermissionDenied));
    }
    let principal = actor.principal.clone();
    let loaded = daemon
        .store
        .read_sql(move |sql| Ok(store::load(sql, &id, &principal).ok()))
        .await;
    let row = match loaded {
        Ok(Some(row)) => row,
        Ok(None) => return Admitted::err(not_found()),
        Err(_) => return Admitted::err(unsupported()),
    };
    if row.state != State::Staged {
        return Admitted::err(revision_conflict(row.record.revision()));
    }
    if !row.kind.is_snapshot() {
        return scan_off_writer(daemon, actor, row.kind, row.path).await;
    }
    let selected_thread_paths: Vec<String> = row
        .record
        .items
        .iter()
        .filter(|item| {
            item.item_kind.as_deref() == Some("thread")
                && item.selected != Some(false)
                && item.disposition != Some(v1::ImportItemDisposition::Skipped as i32)
        })
        .map(|item| item.source_path.clone())
        .collect();
    let kind = row.kind;
    let path = row.path;
    let state_dir = daemon.state_dir().to_path_buf();
    let admitted = tokio::task::spawn_blocking(move || {
        let (scan, thread_turns) = source::scan_and_load_snapshot(
            kind,
            &path,
            &state_dir,
            &selected_thread_paths,
            MAX_MIGRATED_THREAD_MESSAGES,
        )?;
        let mut workspace_kinds = BTreeMap::new();
        if let Some(plan) = &scan.migration {
            for project in &plan.projects {
                if let Some(root) = &project.workspace_root {
                    workspace_kinds
                        .entry(root.clone())
                        .or_insert_with(|| classify_workspace(root, &state_dir));
                }
            }
            for thread in &plan.threads {
                if let Some(root) = &thread.workspace_root {
                    workspace_kinds
                        .entry(root.clone())
                        .or_insert_with(|| classify_workspace(root, &state_dir));
                }
            }
        }
        Ok((scan, thread_turns, workspace_kinds))
    })
    .await;
    match admitted {
        Ok(Ok((scan, thread_turns, workspace_kinds))) => Admitted {
            scan: Ok(scan),
            thread_turns,
            workspace_kinds,
        },
        Ok(Err(rejection)) => Admitted::err(rejection),
        Err(_) => Admitted::err(unsupported()),
    }
}

async fn rescan(daemon: &AkortDaemon, actor: &Actor, manifest: Option<&v1::Ref>) -> Admitted {
    let Some(id) = manifest
        .filter(|r| r.kind == MANIFESTS)
        .map(|r| r.id.clone())
    else {
        return Admitted::err(invalid());
    };
    let principal = actor.principal.clone();
    let source = daemon
        .store
        .read_sql(move |sql| store::source_of(sql, &id, &principal))
        .await;
    match source {
        Ok(Some((kind, path))) => match SourceKind::parse(&kind) {
            Some(kind) => scan_off_writer(daemon, actor, kind, path).await,
            None => Admitted::err(invalid()),
        },
        Ok(None) => Admitted::err(not_found()),
        Err(_) => Admitted::err(unsupported()),
    }
}

async fn scan_off_writer(
    daemon: &AkortDaemon,
    actor: &Actor,
    kind: SourceKind,
    raw: String,
) -> Admitted {
    if matches!(
        actor.kind,
        akort_daemon_authz::authz::ActorKind::Agent { .. }
    ) {
        return Admitted::err(issue(IssueCode::PermissionDenied));
    }
    let state_dir = daemon.state_dir().to_path_buf();
    let scanned = tokio::task::spawn_blocking(move || source::scan(kind, &raw, &state_dir)).await;
    Admitted::from_scan(scanned.unwrap_or_else(|_| Err(unsupported())))
}
