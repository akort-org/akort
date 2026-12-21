//! First-run welcome onboarding surface.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use akort_client::{AkortStore, Command, StoreSnapshot, v1};
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use parking_lot::Mutex;

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{
    DesktopSession, ManagementView, OnboardingStep, ReceiptOutcome, RoutingTab, classify_receipt,
};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, AgentState};

const PROJECT_INPUT_KEY: &str = "onboarding-project-workspace";
pub const RESERVED_WORKSPACE_KIND: &str = "repo_binding";

struct StageSpec {
    index: &'static str,
    name: &'static str,
    icon: &'static str,
    description: &'static str,
}

const WORKFLOW_STAGES: [StageSpec; 6] = [
    StageSpec {
        index: "01",
        name: "Research",
        icon: "telescope",
        description: "Explore the codebase and trace callers.",
    },
    StageSpec {
        index: "02",
        name: "Spec",
        icon: "drafting-compass",
        description: "Lock interfaces and file boundaries first.",
    },
    StageSpec {
        index: "03",
        name: "Build",
        icon: "code-xml",
        description: "Implement changes in focused lanes.",
    },
    StageSpec {
        index: "04",
        name: "Review",
        icon: "scan-eye",
        description: "Cross-check diffs against contracts.",
    },
    StageSpec {
        index: "05",
        name: "Verify",
        icon: "flask-conical",
        description: "Run targeted checks and visual tests.",
    },
    StageSpec {
        index: "06",
        name: "Ship",
        icon: "git-merge",
        description: "Prepare clean commits and PR summaries.",
    },
];

struct ProviderCardSpec {
    key: &'static str,
    name: &'static str,
    subtitle: &'static str,
}

const PROVIDER_ROWS: [[ProviderCardSpec; 3]; 2] = [
    [
        ProviderCardSpec {
            key: "claude",
            name: "Claude",
            subtitle: "Anthropic CLI & OAuth",
        },
        ProviderCardSpec {
            key: "codex",
            name: "Codex",
            subtitle: "OpenAI Codex CLI",
        },
        ProviderCardSpec {
            key: "opencode",
            name: "OpenCode",
            subtitle: "Multi-provider runtime",
        },
    ],
    [
        ProviderCardSpec {
            key: "antigravity",
            name: "Antigravity",
            subtitle: "Gemini agent harness",
        },
        ProviderCardSpec {
            key: "local-v1",
            name: "Local /v1",
            subtitle: "Local OpenAI-compatible",
        },
        ProviderCardSpec {
            key: "acp",
            name: "Custom ACP",
            subtitle: "Any stdio ACP agent",
        },
    ],
];

struct StepSpec {
    step: OnboardingStep,
    id: &'static str,
    number: &'static str,
    label: &'static str,
}

const ONBOARDING_STEPS: [StepSpec; 4] = [
    StepSpec {
        step: OnboardingStep::Connect,
        id: "onboard-step-connect",
        number: "01",
        label: "Providers",
    },
    StepSpec {
        step: OnboardingStep::Project,
        id: "onboard-step-project",
        number: "02",
        label: "Project",
    },
    StepSpec {
        step: OnboardingStep::Stages,
        id: "onboard-step-stages",
        number: "03",
        label: "Workflow",
    },
    StepSpec {
        step: OnboardingStep::Launch,
        id: "onboard-step-launch",
        number: "04",
        label: "Start",
    },
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnboardingStageGeometry {
    pub container_w: f32,
    pub top_pad: f32,
    pub compact: bool,
}

pub fn onboarding_stage_geometry(layout: &LayoutRects) -> OnboardingStageGeometry {
    let avail_w = (layout.window.w - layout.rail.map_or(0.0, |r| r.w)).max(320.0);
    let avail_h = (layout.window.h - layout.chrome.h - layout.status.h).max(320.0);
    let container_w = (avail_w - 56.0).clamp(320.0, 780.0);
    let compact = avail_w < 680.0 || avail_h < 780.0;
    let top_pad = if avail_h >= 860.0 {
        ((avail_h - 600.0) * 0.36).clamp(32.0, 180.0)
    } else if avail_h < 780.0 {
        ((avail_h - 680.0) * 0.25).clamp(12.0, 20.0)
    } else {
        ((avail_h - 560.0) * 0.24).clamp(18.0, 44.0)
    };
    OnboardingStageGeometry {
        container_w,
        top_pad,
        compact,
    }
}

pub fn workspace_kind_label(kind: &str) -> &'static str {
    match kind {
        "local_repo" => "Local repository",
        "workspace" => "Workspace folder",
        RESERVED_WORKSPACE_KIND => "Imported repository",
        _ => "Workspace",
    }
}

fn workspace_kind_short_label(kind: &str) -> &'static str {
    match kind {
        "local_repo" => "Local repo",
        "workspace" => "Workspace",
        RESERVED_WORKSPACE_KIND => "Imported",
        _ => "Workspace",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedLocalRepo {
    pub name: String,
    pub full_path: String,
    pub display_path: String,
}

pub fn discover_local_git_repos_in(
    roots: &[PathBuf],
    home: Option<&Path>,
    limit: usize,
) -> Vec<DetectedLocalRepo> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    if limit == 0 {
        return Vec::new();
    }
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    #[cfg(unix)]
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut found = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || !path.is_dir() || !path.join(".git").exists() {
                continue;
            }
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen_paths.insert(canonical) {
                continue;
            }
            // Deduplicate Linux bind mounts (e.g. ~/projects <-> /projects) by device + inode.
            #[cfg(unix)]
            if let Ok(meta) = std::fs::metadata(&path)
                && !seen_inodes.insert((meta.dev(), meta.ino()))
            {
                continue;
            }
            let full_path = path.to_string_lossy().into_owned();
            let display_path = match home.and_then(|h| path.strip_prefix(h).ok()) {
                Some(rel) if !rel.as_os_str().is_empty() => format!("~/{}", rel.display()),
                Some(_) => "~".to_owned(),
                None => full_path.clone(),
            };
            found.push(DetectedLocalRepo {
                name: name.to_owned(),
                full_path,
                display_path,
            });
        }
    }
    found.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.full_path.cmp(&b.full_path))
    });
    found.truncate(limit);
    found
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedImportSource {
    pub label: &'static str,
    pub display_path: &'static str,
    pub icon: &'static str,
}

