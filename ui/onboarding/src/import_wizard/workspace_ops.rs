use std::collections::{BTreeMap, BTreeSet, HashSet};

use akort_host_fs::discovery::{DiscoveredWorkspace, normalize_workspace_key};
use gpui::{App, Context};

use crate::v1;
use akort_ui_session::session::{
    DesktopSession, OnboardingBatchPhase, OnboardingBatchState, OnboardingStep, WorkspaceImportOp,
};

use super::detect::DetectedImportSource;
use super::discovery::{discovery_settled, restage_refusal};
use super::items::item_id;
use super::model::ImportSourceKind;
use super::scan::{cached_detected_sources, cached_root_aliases};
use super::state::{ensure_session_selection, ui_state};
use super::workspace_data::{
    apply_root_aliases, canonical_source_path, discover_workspaces_from_session,
    manifest_covers_local_source,
};

/// The manifest was made from this source, whatever became of it since.
pub(super) fn manifest_matches_source(
    manifest: &v1::ImportManifest,
    source: &DetectedImportSource,
) -> bool {
    manifest.source_ref.as_ref().is_some_and(|r| {
        ImportSourceKind::from_ref_kind(&r.kind) == Some(source.kind)
            && canonical_source_path(&r.id) == canonical_source_path(&source.full_path)
    })
}

pub(super) fn unpreviewed_local_sources_from_parts<'a>(
    manifests: &[&'a v1::ImportManifest],
    items_for: impl Fn(&str) -> Vec<&'a v1::ImportItem>,
    detected: Vec<DetectedImportSource>,
) -> Vec<DetectedImportSource> {
    detected
        .into_iter()
        .filter(|src| {
            !manifests.iter().any(|m| {
                if !manifest_matches_source(m, src) {
                    return false;
                }
                let items = m
                    .r#ref
                    .as_ref()
                    .map(|r| items_for(&r.id))
                    .unwrap_or_default();
                manifest_covers_local_source(m, &items)
            })
        })
        .collect()
}

pub(super) fn unpreviewed_local_sources(
    session: &DesktopSession,
    cx: &mut App,
) -> Vec<DetectedImportSource> {
    if session.is_shadow() {
        return Vec::new();
    }
    let manifests = session.import_manifests();
    unpreviewed_local_sources_from_parts(
        &manifests,
        |id| session.import_items(id),
        cached_detected_sources(cx),
    )
}

fn manifest_label(manifest: &v1::ImportManifest, manifest_id: &str) -> String {
    if let Some(kind) = manifest.source_ref.as_ref().map(|r| r.kind.as_str()) {
        if let Some(parsed) = ImportSourceKind::from_ref_kind(kind) {
            return parsed.label().to_owned();
        }
        if matches!(kind, "dir" | "folder") {
            return "Local folder".to_owned();
        }
    }
    manifest_id.to_owned()
}

