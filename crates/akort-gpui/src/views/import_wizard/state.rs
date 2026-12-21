use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use akort_proto::onboarding::{DiscoveredWorkspace, RecencyBucket};
use gpui::{Context, Entity, EntityId};
use parking_lot::Mutex;

use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::v1;

use super::detect::{
    DetectedImportSource, DetectedLocalRepo, detect_local_git_repos, detect_local_sources,
};
use super::model::ImportSourceKind;

pub(super) const SOURCE_INPUT_KEY: &str = "import-wizard-source-path";
pub(super) const WORKSPACE_FILTER_INPUT_KEY: &str = "import-wizard-workspace-filter";

pub(super) struct ImportWizardUiState {
    pub active_session_id: Option<EntityId>,
    pub active_bucket: RecencyBucket,
    pub selected_paths: HashSet<String>,
    pub selection_initialized: bool,
    pub keep_older_history_background: bool,
    pub manual_folders: Vec<String>,
    pub import_in_progress: bool,
    pub pending_manifest_ids: HashSet<String>,
    pub pending_project_paths: HashSet<String>,
    pub history_drawer_open: bool,
    pub source_kind: ImportSourceKind,
    pub duplicate_policy: v1::DuplicatePolicy,
    pub selected_manifest_id: Option<String>,
    pub deselected_items: HashMap<String, HashSet<String>>,
    pub detected_sources: Option<Vec<DetectedImportSource>>,
    pub detected_local_repos: Option<Vec<DetectedLocalRepo>>,
}

impl Default for ImportWizardUiState {
    fn default() -> Self {
        Self {
            active_session_id: None,
            active_bucket: RecencyBucket::Active14d,
            selected_paths: HashSet::new(),
            selection_initialized: false,
            keep_older_history_background: true,
            manual_folders: Vec::new(),
            import_in_progress: false,
            pending_manifest_ids: HashSet::new(),
            pending_project_paths: HashSet::new(),
            history_drawer_open: false,
            source_kind: ImportSourceKind::Repo,
            duplicate_policy: v1::DuplicatePolicy::Skip,
            selected_manifest_id: None,
            deselected_items: HashMap::new(),
            detected_sources: None,
            detected_local_repos: None,
        }
    }
}

pub(super) fn ui_state() -> &'static Mutex<ImportWizardUiState> {
    static STATE: OnceLock<Mutex<ImportWizardUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ImportWizardUiState::default()))
}

fn subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn initial_refreshed_sessions() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn hydrated_manifests() -> &'static Mutex<HashSet<(EntityId, String)>> {
    static IDS: OnceLock<Mutex<HashSet<(EntityId, String)>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn reset_import_wizard_ui_state() {
    *ui_state().lock() = ImportWizardUiState::default();
    subscribed_inputs().lock().clear();
    initial_refreshed_sessions().lock().clear();
    hydrated_manifests().lock().clear();
}

pub(super) fn bind_session_scope(session_id: EntityId) {
    let mut st = ui_state().lock();
    if st.active_session_id != Some(session_id) {
        st.active_session_id = Some(session_id);
        st.active_bucket = RecencyBucket::Active14d;
        st.selected_paths.clear();
        st.selection_initialized = false;
        st.manual_folders.clear();
        st.import_in_progress = false;
        st.pending_manifest_ids.clear();
        st.pending_project_paths.clear();
    }
}

pub(super) fn ensure_selection_initialized(workspaces: &[DiscoveredWorkspace]) {
    if workspaces.is_empty() {
        return;
    }
    let mut st = ui_state().lock();
    if st.selection_initialized {
        return;
    }
    for ws in workspaces {
        if ws.bucket == RecencyBucket::Active14d {
            st.selected_paths.insert(ws.canonical_path.clone());
        }
    }
    st.selection_initialized = true;
}

pub(super) fn reconcile_import_progress(session: &DesktopSession) {
    let mut st = ui_state().lock();
    if !st.import_in_progress {
        return;
    }
    if session.last_error.is_some() {
        st.import_in_progress = false;
        st.pending_manifest_ids.clear();
        st.pending_project_paths.clear();
        return;
    }
    st.pending_manifest_ids.retain(|id| {
        session
            .import_manifest(id)
            .and_then(|m| m.status)
            .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
            .is_some_and(|status| {
                matches!(
                    status,
                    v1::ImportStatus::Previewed | v1::ImportStatus::Staged
                )
            })
    });
    let existing_project_paths: HashSet<String> = session
        .all_projects()
        .into_iter()
        .filter_map(|p| p.workspace_ref.as_ref().map(|r| r.id.clone()))
        .collect();
    st.pending_project_paths
        .retain(|path| !existing_project_paths.contains(path));
    if st.pending_manifest_ids.is_empty() && st.pending_project_paths.is_empty() {
        st.import_in_progress = false;
    }
}

pub(super) fn ensure_initial_hydration(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let manifests = session.import_manifests();
    if manifests.is_empty() && initial_refreshed_sessions().lock().insert(session_id) {
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |s, cx| s.refresh_imports(cx));
        });
        return;
    }
    let mut to_hydrate = Vec::new();
    {
        let mut seen = hydrated_manifests().lock();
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

pub(super) fn cached_detected_sources() -> Vec<DetectedImportSource> {
    if let Some(cached) = ui_state().lock().detected_sources.clone() {
        return cached;
    }
    let detected = detect_local_sources();
    ui_state().lock().detected_sources = Some(detected.clone());
    detected
}

pub(super) fn cached_local_git_repos() -> Vec<DetectedLocalRepo> {
    if let Some(cached) = ui_state().lock().detected_local_repos.clone() {
        return cached;
    }
    let detected = detect_local_git_repos();
    ui_state().lock().detected_local_repos = Some(detected.clone());
    detected
}

pub(super) fn invalidate_discovery_caches(session_id: EntityId) {
    let mut st = ui_state().lock();
    st.detected_sources = None;
    st.detected_local_repos = None;
    hydrated_manifests()
        .lock()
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
    if subscribed_inputs().lock().insert(id) {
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
    if subscribed_inputs().lock().insert(id) {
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