pub fn discover_local_import_sources_in(home: &Path) -> Vec<DetectedImportSource> {
    let mut sources = Vec::new();
    if home.join(".t3/userdata/statev2.sqlite").is_file() {
        sources.push(DetectedImportSource {
            label: "T3 Code",
            display_path: "~/.t3/userdata",
            icon: "layers",
        });
    }
    if home.join(".claude").is_dir() {
        sources.push(DetectedImportSource {
            label: "Claude Code",
            display_path: "~/.claude",
            icon: "code-xml",
        });
    }
    if home.join(".codex").is_dir() {
        sources.push(DetectedImportSource {
            label: "Codex CLI",
            display_path: "~/.codex",
            icon: "cpu",
        });
    }
    sources
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn default_repo_scan_roots(home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(h) = home {
        roots.push(h.join("projects"));
        roots.push(h.join("code"));
        roots.push(h.join("dev"));
        roots.push(h.join("src"));
    }
    roots.push(PathBuf::from("/projects"));
    roots
}

fn cached_detected_repos() -> Vec<DetectedLocalRepo> {
    if let Some(cached) = ui_state().lock().detected_repos.clone() {
        return cached;
    }
    let home = user_home_dir();
    let roots = default_repo_scan_roots(home.as_deref());
    let repos = discover_local_git_repos_in(&roots, home.as_deref(), 4);
    ui_state().lock().detected_repos = Some(repos.clone());
    repos
}

fn cached_detected_import_sources() -> Vec<DetectedImportSource> {
    if let Some(cached) = ui_state().lock().detected_import_sources.clone() {
        return cached;
    }
    let sources = user_home_dir()
        .as_deref()
        .map(discover_local_import_sources_in)
        .unwrap_or_default();
    ui_state().lock().detected_import_sources = Some(sources.clone());
    sources
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectMode {
    CreateProject,
    ImportExisting,
}

#[derive(Default)]
struct EnvProjectsCache {
    fetched: bool,
    projects: Vec<v1::Project>,
    created_project_id: Option<String>,
    created_project_name: Option<String>,
    create_feedback: Option<(bool, String)>,
}

struct OnboardingUiState {
    enabled_stages: [bool; 6],
    project_mode: ProjectMode,
    workspace_kind: &'static str,
    env_projects: HashMap<String, EnvProjectsCache>,
    detected_repos: Option<Vec<DetectedLocalRepo>>,
    detected_import_sources: Option<Vec<DetectedImportSource>>,
}

impl Default for OnboardingUiState {
    fn default() -> Self {
        Self {
            enabled_stages: [true; 6],
            project_mode: ProjectMode::CreateProject,
            workspace_kind: "local_repo",
            env_projects: HashMap::new(),
            detected_repos: None,
            detected_import_sources: None,
        }
    }
}

fn ui_state() -> &'static Mutex<OnboardingUiState> {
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

pub fn cached_projects_for_env(env_id: &str) -> Vec<v1::Project> {
    ui_state()
        .lock()
        .env_projects
        .get(env_id)
        .map(|cache| cache.projects.clone())
        .unwrap_or_default()
}

pub fn cached_projects_snapshot() -> Vec<v1::Project> {
    let st = ui_state().lock();
    let mut merged = Vec::new();
    for cache in st.env_projects.values() {
        merged.extend(cache.projects.iter().cloned());
    }
    merged
}

pub fn last_created_project_id_for_env(env_id: &str) -> Option<String> {
    ui_state()
        .lock()
        .env_projects
        .get(env_id)
        .and_then(|cache| cache.created_project_id.clone())
}

pub fn last_created_project_id() -> Option<String> {
    ui_state()
        .lock()
        .env_projects
        .values()
        .find_map(|cache| cache.created_project_id.clone())
}

pub fn should_offer_create_project(snapshot: &StoreSnapshot, projects: &[v1::Project]) -> bool {
    projects.is_empty() && snapshot.missions.is_empty()
}

pub fn fresh_state_onboarding_step(
    snapshot: &StoreSnapshot,
    projects: &[v1::Project],
) -> OnboardingStep {
    if should_offer_create_project(snapshot, projects) {
        OnboardingStep::Project
    } else {
        OnboardingStep::Connect
    }
}

pub fn open_create_project_flow(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let mut st = ui_state().lock();
    st.project_mode = ProjectMode::CreateProject;
    drop(st);
    session.open_management(
        Some(ManagementView::Onboarding(OnboardingStep::Project)),
        cx,
    );
}

pub fn build_create_project_command(
    store: &AkortStore,
    workspace_id: &str,
    workspace_kind: &str,
) -> Result<Command, String> {
    let id = workspace_id.trim();
    if id.is_empty() {
        return Err("Workspace name or path is required".to_owned());
    }
    let kind = workspace_kind.trim();
    let kind = if kind.is_empty() { "workspace" } else { kind };
    if kind == RESERVED_WORKSPACE_KIND {
        return Err(format!(
            "Workspace kind `{RESERVED_WORKSPACE_KIND}` is reserved for import bindings"
        ));
    }
    let scope = store.scope();
    let workspace_ref = v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision: 0,
        environment_id: scope.environment_id.clone(),
    };
    let meta = v1::CommandMeta {
        client_request_id: String::new(),
        target: Some(v1::Target {
            environment_id: scope.environment_id.clone(),
            ..Default::default()
        }),
        expected_revision: 0,
        device_id: scope.device_id.clone(),
    };
    Command::create_project(Some(meta), workspace_ref).map_err(|error| error.to_string())
}

fn upsert_cached_project(env_id: &str, project: v1::Project) {
    let mut st = ui_state().lock();
    let cache = st.env_projects.entry(env_id.to_owned()).or_default();
    let project_id = project.r#ref.as_ref().map(|r| r.id.clone());
    if let Some(existing) = cache
        .projects
        .iter_mut()
        .find(|p| p.r#ref.as_ref().map(|r| &r.id) == project_id.as_ref() && project_id.is_some())
    {
        *existing = project;
    } else {
        cache.projects.push(project);
    }
}

fn merge_projects_page(env_id: &str, rows: Vec<v1::Project>) {
    let mut st = ui_state().lock();
    let cache = st.env_projects.entry(env_id.to_owned()).or_default();
    cache.projects = rows;
    cache.fetched = true;
}

pub fn merge_projects_page_for_tests(env_id: &str, rows: Vec<v1::Project>) {
    merge_projects_page(env_id, rows);
}

fn spawn_projects_refresh(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    spawn_projects_refresh_ref(session, cx);
}

fn spawn_projects_refresh_ref(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let env_id = session.snapshot.environment_id.clone();
    let rpc = session
        .store
        .client()
        .list_projects(v1::ListProjectsRequest { window: None });
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        if let Ok(Ok(response)) = handle.await {
            this.update(cx, |_session, cx| {
                merge_projects_page(&env_id, response.rows);
                cx.notify();
            })
            .ok();
        }
    })
    .detach();
}

fn record_create_project_error(
    session: &mut DesktopSession,
    message: String,
    cx: &mut Context<DesktopSession>,
) {
    let env_id = session.snapshot.environment_id.clone();
    {
        let mut st = ui_state().lock();
        st.env_projects.entry(env_id).or_default().create_feedback = Some((false, message.clone()));
    }
    session.status_notice = None;
    session.last_error = Some(message.clone());
    session.push_error_toast(message, None, cx);
}

