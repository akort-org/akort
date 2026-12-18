//! First-run welcome onboarding surface.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use akort_client::{AkortStore, Command, StoreSnapshot, v1};
use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, EntityId, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use parking_lot::Mutex;

use crate::components;
use crate::layout::{LayoutRects, MANAGEMENT_LIST_W};
use crate::session::{
    DesktopSession, ManagementView, OnboardingStep, ReceiptOutcome, RoutingTab, classify_receipt,
};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, AgentState, Token};

const DEFAULT_STAGES: [&str; 6] = ["Research", "Spec", "Build", "Review", "Verify", "Ship"];
const PROJECT_INPUT_KEY: &str = "onboarding-project-workspace";
pub const RESERVED_WORKSPACE_KIND: &str = "repo_binding";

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
}

impl Default for OnboardingUiState {
    fn default() -> Self {
        Self {
            enabled_stages: [true; 6],
            project_mode: ProjectMode::CreateProject,
            workspace_kind: "workspace",
            env_projects: HashMap::new(),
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
        TextInputConfig::single_line("Project name or /path/to/repo"),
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

fn onboarding_steps() -> [(OnboardingStep, &'static str, &'static str, &'static str); 4] {
    [
        (
            OnboardingStep::Connect,
            "sliders-horizontal",
            "1. Connect providers",
            "4 built-in providers + ACP",
        ),
        (
            OnboardingStep::Project,
            "folder",
            "2. Create a project",
            "Local repo or workspace · no demo seed",
        ),
        (
            OnboardingStep::Stages,
            "workflow",
            "3. Stage track",
            "Research · Spec · Build · Review · Verify · Ship",
        ),
        (
            OnboardingStep::Launch,
            "play",
            "4. Start a thread",
            "Launch Coordinator on this machine",
        ),
    ]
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
    let show_master = layout.management_list.is_some();

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(48.0))
        .px(px(16.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("orbit", 16.0, theme::INK))
                .child(
                    components::text(18.0 + bump, theme::INK, "Welcome to Akort")
                        .font_weight(FontWeight::SEMIBOLD),
                ),
        )
        .child(
            components::secondary_button("onboard-close", "Close")
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_management(None, cx))),
        );

    let step_rail = div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(MANAGEMENT_LIST_W))
        .h_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .py(px(12.0))
        .gap(px(4.0))
        .child(
            components::section_label("SETUP STEPS")
                .px(px(14.0))
                .pb(px(6.0)),
        )
        .children(
            onboarding_steps()
                .into_iter()
                .map(|(target, icon_name, title, sub)| {
                    let active = step == target;
                    div()
                        .id(SharedString::from(format!("onboard-step-{title}")))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .mx(px(8.0))
                        .p(px(10.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .bg(if active { theme::RAISED } else { theme::NAV })
                        .border_1()
                        .border_color(if active { theme::CARD_EDGE } else { theme::NAV })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(components::icon(
                                    icon_name,
                                    13.0,
                                    if active { theme::INK } else { theme::TERTIARY },
                                ))
                                .child(
                                    components::text(
                                        theme::size::CHROME + bump,
                                        if active { theme::INK } else { theme::BODY },
                                        title,
                                    )
                                    .font_weight(if active {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    }),
                                ),
                        )
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::MUTED,
                            sub,
                        ))
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            s.open_management(Some(ManagementView::Onboarding(target)), cx);
                        }))
                }),
        );

    let detail = match step {
        OnboardingStep::Connect => render_step_connect(bump, cx),
        OnboardingStep::Project => render_step_project(session, layout, cx),
        OnboardingStep::Stages => render_step_stages(bump, cx),
        OnboardingStep::Launch => render_step_launch(session, bump, cx),
    };

    let mut body = div().flex().flex_row().flex_1().min_h_0().w_full();
    if show_master {
        body = body.child(step_rail);
    }
    body = body.child(
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme::BG)
            .child(detail),
    );

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_step_connect(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let providers = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(components::section_label(
            "CONNECT PROVIDERS · 4 BUILT-IN PROVIDERS + ACP",
        ))
        .child(
            div().flex().flex_row().flex_wrap().gap(px(8.0)).children(
                [
                    ("Claude", "Built-in provider"),
                    ("Codex", "Built-in provider"),
                    ("OpenCode", "Built-in provider"),
                    ("Antigravity", "Built-in provider"),
                    ("Custom ACP", "stdio / local"),
                ]
                .into_iter()
                .map(|(name, meta)| {
                    div()
                        .w(px(176.0))
                        .p(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            components::text(theme::size::CHROME + bump, theme::INK, name)
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            Token(0x72E0B0),
                            meta,
                        ))
                }),
            ),
        );

    div()
        .flex()
        .flex_col()
        .flex_1()
        .p(px(24.0))
        .gap(px(16.0))
        .child(
            components::text(theme::size::HEADING + bump, theme::INK, "Connect providers")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Akort ships with 4 built-in providers + ACP support. Manage accounts and routing pools anytime in Routing & Accounts.",
        ))
        .child(providers)
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .pt(px(8.0))
                .child(
                    components::secondary_button("onboard-open-routing", "Routing & Accounts")
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.open_management(
                                Some(ManagementView::Routing(RoutingTab::Pools)),
                                cx,
                            );
                        })),
                )
                .child(
                    components::primary_button("onboard-next-import", "Continue to project")
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.open_management(
                                Some(ManagementView::Onboarding(OnboardingStep::Project)),
                                cx,
                            );
                        })),
                ),
        )
        .into_any_element()
}

