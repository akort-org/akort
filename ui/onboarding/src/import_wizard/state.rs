use std::collections::{HashMap, HashSet};

use akort_host_fs::discovery::{DiscoveredWorkspace, RecencyBucket};
use gpui::{App, Context, Entity, EntityId, Global};

use crate::v1;
use akort_ui_kit::scan_slot::ScanSlot;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_session::session::DesktopSession;

use super::detect::DetectedImportSource;
use super::model::ImportSourceKind;
use super::scan::{LocalDiscovery, first_scan_pending};

pub(super) const SOURCE_INPUT_KEY: &str = "import-wizard-source-path";
pub(super) const WORKSPACE_FILTER_INPUT_KEY: &str = "import-wizard-workspace-filter";

pub(super) struct ImportWizardUiState {
    pub active_session_id: Option<EntityId>,
    pub active_bucket: RecencyBucket,
    pub selected_paths: HashSet<String>,
    pub selection_initialized: bool,
    pub user_edited_selection: bool,
    pub keep_older_history_background: bool,
    pub manual_folders: Vec<String>,
    pub history_drawer_open: bool,
    pub source_kind: ImportSourceKind,
    pub duplicate_policy: v1::DuplicatePolicy,
    pub selected_manifest_id: Option<String>,
    pub deselected_items: HashMap<String, HashSet<String>>,
    pub scan: ScanSlot,
    /// Last finished scan, kept on screen while a newer one runs.
    pub discovered: Option<LocalDiscovery>,
    subscribed_inputs: HashSet<EntityId>,
    initial_refreshed_sessions: HashSet<EntityId>,
    initial_refresh_settled: HashSet<EntityId>,
    auto_previewed_sources: HashSet<(EntityId, String)>,
    hydrated_manifests: HashSet<(EntityId, String)>,
}

impl Global for ImportWizardUiState {}

impl Default for ImportWizardUiState {
    fn default() -> Self {
        Self {
            active_session_id: None,
            active_bucket: RecencyBucket::Active14d,
            selected_paths: HashSet::new(),
            selection_initialized: false,
            user_edited_selection: false,
            keep_older_history_background: true,
            manual_folders: Vec::new(),
            history_drawer_open: false,
            source_kind: ImportSourceKind::Repo,
            duplicate_policy: v1::DuplicatePolicy::Skip,
            selected_manifest_id: None,
            deselected_items: HashMap::new(),
            scan: ScanSlot::default(),
            discovered: None,
            subscribed_inputs: HashSet::new(),
            initial_refreshed_sessions: HashSet::new(),
            initial_refresh_settled: HashSet::new(),
            auto_previewed_sources: HashSet::new(),
            hydrated_manifests: HashSet::new(),
        }
    }
}

/// Belongs to one gpui app, so a scan never changes what the windows of another app show.
pub(super) fn ui_state(cx: &mut App) -> &mut ImportWizardUiState {
    cx.default_global()
}

pub(super) fn bind_session_scope(session_id: EntityId, cx: &mut App) {
    let st = ui_state(cx);
    if st.active_session_id != Some(session_id) {
        st.active_session_id = Some(session_id);
        st.active_bucket = RecencyBucket::Active14d;
        st.selected_paths.clear();
        st.selection_initialized = false;
        st.user_edited_selection = false;
        st.manual_folders.clear();
    }
}

pub fn set_keep_older_history_background(keep: bool, cx: &mut App) {
    ui_state(cx).keep_older_history_background = keep;
}

pub fn set_selected_workspace_paths(paths: impl IntoIterator<Item = String>, cx: &mut App) {
    let st = ui_state(cx);
    st.selected_paths = paths.into_iter().collect();
    st.selection_initialized = true;
    st.user_edited_selection = true;
}

/// Waits for the first scan, so its active repos are preselected with the rest.
pub(super) fn ensure_session_selection(
    session: &DesktopSession,
    workspaces: &[DiscoveredWorkspace],
    cx: &mut App,
) {
    if !first_scan_pending(session, cx) {
        ensure_selection_initialized(workspaces, cx);
    }
}

pub(super) fn ensure_selection_initialized(workspaces: &[DiscoveredWorkspace], cx: &mut App) {
    if workspaces.is_empty() {
        return;
    }
    let st = ui_state(cx);
    if st.user_edited_selection {
        return;
    }
    for ws in workspaces {
        if ws.bucket == RecencyBucket::Active14d {
            st.selected_paths.insert(ws.canonical_path.clone());
        }
    }
    st.selection_initialized = true;
}