pub fn apply_create_project_receipt(
    session: &mut DesktopSession,
    workspace_id: &str,
    workspace_kind: &str,
    receipt: &v1::Receipt,
    cx: &mut Context<DesktopSession>,
) -> Result<String, String> {
    match classify_receipt("create project", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
            let env_id = session.snapshot.environment_id.clone();
            let id = workspace_id.trim().to_owned();
            let kind = match workspace_kind.trim() {
                "" => "workspace",
                RESERVED_WORKSPACE_KIND => "workspace",
                other => other,
            };
            let real_ref = receipt.result.clone().filter(|r| !r.id.is_empty());
            let project_id = real_ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            if let Some(project_ref) = real_ref {
                let project = v1::Project {
                    r#ref: Some(project_ref),
                    name: id.clone(),
                    workspace_ref: Some(v1::Ref {
                        kind: kind.to_owned(),
                        id: id.clone(),
                        revision: 0,
                        environment_id: env_id.clone(),
                    }),
                    created_at: None,
                    settings: None,
                };
                upsert_cached_project(&env_id, project);
            }
            {
                let mut st = ui_state().lock();
                let cache = st.env_projects.entry(env_id).or_default();
                cache.created_project_id = (!project_id.is_empty()).then(|| project_id.clone());
                cache.created_project_name = Some(id);
                cache.create_feedback = Some((
                    true,
                    if project_id.is_empty() {
                        "Project created".to_owned()
                    } else {
                        format!("Project created · {project_id}")
                    },
                ));
            }
            session.last_error = None;
            session.status_notice = None;
            session.push_info_toast("Project created", None, cx);
            spawn_projects_refresh(session, cx);
            cx.notify();
            Ok(project_id)
        }
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
            record_create_project_error(session, message.clone(), cx);
            cx.notify();
            Err(message)
        }
    }
}

pub fn submit_create_project(
    session: &mut DesktopSession,
    workspace_id: &str,
    workspace_kind: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), String> {
    let cmd = match build_create_project_command(&session.store, workspace_id, workspace_kind) {
        Ok(cmd) => cmd,
        Err(error) => {
            record_create_project_error(session, error.clone(), cx);
            cx.notify();
            return Err(error);
        }
    };
    let workspace_id = workspace_id.trim().to_owned();
    let workspace_kind = workspace_kind.trim().to_owned();
    let rpc = session.store.submit(cmd);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            match outcome {
                Ok(Ok(receipt)) => {
                    let _ = apply_create_project_receipt(
                        session,
                        &workspace_id,
                        &workspace_kind,
                        &receipt,
                        cx,
                    );
                }
                Ok(Err(error)) => {
                    record_create_project_error(session, format!("create project: {error}"), cx);
                }
                Err(join) => {
                    record_create_project_error(session, format!("create project: {join}"), cx);
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    Ok(())
}

fn onboarding_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let input = input_for(
        PROJECT_INPUT_KEY,
        TextInputConfig::single_line("Path to a repository or workspace folder"),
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

fn harness_connection(harness: &v1::Harness) -> v1::HarnessConnection {
    harness
        .connection
        .and_then(|c| v1::HarnessConnection::try_from(c).ok())
        .unwrap_or(v1::HarnessConnection::Available)
}

fn any_harness_connected(snapshot: &StoreSnapshot) -> bool {
    snapshot
        .harnesses
        .values()
        .any(|h| harness_connection(h) == v1::HarnessConnection::Connected)
}

fn provider_live_status(snapshot: &StoreSnapshot, key: &str) -> (v1::HarnessConnection, usize) {
    if key == "acp" {
        let mut has_connected = false;
        let mut has_disabled = false;
        let mut acp_keys = HashSet::new();
        acp_keys.insert("acp");
        for h in snapshot.harnesses.values() {
            if h.adapter_key == "acp" || h.harness_key == "acp" {
                acp_keys.insert(h.harness_key.as_str());
                match harness_connection(h) {
                    v1::HarnessConnection::Connected => has_connected = true,
                    v1::HarnessConnection::Disabled => has_disabled = true,
                    _ => {}
                }
            }
        }
        let conn = if has_connected {
            v1::HarnessConnection::Connected
        } else if has_disabled {
            v1::HarnessConnection::Disabled
        } else {
            v1::HarnessConnection::Available
        };
        let acct_count = snapshot
            .accounts
            .values()
            .filter(|a| acp_keys.contains(a.harness_key.as_str()))
            .count();
        return (conn, acct_count);
    }

    let conn = snapshot
        .harnesses
        .get(key)
        .or_else(|| {
            snapshot
                .harnesses
                .values()
                .find(|h| h.harness_key == key || h.adapter_key == key)
        })
        .map(harness_connection)
        .unwrap_or(v1::HarnessConnection::Available);
    let acct_count = snapshot
        .accounts
        .values()
        .filter(|a| a.harness_key == key)
        .count();
    (conn, acct_count)
}

fn step_index_of(step: OnboardingStep) -> usize {
    match step {
        OnboardingStep::Connect => 0,
        OnboardingStep::Project => 1,
        OnboardingStep::Stages => 2,
        OnboardingStep::Launch => 3,
    }
}

fn render_brand_header(step: OnboardingStep, bump: f32) -> Div {
    let step_idx = step_index_of(step);
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(crate::brand::pin_block_mark(22.0))
                .child(components::heading(18.0 + bump, "Welcome to Akort")),
        )
        .child(
            div()
                .bg(theme::NAV)
                .border_1()
                .border_color(theme::LINE)
                .rounded(px(6.0))
                .px(px(8.0))
                .py(px(3.0))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!("STEP {:02} / 04", step_idx + 1),
                )),
        )
}

fn render_stepper(
    step: OnboardingStep,
    providers_complete: bool,
    projects_complete: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut bar = div()
        .flex()
        .flex_row()
        .w_full()
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .rounded(px(8.0))
        .overflow_hidden();

    for (idx, spec) in ONBOARDING_STEPS.iter().enumerate() {
        let active = step == spec.step;
        let completed = match spec.step {
            OnboardingStep::Connect => providers_complete,
            OnboardingStep::Project => projects_complete,
            OnboardingStep::Stages | OnboardingStep::Launch => false,
        };
        let target = spec.step;

        let indicator: AnyElement = if completed {
            components::any(components::icon(
                "circle-check",
                12.0,
                AgentState::Running.color(),
            ))
        } else {
            components::any(components::mono(
                theme::size::MONO_COUNTER + bump,
                if active {
                    theme::PRIMARY
                } else {
                    theme::TERTIARY
                },
                spec.number,
            ))
        };

        let mut tab = div()
            .id(spec.id)
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .cursor_pointer()
            .bg(if active { theme::RAISED } else { theme::NAV });

        if !active {
            tab = tab.hover(|s| s.bg(theme::PANEL).text_color(theme::BODY));
        }

        tab = tab
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .px(px(10.0))
                    .py(px(10.0))
                    .child(indicator)
                    .child(
                        components::text(
                            theme::size::CHROME + bump,
                            if active { theme::INK } else { theme::MUTED },
                            spec.label,
                        )
                        .font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .h(px(2.0))
                    .bg(if active { theme::PRIMARY } else { theme::NAV }),
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.open_management(Some(ManagementView::Onboarding(target)), cx);
            }));

        if idx > 0 {
            bar = bar.child(components::hairline_v());
        }
        bar = bar.child(tab);
    }

    bar
}

