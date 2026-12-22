use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use akort_client::v1;
use gpui::{Context, Entity, EntityId};
use parking_lot::Mutex;

use crate::session::DesktopSession;
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::views::scan_slot::ScanSlot;

use super::catalog::ProviderEntry;
use super::projects_cache::EnvProjectsCache;

pub(super) const PROVIDER_SEARCH_INPUT_KEY: &str = "onboarding-provider-search";
pub(super) const CUSTOM_V1_SLUG_INPUT_KEY: &str = "onboarding-custom-v1-slug";
pub(super) const CUSTOM_V1_URL_INPUT_KEY: &str = "onboarding-custom-v1-url";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderFilter {
    All,
    Detected,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkflowMode {
    Direct,
    OrchestrationFirst,
}

impl WorkflowMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "Direct",
            Self::OrchestrationFirst => "Orchestration-first",
        }
    }

    pub fn to_interaction_mode(self) -> v1::InteractionMode {
        match self {
            Self::Direct => v1::InteractionMode::Default,
            Self::OrchestrationFirst => v1::InteractionMode::Plan,
        }
    }
}

pub(super) struct StageSpec {
    pub name: &'static str,
    pub icon: &'static str,
    pub description: &'static str,
}

pub(super) const WORKFLOW_STAGES: [StageSpec; 6] = [
    StageSpec {
        name: "Research",
        icon: "telescope",
        description: "Explore the codebase and trace callers.",
    },
    StageSpec {
        name: "Spec",
        icon: "drafting-compass",
        description: "Lock interfaces and file boundaries first.",
    },
    StageSpec {
        name: "Build",
        icon: "code-xml",
        description: "Implement changes in focused lanes.",
    },
    StageSpec {
        name: "Review",
        icon: "scan-eye",
        description: "Cross-check diffs against contracts.",
    },
    StageSpec {
        name: "Verify",
        icon: "flask-conical",
        description: "Run targeted checks and visual tests.",
    },
    StageSpec {
        name: "Ship",
        icon: "git-merge",
        description: "Prepare clean commits and PR summaries.",
    },
];

pub(super) struct OnboardingUiState {
    pub active_session_id: Option<EntityId>,
    pub probe: ScanSlot,
    pub providers: Vec<ProviderEntry>,
    pub provider_filter: ProviderFilter,
    pub provider_search_query: String,
    pub editing_sub: Option<(String, u64)>,
    pub custom_v1_open: bool,
    pub custom_v1_error: Option<String>,
    pub next_sub_uid: u64,
    pub workflow_mode: WorkflowMode,
    pub enabled_stages: [bool; 6],
    pub env_projects: HashMap<String, EnvProjectsCache>,
}

impl Default for OnboardingUiState {
    fn default() -> Self {
        Self {
            active_session_id: None,
            probe: ScanSlot::default(),
            providers: Vec::new(),
            provider_filter: ProviderFilter::All,
            provider_search_query: String::new(),
            editing_sub: None,
            custom_v1_open: false,
            custom_v1_error: None,
            next_sub_uid: 1,
            workflow_mode: WorkflowMode::OrchestrationFirst,
            enabled_stages: [true; 6],
            env_projects: HashMap::new(),
        }
    }
}

pub(super) fn ui_state() -> &'static Mutex<OnboardingUiState> {
    static STATE: OnceLock<Mutex<OnboardingUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(OnboardingUiState::default()))
}

fn subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn reset_onboarding_ui_state() {
    *ui_state().lock() = OnboardingUiState::default();
    subscribed_inputs().lock().clear();
}

#[cfg(any(test, debug_assertions))]
pub fn reset_onboarding_state_for_tests() {
    reset_onboarding_ui_state();
}

pub(super) fn bind_session_scope(session_id: EntityId) {
    let mut st = ui_state().lock();
    if st.active_session_id != Some(session_id) {
        st.active_session_id = Some(session_id);
        st.probe = ScanSlot::default();
        st.providers.clear();
        st.provider_filter = ProviderFilter::All;
        st.provider_search_query.clear();
        st.editing_sub = None;
        st.custom_v1_open = false;
        st.custom_v1_error = None;
        st.next_sub_uid = 1;
    }
}

pub fn workflow_mode() -> WorkflowMode {
    ui_state().lock().workflow_mode
}

pub fn set_workflow_mode(mode: WorkflowMode) {
    ui_state().lock().workflow_mode = mode;
}

