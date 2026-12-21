use std::collections::{BTreeMap, BTreeSet, HashSet};

use akort_proto::onboarding::{DiscoveredWorkspace, normalize_workspace_key};
use gpui::Context;

use crate::session::{DesktopSession, OnboardingStep, WorkspaceImportOp};
use crate::v1;

use super::detect::DetectedImportSource;
use super::items::item_id;
use super::model::ImportSourceKind;
use super::state::{cached_detected_sources, ensure_selection_initialized, ui_state};
use super::workspace_data::{
    canonical_source_path, discover_workspaces_from_session, is_active_import_status,
};

pub(super) fn unpreviewed_local_sources_from_parts(
    manifests: &[&v1::ImportManifest],
    detected: Vec<DetectedImportSource>,
) -> Vec<DetectedImportSource> {
    detected
        .into_iter()
        .filter(|src| {
            let src_canon = canonical_source_path(&src.full_path);
            !manifests.iter().any(|m| {
                is_active_import_status(m.status)
                    && m.source_ref
                        .as_ref()
                        .and_then(|r| ImportSourceKind::from_ref_kind(&r.kind))
                        == Some(src.kind)
                    && m.source_ref
                        .as_ref()
                        .and_then(|r| canonical_source_path(&r.id))
                        == src_canon
            })
        })
        .collect()
}

pub(super) fn unpreviewed_local_sources(session: &DesktopSession) -> Vec<DetectedImportSource> {
    if session.is_shadow() {
        return Vec::new();
    }
    let manifests = session.import_manifests();
    unpreviewed_local_sources_from_parts(&manifests, cached_detected_sources())
}

fn manifest_label(manifest: &v1::ImportManifest, manifest_id: &str) -> String {
    manifest
        .source_ref
        .as_ref()
        .and_then(|r| ImportSourceKind::from_ref_kind(&r.kind))
        .map(|k| k.label().to_owned())
        .unwrap_or_else(|| manifest_id.to_owned())
}

pub fn build_workspace_import_ops(session: &DesktopSession) -> (Vec<WorkspaceImportOp>, usize) {
    let workspaces = discover_workspaces_from_session(session);
    ensure_selection_initialized(&workspaces);
    let (selected_paths, keep_older) = {
        let st = ui_state().lock();
        (st.selected_paths.clone(), st.keep_older_history_background)
    };
    let selected: Vec<&DiscoveredWorkspace> = workspaces
        .iter()
        .filter(|ws| selected_paths.contains(&ws.canonical_path))
        .collect();

    let mut manifest_selected: BTreeMap<String, (v1::Ref, BTreeSet<String>)> = BTreeMap::new();
    let mut local_repos: Vec<(String, String)> = Vec::new();
    let existing_projects: HashSet<String> = session
        .all_projects()
        .into_iter()
        .filter_map(|p| {
            let raw = p.workspace_ref.as_ref()?.id.as_str();
            normalize_workspace_key(raw).or_else(|| Some(raw.to_owned()))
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
            if matches!(
                manifest
                    .status
                    .and_then(|raw| v1::ImportStatus::try_from(raw).ok()),
                Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged)
            ) {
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

pub fn trigger_workspace_import_with_advance(
    session: &mut DesktopSession,
    advance_on_success: Option<OnboardingStep>,
    cx: &mut Context<DesktopSession>,
) -> usize {
    let (ops, selected_count) = build_workspace_import_ops(session);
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