fn render_project_mode_toggle(
    project_mode: ProjectMode,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let make_segment = |id: &'static str, label: &'static str, mode: ProjectMode| {
        let active = project_mode == mode;
        let mut seg = div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .px(px(10.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(if active { theme::RAISED } else { theme::PANEL })
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    if active { theme::INK } else { theme::MUTED },
                    label,
                )
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                }),
            );
        if !active {
            seg = seg.hover(|s| s.text_color(theme::BODY));
        }
        seg.on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
            ui_state().lock().project_mode = mode;
            cx.notify();
        }))
    };

    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(2.0))
        .p(px(3.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(make_segment(
            "onboard-mode-create",
            "New project",
            ProjectMode::CreateProject,
        ))
        .child(make_segment(
            "onboard-mode-import",
            "Import existing",
            ProjectMode::ImportExisting,
        ))
}

struct InstrumentCardProps {
    geo: OnboardingStageGeometry,
    title: SharedString,
    subtitle: SharedString,
    header_right: Option<AnyElement>,
    body: Div,
    footer_left: AnyElement,
    footer_right: AnyElement,
    bump: f32,
}

fn render_instrument_card(props: InstrumentCardProps) -> Div {
    let InstrumentCardProps {
        geo,
        title,
        subtitle,
        header_right,
        body,
        footer_left,
        footer_right,
        bump,
    } = props;
    let pad_x = if geo.compact { 18.0 } else { 24.0 };
    let header_py = if geo.compact { 12.0 } else { 18.0 };
    let body_py = if geo.compact { 12.0 } else { 20.0 };
    let body_gap = if geo.compact { 10.0 } else { 14.0 };
    let footer_py = if geo.compact { 10.0 } else { 14.0 };

    let mut header_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(pad_x))
        .py(px(header_py))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .min_w_0()
                .flex_1()
                .child(components::heading(16.5 + bump, title))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    subtitle,
                )),
        );
    if let Some(right) = header_right {
        header_row = header_row.child(right);
    }

    let body_band = body
        .px(px(pad_x))
        .py(px(body_py))
        .flex()
        .flex_col()
        .gap(px(body_gap));

    let footer_band = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(pad_x))
        .py(px(footer_py))
        .child(footer_left)
        .child(footer_right);

    div()
        .flex()
        .flex_col()
        .w_full()
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .rounded(px(10.0))
        .overflow_hidden()
        .child(header_row)
        .child(components::hairline_h())
        .child(body_band)
        .child(components::hairline_h())
        .child(footer_band)
}

/// Strictly first-run welcome onboarding.
pub fn render_onboarding(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let step = match session.active_management {
        Some(ManagementView::Onboarding(step)) => step,
        _ => OnboardingStep::Connect,
    };
    let bump = layout.type_bump;
    let geo = onboarding_stage_geometry(layout);
    let all_projects = session.all_projects();
    let providers_complete = any_harness_connected(&session.snapshot);
    let projects_complete = !all_projects.is_empty();
    let project_mode = ui_state().lock().project_mode;

    if step == OnboardingStep::Project && project_mode == ProjectMode::ImportExisting {
        return div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::BG)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .w_full()
                    .bg(theme::NAV)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .child(
                        div()
                            .w(px(geo.container_w))
                            .py(px(12.0))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(render_brand_header(step, bump))
                            .child(render_stepper(
                                step,
                                providers_complete,
                                projects_complete,
                                bump,
                                cx,
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .w_full()
                    .px(px(16.0))
                    .py(px(8.0))
                    .bg(theme::BG)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .child(render_project_mode_toggle(project_mode, bump, cx))
                    .child(
                        components::secondary_button("import-next", "Continue to workflow")
                            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                s.open_management(
                                    Some(ManagementView::Onboarding(OnboardingStep::Stages)),
                                    cx,
                                );
                            })),
                    ),
            )
            .child(div().flex_1().min_h_0().w_full().child(
                crate::views::import_wizard::render_import_wizard(session, layout, cx),
            ))
            .into_any_element();
    }

    let card = match step {
        OnboardingStep::Connect => render_step_connect(session, geo, bump, cx),
        OnboardingStep::Project => {
            render_step_project(session, geo, bump, &all_projects, projects_complete, cx)
        }
        OnboardingStep::Stages => render_step_stages(geo, bump, cx),
        OnboardingStep::Launch => render_step_launch(session, geo, bump, &all_projects, cx),
    };

    div()
        .id("onboarding-scroll")
        .flex()
        .flex_col()
        .items_center()
        .flex_1()
        .min_h_0()
        .size_full()
        .bg(theme::BG)
        .overflow_y_scroll()
        .child(
            div()
                .w(px(geo.container_w))
                .pt(px(geo.top_pad))
                .pb(px(if geo.compact { 16.0 } else { 36.0 }))
                .flex()
                .flex_col()
                .gap(px(if geo.compact { 10.0 } else { 14.0 }))
                .child(render_brand_header(step, bump))
                .child(render_stepper(
                    step,
                    providers_complete,
                    projects_complete,
                    bump,
                    cx,
                ))
                .child(card),
        )
        .into_any_element()
}

fn render_step_connect(
    session: &DesktopSession,
    geo: OnboardingStageGeometry,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let connected_count = session
        .snapshot
        .harnesses
        .values()
        .filter(|h| harness_connection(h) == v1::HarnessConnection::Connected)
        .count();
    let available_count = session
        .snapshot
        .harnesses
        .values()
        .filter(|h| harness_connection(h) == v1::HarnessConnection::Available)
        .count();
    let total_accounts = session.snapshot.accounts.len();

    let status_summary = if connected_count > 0 {
        format!("{connected_count} connected · {available_count} available")
    } else if available_count > 0 {
        format!("{available_count} providers available · click any card to configure")
    } else {
        "Click any provider below to connect credentials or configure a custom agent".to_owned()
    };
    let account_summary = if total_accounts == 1 {
        "1 linked account".to_owned()
    } else if total_accounts > 1 {
        format!("{total_accounts} linked accounts")
    } else {
        "No accounts linked yet".to_owned()
    };

    let status_strip = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(7.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(components::icon(
                    if connected_count > 0 {
                        "circle-check"
                    } else {
                        "sliders-horizontal"
                    },
                    13.0,
                    if connected_count > 0 {
                        AgentState::Running.color()
                    } else {
                        theme::TERTIARY
                    },
                ))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    status_summary,
                )),
        )
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            account_summary,
        ));

    let mut grid = div().flex().flex_col().gap(px(10.0)).w_full();
    for row_specs in &PROVIDER_ROWS {
        let mut row = div().flex().flex_row().gap(px(10.0)).w_full();
        for spec in row_specs {
            let (conn, acct_count) = provider_live_status(&session.snapshot, spec.key);
            let (status_icon, status_color, status_text) = match conn {
                v1::HarnessConnection::Connected => (
                    "circle-check",
                    AgentState::Running.color(),
                    if acct_count == 1 {
                        "Connected · 1 account".to_owned()
                    } else if acct_count > 1 {
                        format!("Connected · {acct_count} accounts")
                    } else {
                        "Connected".to_owned()
                    },
                ),
                v1::HarnessConnection::Disabled => ("ban", theme::TERTIARY, "Disabled".to_owned()),
                _ => ("circle-dot", theme::MUTED, "Available".to_owned()),
            };

            row = row.child(
                div()
                    .id(SharedString::from(format!("onboard-provider-{}", spec.key)))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.0))
                    .p(px(14.0))
                    .rounded(px(8.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
                    .cursor_pointer()
                    .child(components::title(13.0 + bump, spec.name))
                    .child(components::text(
                        11.5 + bump,
                        theme::TERTIARY,
                        spec.subtitle,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .pt(px(6.0))
                            .child(components::icon(status_icon, 12.0, status_color))
                            .child(components::text(
                                theme::size::TRAY_LABEL + bump,
                                status_color,
                                status_text,
                            )),
                    )
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.open_management(Some(ManagementView::Routing(RoutingTab::Registry)), cx);
                    })),
            );
        }
        grid = grid.child(row);
    }

    let note = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(10.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::HAIRLINE)
        .child(components::icon("info", 13.0, theme::TERTIARY))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Configure account pools, fallback chains, and rate-limit routing anytime in Routing & Accounts.",
        ));

    let body = div().child(status_strip).child(grid).child(note);

    let footer_left = components::any(
        components::secondary_button("onboard-open-routing", "Routing & Accounts").on_click(
            cx.listener(|s, _: &ClickEvent, _, cx| {
                s.open_management(Some(ManagementView::Routing(RoutingTab::Pools)), cx);
            }),
        ),
    );
    let footer_right = components::any(
        components::primary_button("onboard-next-import", "Continue to project").on_click(
            cx.listener(|s, _: &ClickEvent, _, cx| {
                s.open_management(
                    Some(ManagementView::Onboarding(OnboardingStep::Project)),
                    cx,
                );
            }),
        ),
    );

    render_instrument_card(InstrumentCardProps {
        geo,
        title: "Connect your AI providers".into(),
        subtitle:
            "Route threads across your existing subscriptions, local models, or custom ACP agents."
                .into(),
        header_right: None,
        body,
        footer_left,
        footer_right,
        bump,
    })
}