pub fn enabled_workflow_stages() -> [bool; 6] {
    ui_state().lock().enabled_stages
}

fn stage_names_for(enabled: &[bool; 6]) -> Vec<String> {
    WORKFLOW_STAGES
        .iter()
        .enumerate()
        .filter(|&(idx, _)| enabled[idx])
        .map(|(_, spec)| spec.name.to_owned())
        .collect()
}

pub fn enabled_workflow_stage_names() -> Vec<String> {
    stage_names_for(&ui_state().lock().enabled_stages)
}

pub fn sync_workflow_to_session(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let (mode, stages) = {
        let st = ui_state().lock();
        (st.workflow_mode, stage_names_for(&st.enabled_stages))
    };
    session.set_default_workflow(mode.to_interaction_mode(), stages, cx);
}

pub fn toggle_workflow_stage(index: usize) {
    if index >= WORKFLOW_STAGES.len() {
        return;
    }
    let mut st = ui_state().lock();
    let next = !st.enabled_stages[index];
    if next || st.enabled_stages.iter().filter(|&&on| on).count() > 1 {
        st.enabled_stages[index] = next;
    }
}

pub(super) fn provider_search_input(
    total_count: usize,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let placeholder = format!("Filter {total_count} providers...");
    let input = input_for(
        PROVIDER_SEARCH_INPUT_KEY,
        TextInputConfig::single_line(placeholder.clone()),
        cx,
    );
    if input.read(cx).config().placeholder.as_ref() != placeholder {
        input.update(cx, |ti, cx| ti.set_placeholder(placeholder, cx));
    }
    let id = input.entity_id();
    if subscribed_inputs().lock().insert(id) {
        cx.subscribe(&input, |_session, entity, event, cx| {
            if let TextInputEvent::Change(_) = event {
                ui_state().lock().provider_search_query = entity.read(cx).text().to_owned();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

pub(super) fn slug_edit_input(
    provider_id: &str,
    sub_uid: u64,
    current_slug: &str,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let key = format!("onboarding-slug-{provider_id}-{sub_uid}");
    let mut cfg = TextInputConfig::single_line("account-slug");
    cfg.monospace = true;
    cfg.font_size = 11.5;
    cfg.line_height = 16.0;
    let input = input_for(&key, cfg, cx);
    let id = input.entity_id();
    if subscribed_inputs().lock().insert(id) {
        if input.read(cx).text() != current_slug {
            let initial = current_slug.to_owned();
            input.update(cx, |ti, cx| ti.set_text(initial, cx));
        }
        let pid = provider_id.to_owned();
        cx.subscribe(&input, move |_session, entity, event, cx| match event {
            TextInputEvent::Change(_) => {
                let text = entity.read(cx).text().to_owned();
                let mut st = ui_state().lock();
                if let Some(p) = st.providers.iter_mut().find(|p| p.id == pid)
                    && let Some(sub) = p.subs.iter_mut().find(|s| s.uid == sub_uid)
                {
                    if sub.slug != text {
                        sub.existing_account_id = None;
                        sub.home_path = None;
                    }
                    sub.slug = text;
                }
                cx.notify();
            }
            TextInputEvent::Submit => {
                let mut st = ui_state().lock();
                if st.editing_sub.as_ref() == Some(&(pid.clone(), sub_uid)) {
                    st.editing_sub = None;
                }
                cx.notify();
            }
            _ => {}
        })
        .detach();
    }
    input
}

pub(super) fn custom_v1_slug_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("my-local-llm");
    cfg.monospace = true;
    cfg.font_size = 12.0;
    cfg.line_height = 16.0;
    let input = input_for(CUSTOM_V1_SLUG_INPUT_KEY, cfg, cx);
    let id = input.entity_id();
    if subscribed_inputs().lock().insert(id) {
        cx.subscribe(&input, |_session, _entity, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                ui_state().lock().custom_v1_error = None;
                cx.notify();
            }
        })
        .detach();
    }
    input
}

pub(super) fn custom_v1_url_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("http://127.0.0.1:11434/v1");
    cfg.monospace = true;
    cfg.font_size = 12.0;
    cfg.line_height = 16.0;
    let input = input_for(CUSTOM_V1_URL_INPUT_KEY, cfg, cx);
    let id = input.entity_id();
    if subscribed_inputs().lock().insert(id) {
        cx.subscribe(&input, |_session, _entity, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                ui_state().lock().custom_v1_error = None;
                cx.notify();
            }
        })
        .detach();
    }
    input
}
