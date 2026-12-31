use std::collections::{BTreeMap, BTreeSet, HashSet};

use akort_host_fs::discovery::{DiscoveredWorkspace, normalize_workspace_key};
use gpui::{App, Context};

use crate::v1;
use akort_ui_session::session::{
    DesktopSession, Failure, HistoryImportState, OnboardingBatchPhase, OnboardingBatchState,
    OnboardingStep, WorkspaceImportOp, WorkspaceImportPlan,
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
            return match parsed {
                ImportSourceKind::T3Code => "T3 Code".to_owned(),
                ImportSourceKind::ClaudeCode => "Claude Code".to_owned(),
                ImportSourceKind::Codex => "Codex".to_owned(),
                other => other.label().to_owned(),
            };
        }
        if kind == "dir" {
            return "Local folder".to_owned();
        }
    }
    manifest_id.to_owned()
}

pub fn opening_workspaces_copy(completed: usize, total: usize) -> String {
    format!("Opening workspaces ({completed}/{total})…")
}

pub fn history_import_status_copy(history: &HistoryImportState) -> Option<String> {
    if !history.is_active() {
        return None;
    }
    let summary = history.summary();
    if summary.total == 0 {
        return None;
    }
    let finished = summary.succeeded + summary.failed + summary.cancelled;
    match history.current() {
        Some(current) => Some(format!(
            "Importing {} history in the background ({finished}/{})",
            current.label, summary.total
        )),
        None => Some(format!(
            "Importing history in the background ({finished}/{})",
            summary.total
        )),
    }
}

pub fn history_failure_messages(history: &HistoryImportState) -> Vec<(String, String)> {
    history
        .failures()
        .map(|source| {
            let err = source.error.as_deref().unwrap_or("import failed");
            (
                source.id.clone(),
                format!("{} history: {err}", source.label),
            )
        })
        .collect()
}

/// T3 Code goes first, because its import tells which sessions of the other sources it owns.
fn history_rank(session: &DesktopSession, manifest_id: &str) -> usize {
    const ORDER: [ImportSourceKind; 3] = [
        ImportSourceKind::T3Code,
        ImportSourceKind::ClaudeCode,
        ImportSourceKind::Codex,
    ];
    let manifest = session.import_manifest(manifest_id);
    let source_ref = manifest.and_then(|manifest| manifest.source_ref.as_ref());
    let kind = source_ref.and_then(|r| ImportSourceKind::from_ref_kind(&r.kind));
    let known = ORDER.iter().position(|first| Some(*first) == kind);
    known.unwrap_or(ORDER.len())
}

pub fn build_workspace_import_plan(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> (WorkspaceImportPlan, usize) {
    if !discovery_settled(session, cx) {
        tracing::warn!("no workspace import before discovery settles");
        return (WorkspaceImportPlan::default(), 0);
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
    let mut open = Vec::new();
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
        let mut has_pending_history = false;
        let mut has_committed = false;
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
                    has_pending_history = true;
                    manifest_selected
                        .entry(m_ref.id.clone())
                        .or_insert_with(|| (m_ref, BTreeSet::new()))
                        .1
                        .extend(binding.item_ids.iter().cloned());
                }
                Some(v1::ImportStatus::Committed) => {
                    has_committed = true;
                }
                _ => {}
            }
        }
        let committed_only = has_committed && !has_pending_history;
        if !committed_only && !existing_projects.contains(&ws.canonical_path) {
            open.push(WorkspaceImportOp::ImportLocalRepo {
                label: ws.display_name.clone(),
                canonical_path: ws.canonical_path.clone(),
                has_history: has_pending_history,
            });
        }
    }

    let mut history = Vec::new();
    let mut ordered: Vec<_> = manifest_selected.iter().collect();
    ordered.sort_by_key(|(manifest_id, _)| history_rank(session, manifest_id));
    for (manifest_id, (manifest_ref, selected_ids)) in ordered {
        let Some(manifest) = session.import_manifest(manifest_id) else {
            continue;
        };
        let label = manifest_label(manifest, manifest_id);
        match manifest
            .status
            .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
        {
            Some(v1::ImportStatus::Previewed) => {
                history.push(WorkspaceImportOp::StageAndCommit {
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
                    history.push(WorkspaceImportOp::CommitStaged {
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
                    history.push(WorkspaceImportOp::RestageAndCommit {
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
                history.push(WorkspaceImportOp::CancelUnselectedManifest {
                    label: manifest_label(manifest, &m_ref.id),
                    manifest_ref: m_ref,
                });
            }
        }
    }

    (WorkspaceImportPlan { open, history }, selected.len())
}

/// Changing a staged selection previews its source again, so it obeys the same rule as every preview.
/// A history import in progress is no refusal: the session queues the restage behind it.
pub(super) fn refused_restage(
    session: &DesktopSession,
    ops: &[WorkspaceImportOp],
    cx: &mut Context<DesktopSession>,
) -> Option<&'static str> {
    ops.iter().find_map(|op| {
        let WorkspaceImportOp::RestageAndCommit { source_ref, .. } = op else {
            return None;
        };
        restage_refusal(session, source_ref, cx)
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
    let (plan, selected_count) = build_workspace_import_plan(session, cx);
    if let Some(refusal) = refused_restage(session, &plan.history, cx) {
        tracing::warn!(refusal, "ignored a workspace import");
        session.onboarding_workspaces_batch = OnboardingBatchState {
            phase: OnboardingBatchPhase::Failed,
            errors: vec![refusal.to_owned()],
            ..OnboardingBatchState::default()
        };
        let mut failure = Failure::shown(refusal);
        failure.inline_error = false;
        session.report_failure(failure, cx);
        return 0;
    }
    session.clear_last_error();
    session.run_workspace_import_plan(plan, advance_on_success, cx);
    selected_count
}

pub fn trigger_workspace_import(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> usize {
    trigger_workspace_import_with_advance(session, None, cx)
}