fn render_step_project(
    session: &DesktopSession,
    geo: OnboardingStageGeometry,
    bump: f32,
    cached_projects: &[v1::Project],
    has_any_project: bool,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let env_id = session.snapshot.environment_id.clone();
    let (project_mode, workspace_kind, create_feedback, need_initial_fetch) = {
        let mut st = ui_state().lock();
        let mode = st.project_mode;
        let kind = st.workspace_kind;
        let cache = st.env_projects.entry(env_id.clone()).or_default();
        let need_fetch = !cache.fetched;
        if need_fetch {
            cache.fetched = true;
        }
        (mode, kind, cache.create_feedback.clone(), need_fetch)
    };
    if need_initial_fetch {
        spawn_projects_refresh_ref(session, cx);
    }

    let input = onboarding_input(cx);
    let detected_repos = cached_detected_repos();
    let import_sources = cached_detected_import_sources();

    let mut kind_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .flex_wrap();
    for (kind, icon_name) in [("local_repo", "folder-git-2"), ("workspace", "folder")] {
        let active = workspace_kind == kind;
        let mut chip = div()
            .id(SharedString::from(format!("onboard-kind-{kind}")))
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap(px(6.0))
            .h(px(26.0))
            .px(px(10.0))
            .rounded_full()
            .border_1()
            .cursor_pointer()
            .child(components::icon(
                icon_name,
                12.0,
                if active { theme::INK } else { theme::TERTIARY },
            ))
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    if active { theme::INK } else { theme::MUTED },
                    workspace_kind_label(kind),
                )
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                }),
            );
        if active {
            chip = chip
                .bg(theme::TINT)
                .border_color(theme::PRIMARY)
                .hover(|s| s.border_color(theme::FOCUS));
        } else {
            chip = chip
                .bg(theme::BG)
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE));
        }
        kind_row = kind_row.child(chip.on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
            ui_state().lock().workspace_kind = kind;
            cx.notify();
        })));
    }

    let submit_btn: AnyElement = if has_any_project {
        components::any(
            components::secondary_button("onboard-create-project", "Add project")
                .h(px(36.0))
                .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                    let kind = ui_state().lock().workspace_kind;
                    let raw = onboarding_input(cx).read(cx).text().to_owned();
                    let _ = submit_create_project(session, &raw, kind, cx);
                })),
        )
    } else {
        components::any(
            components::primary_button("onboard-create-project", "Create project")
                .h(px(36.0))
                .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                    let kind = ui_state().lock().workspace_kind;
                    let raw = onboarding_input(cx).read(cx).text().to_owned();
                    let _ = submit_create_project(session, &raw, kind, cx);
                })),
        )
    };

    let helper_text = if workspace_kind == "local_repo" {
        "Path to a Git repository on this machine, e.g. /home/you/code/my-app"
    } else {
        "Workspace name or folder path, e.g. /home/you/code/my-workspace"
    };

    let mut form = div()
        .flex()
        .flex_col()
        .gap(px(if geo.compact { 8.0 } else { 12.0 }))
        .p(px(if geo.compact { 12.0 } else { 16.0 }))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .flex_wrap()
                .child(components::section_label("PROJECT LOCATION"))
                .child(kind_row),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .flex_1()
                        .min_w_0()
                        .h(px(36.0))
                        .px(px(10.0))
                        .rounded(px(7.0))
                        .bg(theme::BG)
                        .border_1()
                        .border_color(theme::INPUT_EDGE)
                        .child(components::icon(
                            if workspace_kind == "local_repo" {
                                "folder-git-2"
                            } else {
                                "folder"
                            },
                            14.0,
                            theme::TERTIARY,
                        ))
                        .child(div().flex_1().min_w_0().child(input.clone())),
                )
                .child(submit_btn),
        )
        .child(components::text(11.5 + bump, theme::TERTIARY, helper_text));

    if !detected_repos.is_empty() {
        let mut repo_chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
        for (idx, repo) in detected_repos.into_iter().enumerate() {
            let full_path = repo.full_path.clone();
            let tooltip_path = repo.display_path.clone();
            repo_chips = repo_chips.child(
                div()
                    .id(SharedString::from(format!("onboard-repo-pick-{idx}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(theme::BG)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
                    .cursor_pointer()
                    .tooltip(components::text_tooltip(tooltip_path))
                    .child(components::icon("folder-git-2", 12.0, theme::TERTIARY))
                    .child(components::title(
                        theme::size::CHROME_SMALL + bump,
                        repo.name,
                    ))
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        ui_state().lock().workspace_kind = "local_repo";
                        let input = onboarding_input(cx);
                        let next_path = full_path.clone();
                        input.update(cx, |ti, cx| ti.set_text(next_path, cx));
                        cx.notify();
                    })),
            );
        }
        form = form.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .pt(px(4.0))
                .child(components::section_label("DETECTED REPOSITORIES"))
                .child(repo_chips),
        );
    }

    let mut body = div().child(form);

    if let Some((ok, message)) = create_feedback {
        let (bg, fg, icon) = if ok {
            (
                theme::STATUS_POSITIVE,
                AgentState::Running.color(),
                "circle-check",
            )
        } else {
            (theme::STATUS_RED, AgentState::Failed.color(), "circle-x")
        };
        let mut banner = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(8.0))
            .bg(bg)
            .border_1()
            .border_color(fg)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(components::icon(icon, 13.0, fg))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        fg,
                        message,
                    )),
            );
        if ok {
            banner = banner.child(
                components::secondary_button("onboard-start-thread-shortcut", "Start thread")
                    .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                        session.open_management(
                            Some(ManagementView::Onboarding(OnboardingStep::Launch)),
                            cx,
                        );
                    })),
            );
        }
        body = body.child(banner);
    }

    if !cached_projects.is_empty() {
        let max_inline_projects = 3;
        let row_py = if geo.compact { 6.0 } else { 8.0 };
        let mut rows = div().flex().flex_col().gap(px(6.0));
        for project in cached_projects.iter().take(max_inline_projects) {
            let kind = project
                .workspace_ref
                .as_ref()
                .map(|r| r.kind.as_str())
                .unwrap_or("workspace");
            let location = project
                .workspace_ref
                .as_ref()
                .map(|r| r.id.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| project.r#ref.as_ref().map(|r| r.id.clone()))
                .unwrap_or_default();
            let row_icon = if kind == "workspace" {
                "folder"
            } else {
                "folder-git-2"
            };
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(12.0))
                    .py(px(row_py))
                    .rounded(px(7.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(components::icon(row_icon, 13.0, theme::TERTIARY))
                            .child(components::title(
                                theme::size::CHROME_SMALL + bump,
                                project.name.clone(),
                            ))
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(theme::RAISED)
                                    .border_1()
                                    .border_color(theme::LINE)
                                    .child(components::text(
                                        theme::size::MONO_COUNTER + bump,
                                        theme::MUTED,
                                        workspace_kind_short_label(kind),
                                    )),
                            ),
                    )
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::TERTIARY,
                        location,
                    )),
            );
        }
        if cached_projects.len() > max_inline_projects {
            rows = rows.child(components::text(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                format!(
                    "+{} more in sidebar",
                    cached_projects.len() - max_inline_projects
                ),
            ));
        }
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::section_label(format!(
                            "PROJECTS ({})",
                            cached_projects.len()
                        )))
                        .child(
                            components::secondary_button("onboard-refresh-projects", "Refresh")
                                .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                                    spawn_projects_refresh_ref(session, cx);
                                })),
                        ),
                )
                .child(rows),
        );
    }

    let import_detail: AnyElement = if !import_sources.is_empty() {
        let mut chips = div().flex().flex_row().flex_wrap().gap(px(6.0));
        for src in import_sources {
            chips = chips.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .bg(theme::BG)
                    .border_1()
                    .border_color(theme::LINE)
                    .child(components::icon(src.icon, 11.0, theme::TERTIARY))
                    .child(components::text(
                        theme::size::TRAY_LABEL + bump,
                        theme::BODY,
                        src.label,
                    ))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::TERTIARY,
                        src.display_path,
                    )),
            );
        }
        components::any(chips)
    } else {
        components::any(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Import history from T3 Code, Claude Code, or Codex CLI.",
        ))
    };

    body = body.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(14.0))
            .py(px(if geo.compact { 9.0 } else { 12.0 }))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::HAIRLINE)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .min_w_0()
                    .flex_1()
                    .child(components::title(
                        theme::size::CHROME + bump,
                        "Already using another coding tool?",
                    ))
                    .child(import_detail),
            )
            .child(
                components::secondary_button("onboard-quick-import", "Import existing").on_click(
                    cx.listener(|_s, _: &ClickEvent, _, cx| {
                        ui_state().lock().project_mode = ProjectMode::ImportExisting;
                        cx.notify();
                    }),
                ),
            ),
    );

    let title = if has_any_project {
        "Add a project"
    } else {
        "Add your first project"
    };
    let footer_left = components::any(
        components::secondary_button("import-back", "Back").on_click(cx.listener(
            |s, _: &ClickEvent, _, cx| {
                s.open_management(
                    Some(ManagementView::Onboarding(OnboardingStep::Connect)),
                    cx,
                );
            },
        )),
    );
    let footer_right = if has_any_project {
        components::any(
            components::primary_button("import-next", "Continue to workflow").on_click(
                cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Stages)), cx);
                }),
            ),
        )
    } else {
        components::any(
            components::secondary_button("import-next", "Continue to workflow").on_click(
                cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Stages)), cx);
                }),
            ),
        )
    };

    render_instrument_card(InstrumentCardProps {
        geo,
        title: title.into(),
        subtitle:
            "Point Akort at a local Git repository or workspace folder, or import existing work."
                .into(),
        header_right: Some(components::any(render_project_mode_toggle(
            project_mode,
            bump,
            cx,
        ))),
        body,
        footer_left,
        footer_right,
        bump,
    })
}