fn render_step_project(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let (project_mode, workspace_kind) = {
        let st = ui_state().lock();
        (st.project_mode, st.workspace_kind)
    };
    let mode_chips = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            components::pill_chip("Create project", project_mode == ProjectMode::CreateProject)
                .id("onboard-mode-create")
                .cursor_pointer()
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().project_mode = ProjectMode::CreateProject;
                    cx.notify();
                })),
        )
        .child(
            components::pill_chip(
                "Import existing work",
                project_mode == ProjectMode::ImportExisting,
            )
            .id("onboard-mode-import")
            .cursor_pointer()
            .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                ui_state().lock().project_mode = ProjectMode::ImportExisting;
                cx.notify();
            })),
        );

    if project_mode == ProjectMode::ImportExisting {
        return div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(16.0))
                    .py(px(10.0))
                    .child(mode_chips),
            )
            .child(div().flex_1().min_h(px(0.0)).child(
                crate::views::import_wizard::render_import_wizard(session, layout, cx),
            ))
            .into_any_element();
    }

    let env_id = session.snapshot.environment_id.clone();
    let (created_project_id, created_project_name, create_feedback, need_initial_fetch) = {
        let mut st = ui_state().lock();
        let cache = st.env_projects.entry(env_id.clone()).or_default();
        let need_fetch = !cache.fetched;
        if need_fetch {
            cache.fetched = true;
        }
        (
            cache.created_project_id.clone(),
            cache.created_project_name.clone(),
            cache.create_feedback.clone(),
            need_fetch,
        )
    };
    let cached_projects = cached_projects_for_env(&env_id);
    let fresh = should_offer_create_project(&session.snapshot, &cached_projects);
    if need_initial_fetch {
        spawn_projects_refresh_ref(session, cx);
    }

    let input = onboarding_input(cx);
    let submit_label = if created_project_id.is_some() {
        "Create another project"
    } else {
        "Create project"
    };

    let mut page = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .p(px(24.0))
        .gap(px(14.0))
        .child(
            components::text(theme::size::HEADING + bump, theme::INK, "Create a project")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Bind a local repository or workspace as a real project. No demo seed is required.",
        ))
        .child(mode_chips);

    if fresh {
        page = page.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::STATUS_BLUE)
                .border_1()
                .border_color(AgentState::Waiting.color())
                .child(components::icon("info", 13.0, AgentState::Waiting.color()))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::BODY,
                    "Fresh state: zero projects and zero missions. No demo seed is needed — create your first project right here.",
                )),
        );
    }

    let mut kind_chips = div().flex().flex_row().items_center().gap(px(6.0));
    for kind in ["workspace", "local_repo"] {
        kind_chips = kind_chips.child(
            components::pill_chip(kind, workspace_kind == kind)
                .id(SharedString::from(format!("onboard-kind-{kind}")))
                .cursor_pointer()
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().workspace_kind = kind;
                    cx.notify();
                })),
        );
    }

    page = page.child(
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::section_label("PROJECT WORKSPACE"))
            .child(kind_chips)
            .child(
                div()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(theme::BG)
                    .border_1()
                    .border_color(theme::INPUT_EDGE)
                    .child(input.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::TERTIARY,
                        "Workspace name or absolute path, e.g. /home/you/code/my-repo",
                    ))
                    .child(
                        components::primary_button("onboard-create-project", submit_label)
                            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                                let kind = ui_state().lock().workspace_kind;
                                let raw = onboarding_input(cx).read(cx).text().to_owned();
                                let _ = submit_create_project(session, &raw, kind, cx);
                            })),
                    ),
            ),
    );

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
            .p(px(10.0))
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
                    .child(components::icon(icon, 12.0, fg))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        fg,
                        message,
                    )),
            );
        if ok {
            let project_name = created_project_name.clone().unwrap_or_default();
            banner = banner.child(
                components::secondary_button("onboard-start-thread-shortcut", "Start thread")
                    .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                        session.open_management(
                            Some(ManagementView::Onboarding(OnboardingStep::Launch)),
                            cx,
                        );
                        let _ = project_name;
                    })),
            );
        }
        page = page.child(banner);
    }

    if !cached_projects.is_empty() {
        let mut rows = div().flex().flex_col().gap(px(4.0));
        for project in &cached_projects {
            let id = project
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_default();
            let workspace = project
                .workspace_ref
                .as_ref()
                .map(|r| format!("{}:{}", r.kind, r.id))
                .unwrap_or_default();
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::INK,
                        project.name.clone(),
                    ))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::MUTED,
                        format!("{id} · {workspace}"),
                    )),
            );
        }
        page = page.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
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
                            components::secondary_button(
                                "onboard-refresh-projects",
                                "Refresh projects",
                            )
                            .on_click(cx.listener(
                                |session, _: &ClickEvent, _, cx| {
                                    spawn_projects_refresh_ref(session, cx);
                                },
                            )),
                        ),
                )
                .child(rows),
        );
    } else {
        page = page.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("PROJECTS (0)"))
                .child(
                    components::secondary_button("onboard-refresh-projects", "Refresh projects")
                        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                            spawn_projects_refresh_ref(session, cx);
                        })),
                ),
        );
    }

    page.child(
        div()
            .flex()
            .flex_row()
            .justify_between()
            .pt(px(8.0))
            .child(
                components::secondary_button("import-back", "Back").on_click(cx.listener(
                    |s, _: &ClickEvent, _, cx| {
                        s.open_management(
                            Some(ManagementView::Onboarding(OnboardingStep::Connect)),
                            cx,
                        );
                    },
                )),
            )
            .child(
                components::secondary_button("import-next", "Continue to stages").on_click(
                    cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.open_management(
                            Some(ManagementView::Onboarding(OnboardingStep::Stages)),
                            cx,
                        );
                    }),
                ),
            ),
    )
    .into_any_element()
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