pub fn build_workspace_import_ops(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> (Vec<WorkspaceImportOp>, usize) {
    if !discovery_settled(session, cx) {
        tracing::warn!("no workspace import before discovery settles");
        return (Vec::new(), 0);
    }
    let workspaces = discover_workspaces_from_session(session, cx);
    ensure_session_selection(session, &workspaces, cx);
    let (selected_paths, keep_older) = {
        let st = ui_state(cx);
        (st.selected_paths.clone(), st.keep_older_history_background)
    };
    let selected: Vec<&DiscoveredWorkspace> = workspaces
        .iter()
        .filter(|ws| selected_paths.contains(&ws.canonical_path))
        .collect();

    let mut manifest_selected: BTreeMap<String, (v1::Ref, BTreeSet<String>)> = BTreeMap::new();
    let mut local_repos: Vec<(String, String)> = Vec::new();
    let root_aliases = cached_root_aliases(cx);
    let existing_projects: HashSet<String> = session
        .all_projects()
        .into_iter()
        .filter_map(|p| {
            let raw = p.workspace_ref.as_ref()?.id.as_str();
            let norm = normalize_workspace_key(raw).unwrap_or_else(|| raw.to_owned());
            Some(apply_root_aliases(&norm, &root_aliases))
        })
        .collect();

    for ws in &selected {
        let mut had_manifest = false;
        for binding in &ws.manifest_bindings {
            let Some(manifest) = session.import_manifest(&binding.manifest_id) else {
                continue;
            };
            let Some(m_ref) = manifest.r#ref.clone() else {
                continue;
            };
            match manifest
                .status
                .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
            {
                Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged) => {
                    had_manifest = true;
                    manifest_selected
                        .entry(m_ref.id.clone())
                        .or_insert_with(|| (m_ref, BTreeSet::new()))
                        .1
                        .extend(binding.item_ids.iter().cloned());
                }
                Some(v1::ImportStatus::Committed) => {
                    had_manifest = true;
                }
                _ => {}
            }
        }
        if !had_manifest && !existing_projects.contains(&ws.canonical_path) {
            local_repos.push((ws.display_name.clone(), ws.canonical_path.clone()));
        }
    }

    let mut ops = Vec::new();
    for (manifest_id, (manifest_ref, selected_ids)) in &manifest_selected {
        let Some(manifest) = session.import_manifest(manifest_id) else {
            continue;
        };
        let label = manifest_label(manifest, manifest_id);
        match manifest
            .status
            .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
        {
            Some(v1::ImportStatus::Previewed) => {
                ops.push(WorkspaceImportOp::StageAndCommit {
                    label,
                    manifest_ref: manifest_ref.clone(),
                    selected_item_ids: selected_ids.iter().cloned().collect(),
                    policy: v1::DuplicatePolicy::Skip,
                });
            }
            Some(v1::ImportStatus::Staged) => {
                let items = session.import_items(manifest_id);
                let currently_staged: BTreeSet<String> = items
                    .iter()
                    .filter(|i| i.selected.unwrap_or(false))
                    .map(|i| item_id(i).to_owned())
                    .filter(|id| !id.is_empty())
                    .collect();
                if currently_staged == *selected_ids {
                    ops.push(WorkspaceImportOp::CommitStaged {
                        label,
                        manifest_ref: manifest_ref.clone(),
                    });
                } else if let Some(source_ref) = manifest.source_ref.clone() {
                    let selected_source_paths: Vec<String> = items
                        .iter()
                        .filter(|i| selected_ids.contains(item_id(i)))
                        .map(|i| i.source_path.clone())
                        .filter(|p| !p.is_empty())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    ops.push(WorkspaceImportOp::RestageAndCommit {
                        label,
                        manifest_ref: manifest_ref.clone(),
                        source_ref,
                        selected_source_paths,
                        policy: v1::DuplicatePolicy::Skip,
                    });
                }
            }
            _ => {}
        }
    }

    if !keep_older {
        for manifest in session.import_manifests() {
            let Some(m_ref) = manifest.r#ref.clone() else {
                continue;
            };
            if manifest_selected.contains_key(&m_ref.id) {
                continue;
            }
            let is_auto_scanned = manifest
                .source_ref
                .as_ref()
                .and_then(|r| ImportSourceKind::from_ref_kind(&r.kind))
                .is_some_and(ImportSourceKind::is_snapshot);
            if is_auto_scanned
                && manifest
                    .status
                    .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
                    == Some(v1::ImportStatus::Previewed)
            {
                ops.push(WorkspaceImportOp::CancelUnselectedManifest {
                    label: manifest_label(manifest, &m_ref.id),
                    manifest_ref: m_ref,
                });
            }
        }
    }

    for (label, canonical_path) in local_repos {
        ops.push(WorkspaceImportOp::ImportLocalRepo {
            label,
            canonical_path,
        });
    }

    (ops, selected.len())
}

/// Changing a staged selection previews its source again, so it obeys the same rule as every preview.
pub(super) fn refused_restage(
    session: &DesktopSession,
    ops: &[WorkspaceImportOp],
    cx: &mut Context<DesktopSession>,
) -> Option<&'static str> {
    ops.iter().find_map(|op| {
        let WorkspaceImportOp::RestageAndCommit { source_ref, .. } = op else {
            return None;
        };
        let kind = ImportSourceKind::from_ref_kind(&source_ref.kind)?;
        restage_refusal(session, kind, cx)
    })
}

pub fn trigger_workspace_import_with_advance(
    session: &mut DesktopSession,
    advance_on_success: Option<OnboardingStep>,
    cx: &mut Context<DesktopSession>,
) -> usize {
    if session.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Running {
        tracing::warn!("ignored a workspace import while another one runs");
        return 0;
    }
    if !discovery_settled(session, cx) {
        tracing::warn!("ignored a workspace import before discovery settled");
        return 0;
    }
    let (ops, selected_count) = build_workspace_import_ops(session, cx);
    if let Some(refusal) = refused_restage(session, &ops, cx) {
        tracing::warn!(refusal, "ignored a workspace import");
        session.onboarding_workspaces_batch = OnboardingBatchState {
            phase: OnboardingBatchPhase::Failed,
            errors: vec![refusal.to_owned()],
            ..OnboardingBatchState::default()
        };
        cx.notify();
        return 0;
    }
    session.last_error = None;
    session.run_workspace_import_batch(ops, advance_on_success, cx);
    selected_count
}

pub fn trigger_workspace_import(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> usize {
    trigger_workspace_import_with_advance(session, None, cx)
}