fn render_step_stages(
    geo: OnboardingStageGeometry,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let enabled = ui_state().lock().enabled_stages;
    let enabled_count = enabled.iter().filter(|&&b| b).count();
    let active_sequence = WORKFLOW_STAGES
        .iter()
        .enumerate()
        .filter_map(|(idx, spec)| enabled[idx].then_some(spec.name))
        .collect::<Vec<_>>()
        .join(" → ");

    let mut grid = div().flex().flex_col().gap(px(10.0)).w_full();
    for row_chunk in WORKFLOW_STAGES.chunks(3) {
        let mut row = div().flex().flex_row().gap(px(10.0)).w_full();
        for spec in row_chunk {
            let idx = WORKFLOW_STAGES
                .iter()
                .position(|s| s.name == spec.name)
                .unwrap_or(0);
            let is_on = enabled[idx];
            let mut tile = div()
                .id(SharedString::from(format!("stage-pill-{}", spec.name)))
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(6.0))
                .p(px(14.0))
                .rounded(px(8.0))
                .border_1()
                .cursor_pointer();
            if is_on {
                tile = tile
                    .bg(theme::PANEL)
                    .border_color(theme::PRIMARY.alpha(0.55))
                    .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE));
            } else {
                tile = tile
                    .bg(theme::BG)
                    .border_color(theme::HAIRLINE)
                    .hover(|s| s.bg(theme::PANEL).border_color(theme::CARD_EDGE));
            }
            tile = tile
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    if is_on {
                                        theme::TERTIARY
                                    } else {
                                        theme::DISABLED
                                    },
                                    spec.index,
                                ))
                                .child(components::icon(
                                    spec.icon,
                                    13.0,
                                    if is_on { theme::BODY } else { theme::DISABLED },
                                )),
                        )
                        .child(components::icon(
                            if is_on { "square-check" } else { "square" },
                            14.0,
                            if is_on {
                                AgentState::Running.color()
                            } else {
                                theme::DISABLED
                            },
                        )),
                )
                .child(
                    components::text(
                        13.0 + bump,
                        if is_on { theme::INK } else { theme::TERTIARY },
                        spec.name,
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .child(components::text(
                    11.5 + bump,
                    if is_on { theme::MUTED } else { theme::TERTIARY },
                    spec.description,
                ))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    {
                        let mut st = ui_state().lock();
                        let next = !st.enabled_stages[idx];
                        if next || st.enabled_stages.iter().filter(|&&b| b).count() > 1 {
                            st.enabled_stages[idx] = next;
                        }
                    }
                    cx.notify();
                }));
            row = row.child(tile);
        }
        grid = grid.child(row);
    }

    let count_text = if enabled_count == 1 {
        "1 / 6 enabled · At least 1 required".to_owned()
    } else {
        format!("{enabled_count} / 6 enabled")
    };

    let flow_bar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .flex_1()
                .child(components::section_label("ACTIVE FLOW"))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::BODY,
                    active_sequence,
                )),
        )
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            count_text,
        ));

    let body = div().child(grid).child(flow_bar);

    let footer_left = components::any(
        div()
            .flex()
            .flex_row()
            .gap(px(8.0))
            .child(
                components::secondary_button("stages-back", "Back").on_click(cx.listener(
                    |s, _: &ClickEvent, _, cx| {
                        s.open_management(
                            Some(ManagementView::Onboarding(OnboardingStep::Project)),
                            cx,
                        );
                    },
                )),
            )
            .child(
                components::secondary_button("stages-restore", "Restore defaults").on_click(
                    cx.listener(|_s, _: &ClickEvent, _, cx| {
                        ui_state().lock().enabled_stages = [true; 6];
                        cx.notify();
                    }),
                ),
            ),
    );
    let footer_right = components::any(
        components::primary_button("stages-next", "Continue to launch").on_click(cx.listener(
            |s, _: &ClickEvent, _, cx| {
                s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Launch)), cx);
            },
        )),
    );

    render_instrument_card(InstrumentCardProps {
        geo,
        title: "Default workflow stages".into(),
        subtitle: "Choose the stages Akort tracks for new threads. You can override these per thread anytime."
            .into(),
        header_right: None,
        body,
        footer_left,
        footer_right,
        bump,
    })
}