fn render_step_stages(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let enabled = ui_state().lock().enabled_stages;
    div()
        .flex()
        .flex_col()
        .flex_1()
        .p(px(24.0))
        .gap(px(14.0))
        .child(
            components::text(theme::size::HEADING + bump, theme::INK, "Stage track")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(stage_track_row(enabled, cx))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .child(
                    components::secondary_button("stages-restore", "Restore preset").on_click(
                        cx.listener(|_s, _: &ClickEvent, _, cx| {
                            ui_state().lock().enabled_stages = [true; 6];
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    components::primary_button("stages-next", "Continue to launch").on_click(
                        cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.open_management(
                                Some(ManagementView::Onboarding(OnboardingStep::Launch)),
                                cx,
                            );
                        }),
                    ),
                ),
        )
        .into_any_element()
}

fn render_step_launch(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let env_id = session.snapshot.environment_id.clone();
    let (created_project_id, created_project_name) = {
        let st = ui_state().lock();
        st.env_projects
            .get(&env_id)
            .map(|cache| {
                (
                    cache.created_project_id.clone(),
                    cache.created_project_name.clone(),
                )
            })
            .unwrap_or((None, None))
    };
    let mut page = div()
        .flex()
        .flex_col()
        .flex_1()
        .p(px(24.0))
        .gap(px(14.0))
        .child(
            components::text(theme::size::HEADING + bump, theme::INK, "Start a thread")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::text(
            theme::size::CHROME + bump,
            theme::MUTED,
            "Coordinator runs on your default provider route. All local files and execution stay on this machine.",
        ));
    if let Some(project_id) = created_project_id.clone() {
        let name = created_project_name.unwrap_or_else(|| project_id.clone());
        page = page.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::icon("folder", 14.0, theme::ACCENT))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, name)
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    project_id,
                )),
        );
    }
    page.child(
        div()
            .flex()
            .flex_row()
            .gap(px(8.0))
            .child(
                components::primary_button("onboard-launch-thread", "Start thread").on_click(
                    cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let has_active_mission = !s.active_mission_id.is_empty()
                            && s.snapshot.missions.contains_key(&s.active_mission_id);
                        if has_active_mission {
                            s.open_management(None, cx);
                            return;
                        }
                        if let Some(project_id) = created_project_id.clone() {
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
                    }),
                ),
            )
            .child(
                components::secondary_button("onboard-new-thread-popover", "New thread…").on_click(
                    cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.open_management(None, cx);
                        s.open_new_thread_popover(cx);
                    }),
                ),
            ),
    )
    .into_any_element()
}

fn stage_track_row(enabled: [bool; 6], cx: &mut Context<DesktopSession>) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.0))
        .children(DEFAULT_STAGES.into_iter().enumerate().map(|(idx, name)| {
            div()
                .id(SharedString::from(format!("stage-pill-{name}")))
                .cursor_pointer()
                .child(components::pill_chip(name, enabled[idx]))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    let next = !st.enabled_stages[idx];
                    if next || st.enabled_stages.iter().filter(|&&b| b).count() > 1 {
                        st.enabled_stages[idx] = next;
                    }
                    cx.notify();
                }))
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onboarding_steps_use_thread_and_four_built_in_providers_copy() {
        let steps = onboarding_steps();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0].3, "4 built-in providers + ACP");
        assert_eq!(steps[3].2, "4. Start a thread");
        for (_, _, title, sub) in steps {
            let lower = format!("{title} {sub}").to_ascii_lowercase();
            assert!(!lower.contains("guided"), "unexpected Guided copy: {lower}");
            assert!(!lower.contains("dense"), "unexpected Dense copy: {lower}");
            assert!(
                !lower.contains("launch 4"),
                "unexpected Launch 4 copy: {lower}"
            );
            assert!(
                !lower.contains("mission"),
                "unexpected Mission copy: {lower}"
            );
        }
    }
}