pub(super) fn ensure_initial_hydration(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let manifests = session.import_manifests();
    if manifests.is_empty() && ui_state(cx).initial_refreshed_sessions.insert(session_id) {
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |s, cx| {
                s.refresh_imports_then(cx, move |_, cx| {
                    ui_state(cx).initial_refresh_settled.insert(session_id);
                    cx.notify();
                });
            });
        });
        return;
    }
    if !manifests.is_empty() {
        ui_state(cx).initial_refresh_settled.insert(session_id);
    }
    let mut to_hydrate = Vec::new();
    {
        let seen = &mut ui_state(cx).hydrated_manifests;
        for manifest in manifests {
            let Some(m_ref) = manifest.r#ref.clone() else {
                continue;
            };
            if manifest.item_count == 0 || !session.import_items(&m_ref.id).is_empty() {
                continue;
            }
            if seen.insert((session_id, m_ref.id.clone())) {
                to_hydrate.push(m_ref);
            }
        }
    }
    if !to_hydrate.is_empty() {
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |s, cx| {
                for manifest_ref in to_hydrate {
                    s.refresh_import_items(manifest_ref, cx);
                }
            });
        });
    }
}

/// Automatically runs read-only `PreviewImport` once per detected local source (T3 Code, Claude Code, Codex)
/// after initial manifests and local discovery settle, so their projects and threads merge automatically.
pub(super) fn ensure_auto_source_previews(
    session: &DesktopSession,
    unpreviewed: &[DetectedImportSource],
    cx: &mut Context<DesktopSession>,
) {
    if session.is_shadow() || unpreviewed.is_empty() || first_scan_pending(session, cx) {
        return;
    }
    let session_id = cx.entity_id();
    if !ui_state(cx).initial_refresh_settled.contains(&session_id) {
        return;
    }
    let env_id = session.snapshot.environment_id.clone();
    let mut refs = Vec::new();
    {
        let seen = &mut ui_state(cx).auto_previewed_sources;
        for src in unpreviewed {
            let key = format!("{}:{}", src.kind.as_ref_kind(), src.full_path);
            if seen.insert((session_id, key))
                && let Ok(r) =
                    super::model::build_import_source_ref(src.kind, &src.full_path, &env_id)
            {
                refs.push(r);
            }
        }
    }
    if !refs.is_empty() {
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |s, cx| {
                for source_ref in refs {
                    s.preview_import(source_ref, cx);
                }
            });
        });
    }
}

pub(super) fn invalidate_discovery_caches(session_id: EntityId, cx: &mut App) {
    let st = ui_state(cx);
    st.scan.invalidate();
    st.hydrated_manifests.retain(|(sid, _)| *sid != session_id);
    st.auto_previewed_sources
        .retain(|(sid, _)| *sid != session_id);
}

pub(super) fn workspace_filter_input(
    discovered_count: usize,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let placeholder = if discovered_count > 0 {
        format!("Filter {discovered_count} discovered repos or paste a folder path...")
    } else {
        "Paste a folder path or filter discovered repos...".to_owned()
    };
    let input = input_for(
        WORKSPACE_FILTER_INPUT_KEY,
        TextInputConfig::single_line(placeholder.clone()),
        cx,
    );
    if input.read(cx).config().placeholder.as_ref() != placeholder {
        input.update(cx, |ti, cx| ti.set_placeholder(placeholder, cx));
    }
    let id = input.entity_id();
    if ui_state(cx).subscribed_inputs.insert(id) {
        cx.subscribe(&input, |session, entity, event, cx| match event {
            TextInputEvent::Change(_) => cx.notify(),
            TextInputEvent::Submit => {
                let raw = entity.read(cx).text().to_owned();
                if super::workspace_data::try_add_folder_path(session, &raw, cx) {
                    entity.update(cx, |ti, cx| ti.clear(cx));
                }
                cx.notify();
            }
            _ => {}
        })
        .detach();
    }
    input
}

pub(super) fn source_input(
    source_kind: ImportSourceKind,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let input = input_for(
        SOURCE_INPUT_KEY,
        TextInputConfig::single_line(source_kind.placeholder()),
        cx,
    );
    let id = input.entity_id();
    if ui_state(cx).subscribed_inputs.insert(id) {
        cx.subscribe(&input, |_session, _entity, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                cx.notify();
            }
        })
        .detach();
    }
    input
}

pub(super) fn maybe_prefill_detected_path(
    input: &Entity<TextInput>,
    kind: ImportSourceKind,
    detected: &[DetectedImportSource],
    cx: &mut Context<DesktopSession>,
) {
    let Some(target) = detected.iter().find(|d| d.kind == kind) else {
        return;
    };
    let current = input.read(cx).text().trim().to_owned();
    let is_empty_or_detected = current.is_empty()
        || detected
            .iter()
            .any(|d| d.full_path == current || d.display_path == current);
    if is_empty_or_detected {
        let next = target.full_path.clone();
        input.update(cx, |ti, cx| ti.set_text(next, cx));
    }
}