fn render_step_launch(
    session: &DesktopSession,
    geo: OnboardingStageGeometry,
    bump: f32,
    cached_projects: &[v1::Project],
    cx: &mut Context<DesktopSession>,
) -> Div {
    let env_id = session.snapshot.environment_id.clone();
    let (created_project_id, created_project_name, enabled_stages) = {
        let st = ui_state().lock();
        let (pid, pname) = st
            .env_projects
            .get(&env_id)
            .map(|cache| {
                (
                    cache.created_project_id.clone(),
                    cache.created_project_name.clone(),
                )
            })
            .unwrap_or((None, None));
        (pid, pname, st.enabled_stages)
    };

    let fallback_project = cached_projects.first().or_else(|| session.projects.first());
    let launch_project_id = created_project_id.clone().or_else(|| {
        fallback_project
            .and_then(|p| p.r#ref.as_ref())
            .map(|r| r.id.clone())
            .filter(|id| !id.is_empty())
    });
    let matched_project = launch_project_id
        .as_deref()
        .and_then(|pid| {
            cached_projects
                .iter()
                .chain(session.projects.iter())
                .find(|p| p.r#ref.as_ref().map(|r| r.id.as_str()) == Some(pid))
        })
        .or(fallback_project);

    let project_display = if let Some(project) = matched_project {
        let kind = project
            .workspace_ref
            .as_ref()
            .map(|r| r.kind.as_str())
            .unwrap_or("workspace");
        let name = if !project.name.is_empty() {
            project.name.clone()
        } else {
            created_project_name
                .clone()
                .or_else(|| launch_project_id.clone())
                .unwrap_or_else(|| "Project".to_owned())
        };
        Some((name, workspace_kind_short_label(kind)))
    } else {
        created_project_name
            .or_else(|| launch_project_id.clone())
            .map(|name| (name, "Workspace"))
    };

    let mut connected_harnesses: Vec<(usize, String)> = session
        .snapshot
        .harnesses
        .values()
        .filter(|h| harness_connection(h) == v1::HarnessConnection::Connected)
        .map(|h| {
            let rank = match h.harness_key.as_str() {
                "claude" => 0,
                "codex" => 1,
                "opencode" => 2,
                "antigravity" => 3,
                "local-v1" => 4,
                _ => 5,
            };
            let name = if !h.label.is_empty() {
                h.label.clone()
            } else {
                h.harness_key.clone()
            };
            (rank, name)
        })
        .collect();
    connected_harnesses.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
    });
    let connected_names: Vec<String> = connected_harnesses.into_iter().map(|(_, n)| n).collect();
    let providers_text = if connected_names.is_empty() {
        "Ready · Configure anytime in Routing & Accounts".to_owned()
    } else if connected_names.len() > 4 {
        format!(
            "{} connected · {} +{} more",
            connected_names.len(),
            connected_names[..4].join(", "),
            connected_names.len() - 4
        )
    } else {
        format!(
            "{} connected · {}",
            connected_names.len(),
            connected_names.join(", ")
        )
    };

    let enabled_names: Vec<&'static str> = WORKFLOW_STAGES
        .iter()
        .enumerate()
        .filter_map(|(idx, spec)| enabled_stages[idx].then_some(spec.name))
        .collect();
    let workflow_text = format!("{} ({})", enabled_names.join(" → "), enabled_names.len());

    let summary_row = |icon_name: &'static str,
                       label: &'static str,
                       value: AnyElement,
                       action_id: &'static str,
                       action_label: &'static str,
                       target: OnboardingStep,
                       cx: &mut Context<DesktopSession>| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .px(px(16.0))
            .py(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .min_w_0()
                    .flex_1()
                    .child(components::icon(icon_name, 14.0, theme::TERTIARY))
                    .child(
                        div()
                            .w(px(84.0))
                            .flex_none()
                            .child(components::title(theme::size::CHROME + bump, label)),
                    )
                    .child(div().min_w_0().flex_1().child(value)),
            )
            .child(
                components::secondary_button(action_id, action_label).on_click(cx.listener(
                    move |s, _: &ClickEvent, _, cx| {
                        s.open_management(Some(ManagementView::Onboarding(target)), cx);
                    },
                )),
            )
    };

    let project_value: AnyElement = match &project_display {
        Some((name, kind_badge)) => components::any(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::title(
                    theme::size::CHROME_SMALL + bump,
                    name.clone(),
                ))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::LINE)
                        .child(components::text(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            *kind_badge,
                        )),
                ),
        ),
        None => components::any(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Not selected yet — choose in New thread",
        )),
    };

    let summary_card = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(summary_row(
            "sliders-horizontal",
            "Providers",
            components::any(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                providers_text,
            )),
            "onboard-summary-edit-providers",
            "Edit",
            OnboardingStep::Connect,
            cx,
        ))
        .child(components::hairline_h())
        .child(summary_row(
            "folder-git-2",
            "Project",
            project_value,
            "onboard-summary-edit-project",
            if project_display.is_some() {
                "Edit"
            } else {
                "Add"
            },
            OnboardingStep::Project,
            cx,
        ))
        .child(components::hairline_h())
        .child(summary_row(
            "workflow",
            "Workflow",
            components::any(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::BODY,
                workflow_text,
            )),
            "onboard-summary-edit-stages",
            "Edit",
            OnboardingStep::Stages,
            cx,
        ));

    let reassurance = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(8.0))
        .bg(theme::BG)
        .border_1()
        .border_color(theme::HAIRLINE)
        .child(components::icon(
            "shield-check",
            14.0,
            AgentState::Running.color(),
        ))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Repositories, git worktrees, and execution stay local on this machine. Model requests go only to providers you enable.",
        ));

    let body = div().child(summary_card).child(reassurance);

    let footer_left = components::any(
        div()
            .flex()
            .flex_row()
            .gap(px(8.0))
            .child(
                components::secondary_button("launch-back", "Back").on_click(cx.listener(
                    |s, _: &ClickEvent, _, cx| {
                        s.open_management(
                            Some(ManagementView::Onboarding(OnboardingStep::Stages)),
                            cx,
                        );
                    },
                )),
            )
            .child(
                components::secondary_button("onboard-new-thread-popover", "New thread…").on_click(
                    cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.open_management(None, cx);
                        s.open_new_thread_popover(cx);
                    }),
                ),
            ),
    );
    let footer_right = components::any(
        components::primary_button("onboard-launch-thread", "Start thread").on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| {
                let has_active_mission = !s.active_mission_id.is_empty()
                    && s.snapshot.missions.contains_key(&s.active_mission_id);
                if has_active_mission {
                    s.open_management(None, cx);
                    return;
                }
                if let Some(project_id) = launch_project_id.clone() {
                    let env_id = s.snapshot.environment_id.clone();
                    s.create_thread(
                        project_id,
                        v1::WorktreePolicy::SharedCheckout,
                        env_id,
                        String::new(),
                        None,
                        cx,
                    );
                }
                s.open_management(None, cx);
            },
        )),
    );

    render_instrument_card(InstrumentCardProps {
        geo,
        title: "Ready to start".into(),
        subtitle: "Review your setup and start your first thread on this machine.".into(),
        header_right: None,
        body,
        footer_left,
        footer_right,
        bump,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{LayoutMode, Rect};

    fn test_layout(w: f32, h: f32, rail_w: Option<f32>) -> LayoutRects {
        LayoutRects {
            mode: LayoutMode::Laptop,
            window: Rect::new(0.0, 0.0, w, h),
            chrome: Rect::new(0.0, 0.0, w, 40.0),
            rail: rail_w.map(|rw| Rect::new(0.0, 40.0, rw, h - 74.0)),
            folded: false,
            coordinator: Rect::default(),
            jump_strip: Rect::default(),
            reading_column: Rect::default(),
            composer: Rect::default(),
            panel: Rect::default(),
            panel_toolbar: Rect::default(),
            panel_body: Rect::default(),
            status: Rect::new(0.0, h - 34.0, w, 34.0),
            splitter: None,
            splitter_grip: None,
            management_list: None,
            management_detail: None,
            type_bump: 0.0,
            composer_radius: 10.0,
        }
    }

    #[test]
    fn onboarding_steps_copy_is_clean_and_jargon_free() {
        assert_eq!(ONBOARDING_STEPS.len(), 4);
        assert_eq!(ONBOARDING_STEPS[0].label, "Providers");
        assert_eq!(ONBOARDING_STEPS[1].label, "Project");
        assert_eq!(ONBOARDING_STEPS[2].label, "Workflow");
        assert_eq!(ONBOARDING_STEPS[3].label, "Start");

        let mut all_copy = Vec::new();
        for s in &ONBOARDING_STEPS {
            all_copy.push(s.label);
        }
        for row in &PROVIDER_ROWS {
            for p in row {
                all_copy.push(p.name);
                all_copy.push(p.subtitle);
            }
        }
        for stage in &WORKFLOW_STAGES {
            all_copy.push(stage.name);
            all_copy.push(stage.description);
        }

        let banned = [
            "demo seed",
            "fresh state",
            "stage track",
            "guided",
            "dense",
            "launch 4",
            "mission",
            "shift+enter",
            "snooze",
            "settled",
            "schedules",
            "unsettle",
            "barrier armed",
            "hand-up",
            "origin wal",
        ];
        let joined = all_copy.join(" ").to_ascii_lowercase();
        for term in banned {
            assert!(!joined.contains(term), "banned term `{term}` found in copy");
        }
    }

    #[test]
    fn onboarding_stage_geometry_centers_wide_and_fits_laptop_and_portrait() {
        let wide = onboarding_stage_geometry(&test_layout(2560.0, 1440.0, Some(270.0)));
        assert_eq!(wide.container_w, 780.0);
        assert!(!wide.compact);
        assert!(wide.top_pad >= 32.0 && wide.top_pad <= 180.0);

        let laptop = onboarding_stage_geometry(&test_layout(1440.0, 900.0, Some(236.0)));
        assert_eq!(laptop.container_w, 780.0);
        assert!(!laptop.compact);
        assert!(laptop.top_pad >= 18.0 && laptop.top_pad <= 44.0);

        let compact_laptop = onboarding_stage_geometry(&test_layout(1280.0, 800.0, Some(236.0)));
        assert_eq!(compact_laptop.container_w, 780.0);
        assert!(compact_laptop.compact);
        assert!(compact_laptop.top_pad >= 12.0 && compact_laptop.top_pad <= 20.0);

        let portrait = onboarding_stage_geometry(&test_layout(640.0, 720.0, None));
        assert_eq!(portrait.container_w, 584.0);
        assert!(portrait.compact);
        assert!(portrait.top_pad >= 12.0 && portrait.top_pad <= 20.0);
    }

    #[test]
    fn workspace_kind_labels_are_human_readable() {
        assert_eq!(workspace_kind_label("local_repo"), "Local repository");
        assert_eq!(workspace_kind_label("workspace"), "Workspace folder");
        assert_eq!(
            workspace_kind_label(RESERVED_WORKSPACE_KIND),
            "Imported repository"
        );
        assert_eq!(workspace_kind_label("other"), "Workspace");
        assert_eq!(workspace_kind_short_label("local_repo"), "Local repo");
        assert_eq!(workspace_kind_short_label("workspace"), "Workspace");
        assert_eq!(
            workspace_kind_short_label(RESERVED_WORKSPACE_KIND),
            "Imported"
        );
    }

    #[test]
    fn discover_local_git_repos_and_import_sources_are_bounded_and_read_only() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "akort-onboarding-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root).expect("create temp root");
        let _guard = TempDirGuard(root.clone());

        let projects_dir = root.join("projects");
        std::fs::create_dir_all(&projects_dir).expect("create projects dir");
        for name in ["zeta", "alpha", "beta", "gamma", "delta", ".hidden-repo"] {
            std::fs::create_dir_all(projects_dir.join(name).join(".git")).expect("create .git");
        }
        std::fs::create_dir_all(projects_dir.join("not-a-repo")).expect("create non-repo dir");

        let repos =
            discover_local_git_repos_in(std::slice::from_ref(&projects_dir), Some(&root), 4);
        assert_eq!(repos.len(), 4);
        let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta", "delta", "gamma"]);
        assert_eq!(repos[0].display_path, "~/projects/alpha");

        #[cfg(unix)]
        {
            let linked_dir = root.join("projects-link");
            std::os::unix::fs::symlink(&projects_dir, &linked_dir).expect("create symlink");
            let deduped =
                discover_local_git_repos_in(&[projects_dir.clone(), linked_dir], Some(&root), 4);
            assert_eq!(deduped.len(), 4);
            assert_eq!(
                deduped.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
                vec!["alpha", "beta", "delta", "gamma"]
            );
            assert!(
                deduped
                    .iter()
                    .all(|r| r.display_path.starts_with("~/projects/")),
                "first-seen ~/projects paths should win over symlinked duplicates: {deduped:?}"
            );
        }

        std::fs::create_dir_all(root.join(".t3/userdata")).expect("create .t3/userdata");
        std::fs::write(root.join(".t3/userdata/statev2.sqlite"), b"")
            .expect("create statev2 marker");
        std::fs::create_dir_all(root.join(".claude")).expect("create .claude");
        std::fs::create_dir_all(root.join(".codex")).expect("create .codex");
        let sources = discover_local_import_sources_in(&root);
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].label, "T3 Code");
        assert_eq!(sources[1].label, "Claude Code");
        assert_eq!(sources[2].label, "Codex CLI");
    }
}
