//! Needs you: cross-thread inbox, blocking first, explicit Send answer, approvals and failback.

use std::collections::{HashMap, HashSet};

use akort_client::shadow::atlas::PR_92;
use gpui::{
    AnyElement, ClickEvent, Context, FocusHandle, FontWeight, Global, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    Subscription, div, px,
};

use crate::components;
use crate::layout::{LayoutRects, PANEL_TOOLBAR_H};
use crate::session::{
    DesktopSession, DetailsSubView, PanelTab, SettingsTab, resolve_agent_route_view,
};
use crate::text_input::{self, TextInputConfig, TextInputEvent};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::shortcuts;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum InboxFilter {
    #[default]
    All,
    Blocking,
    Approvals,
    Ci,
}

impl InboxFilter {
    const ALL: [InboxFilter; 4] = [
        InboxFilter::All,
        InboxFilter::Blocking,
        InboxFilter::Approvals,
        InboxFilter::Ci,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Blocking => "Blocking",
            Self::Approvals => "Approvals",
            Self::Ci => "CI",
        }
    }
}

pub const MAX_VISIBLE_REVERSE_ITEMS: usize = 10;

pub fn visible_slice_len(total: usize, expanded: bool, cap: usize) -> usize {
    if expanded { total } else { total.min(cap) }
}

#[derive(Default)]
pub(crate) struct NeedsYouUiState {
    pub(crate) filter: InboxFilter,
    pub(crate) focused_card_index: usize,
    chosen_options: HashMap<String, String>,
    expanded_commands: HashSet<String>,
    show_all_recent_decisions: bool,
    show_all_relaxed_policies: bool,
    show_all_tab_bindings: bool,
    subscriptions: HashMap<String, Subscription>,
    focus_handle: Option<FocusHandle>,
}

impl Global for NeedsYouUiState {}

struct SourceInfo {
    agent_id: String,
    title: String,
    detail: String,
    role_key: String,
    thread_title: Option<String>,
    resolvable: bool,
    can_switch_back: bool,
}

pub(crate) fn request_id(req: &v1::OwnerRequest) -> String {
    req.r#ref
        .as_ref()
        .map_or_else(String::new, |r| r.id.clone())
}

fn answer_input_key(req_id: &str) -> String {
    format!("needs-you-answer-{req_id}")
}

fn resolve_source_info(session: &DesktopSession, req: &v1::OwnerRequest) -> SourceInfo {
    let resolved = session.snapshot.needs_you_source(req);
    let agent = session.agent(&req.source_id);
    let title = resolved
        .agent_title
        .map(str::to_owned)
        .or_else(|| agent.map(|a| a.title.clone()))
        .unwrap_or_else(|| req.source_id.clone());
    let role_key = resolved
        .agent_role
        .map(str::to_owned)
        .or_else(|| agent.map(|a| a.role_key.clone()))
        .unwrap_or_default();
    let detail = if let Some(a) = agent {
        if a.execution_environment_id == "env-studio" {
            "Studio".to_owned()
        } else if !role_key.is_empty() {
            capitalize(&role_key)
        } else {
            "Agent".to_owned()
        }
    } else if !role_key.is_empty() {
        capitalize(&role_key)
    } else {
        "Agent".to_owned()
    };
    let thread_title = resolved
        .mission_title
        .map(str::to_owned)
        .or_else(|| resolved.mission_id.map(str::to_owned));
    let resolvable = session.resolve_agent_target(&req.source_id).is_some();
    let can_switch_back =
        resolve_agent_route_view(&session.snapshot, &req.source_id).can_switch_back;
    SourceInfo {
        agent_id: req.source_id.clone(),
        title,
        detail,
        role_key,
        thread_title,
        resolvable,
        can_switch_back,
    }
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub fn request_matches_approvals_filter(req: &v1::OwnerRequest) -> bool {
    matches!(
        req.body,
        Some(
            v1::owner_request::Body::Approval(_)
                | v1::owner_request::Body::Grant(_)
                | v1::owner_request::Body::ModelApproval(_)
                | v1::owner_request::Body::BrowserOrigin(_)
        )
    )
}

fn matches_filter(req: &v1::OwnerRequest, filter: InboxFilter) -> bool {
    match filter {
        InboxFilter::All => true,
        InboxFilter::Blocking => req.blocking,
        InboxFilter::Approvals => request_matches_approvals_filter(req),
        InboxFilter::Ci => matches!(req.body, Some(v1::owner_request::Body::FailedCi(_))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelApprovalLabels {
    pub allow_label: String,
    pub fallback_label: String,
    pub route_spec: String,
    pub account_id: String,
    pub policy_revision: u64,
    pub account_generation: u64,
}

const ABSENT_EFFORT: &str = "<absent>";

fn display_effort(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty() && trimmed != ABSENT_EFFORT).then_some(trimmed)
}

pub fn format_model_approval_labels(body: &v1::ModelApprovalBody) -> ModelApprovalLabels {
    let binding = body.binding.as_ref();
    let selected_model = binding
        .map(|b| b.selected_model.trim())
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| body.primary_model.trim());
    let effort = binding.and_then(|b| display_effort(&b.reasoning_effort));
    let allow_label = match (selected_model.is_empty(), effort) {
        (false, Some(effort)) => format!("Allow {selected_model} ({effort})"),
        (false, None) => format!("Allow {selected_model}"),
        (true, _) => "Allow model".to_owned(),
    };
    let role_label = if body.role_key.trim().is_empty() {
        "role"
    } else {
        body.role_key.trim()
    };
    let primary_label = body.primary_model.trim();
    let fallback_label = if primary_label.is_empty() {
        format!("Use standard {role_label}")
    } else {
        format!("Use standard {role_label} ({primary_label})")
    };
    ModelApprovalLabels {
        allow_label,
        fallback_label,
        route_spec: binding.map(|b| b.route_spec.clone()).unwrap_or_default(),
        account_id: binding.map(|b| b.account_id.clone()).unwrap_or_default(),
        policy_revision: binding.map_or(0, |b| b.policy_revision),
        account_generation: binding.map_or(0, |b| b.account_generation),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserOriginCardView {
    pub tool_label: &'static str,
    pub bound_origin: String,
    pub target_origin: String,
    pub binding_id: String,
    pub profile_id: String,
    pub tab_id: String,
    pub frame_id: String,
    pub attachment_label: &'static str,
    pub summary: String,
}

fn browser_tool_label(tool: Option<i32>) -> &'static str {
    match tool.and_then(|raw| v1::BrowserTool::try_from(raw).ok()) {
        Some(v1::BrowserTool::TabsContext) => "Tabs context",
        Some(v1::BrowserTool::TabsCreate) => "Tabs create",
        Some(v1::BrowserTool::Navigate) => "Navigate",
        Some(v1::BrowserTool::ResizeWindow) => "Resize window",
        Some(v1::BrowserTool::ReadPage) => "Read page",
        Some(v1::BrowserTool::Find) => "Find",
        Some(v1::BrowserTool::GetPageText) => "Get page text",
        Some(v1::BrowserTool::Screenshot) => "Screenshot",
        Some(v1::BrowserTool::Computer) => "Computer",
        Some(v1::BrowserTool::FormInput) => "Form input",
        Some(v1::BrowserTool::JavascriptTool) => "JavaScript tool",
        Some(v1::BrowserTool::UploadImage) => "Upload image",
        Some(v1::BrowserTool::ReadConsoleMessages) => "Read console messages",
        Some(v1::BrowserTool::ReadNetworkRequests) => "Read network requests",
        Some(v1::BrowserTool::ClipCapture) => "Clip capture",
        Some(v1::BrowserTool::GifCapture) => "GIF capture",
        None => "Browser tool",
    }
}

fn attachment_label(attachment: Option<i32>) -> &'static str {
    match attachment.and_then(|raw| v1::BrowserTabAttachment::try_from(raw).ok()) {
        Some(v1::BrowserTabAttachment::AkortTabGroup) => "Akort tab group",
        Some(v1::BrowserTabAttachment::UserAttached) => "User-attached tab",
        None => "Unknown attachment",
    }
}

fn external_origin_approval_label(approval: Option<i32>) -> &'static str {
    match approval.and_then(|raw| v1::ExternalOriginApproval::try_from(raw).ok()) {
        Some(v1::ExternalOriginApproval::NotRequired) => "Not required",
        Some(v1::ExternalOriginApproval::Pending) => "Pending",
        Some(v1::ExternalOriginApproval::Approved) => "Approved",
        Some(v1::ExternalOriginApproval::Denied) => "Denied",
        None => "Unknown",
    }
}

fn binding_id(binding: &v1::BrowserTabBinding) -> &str {
    binding.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

pub fn format_browser_origin_card(body: &v1::BrowserOriginApprovalBody) -> BrowserOriginCardView {
    let binding = body.binding.as_ref();
    BrowserOriginCardView {
        tool_label: browser_tool_label(body.tool),
        bound_origin: binding.map(|b| b.origin.clone()).unwrap_or_default(),
        target_origin: body.target_origin.clone(),
        binding_id: binding.map(binding_id).unwrap_or_default().to_owned(),
        profile_id: binding.map(|b| b.profile_id.clone()).unwrap_or_default(),
        tab_id: binding.map(|b| b.tab_id.clone()).unwrap_or_default(),
        frame_id: binding.map(|b| b.frame_id.clone()).unwrap_or_default(),
        attachment_label: attachment_label(binding.and_then(|b| b.attachment)),
        summary: body.summary.clone(),
    }
}

fn resolved_timestamp_key(resolution: &v1::RequestResolution) -> (i64, i32) {
    resolution
        .resolved_at
        .as_ref()
        .map_or((0, 0), |ts| (ts.seconds, ts.nanos))
}

pub fn resolved_model_approvals(
    snapshot: &akort_client::StoreSnapshot,
) -> Vec<(
    &v1::OwnerRequest,
    &v1::ModelApprovalBody,
    &v1::RequestResolution,
)> {
    let mut rows: Vec<(
        &v1::OwnerRequest,
        &v1::ModelApprovalBody,
        &v1::RequestResolution,
    )> = snapshot
        .requests
        .values()
        .filter_map(|req| {
            let Some(v1::owner_request::Body::ModelApproval(body)) = &req.body else {
                return None;
            };
            let resolution = req.resolution.as_ref()?;
            Some((req, body, resolution))
        })
        .collect();
    rows.sort_by(|a, b| {
        resolved_timestamp_key(b.2)
            .cmp(&resolved_timestamp_key(a.2))
            .then_with(|| request_id(b.0).cmp(&request_id(a.0)))
    });
    rows
}

pub fn active_browser_tab_bindings(
    snapshot: &akort_client::StoreSnapshot,
) -> Vec<&v1::BrowserTabBinding> {
    let mut rows: Vec<&v1::BrowserTabBinding> = snapshot.tab_bindings.values().collect();
    rows.sort_by(|a, b| binding_id(a).cmp(binding_id(b)));
    rows
}

fn approval_preview_lines(approval: &v1::ApprovalBody) -> Option<Vec<(String, bool)>> {
    let mut lines = Vec::new();
    if let Some(cmd) = approval
        .command_preview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push((cmd.to_owned(), true));
    }
    if let Some(payload) = approval
        .payload_preview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push((payload.to_owned(), false));
    }
    (!lines.is_empty()).then_some(lines)
}

fn failed_ci_display(ci: &v1::FailedCiBody) -> (Option<&str>, Option<&str>) {
    let location = ci
        .location
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let excerpt = ci
        .excerpt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    (location, excerpt)
}

fn step_card_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let clamped = current.min(len - 1) as isize;
    (clamped + delta).clamp(0, (len - 1) as isize) as usize
}

fn digit_key_to_option_index(key: &str) -> Option<usize> {
    let bytes = key.as_bytes();
    if bytes.len() == 1 && (b'1'..=b'9').contains(&bytes[0]) {
        Some((bytes[0] - b'1') as usize)
    } else {
        None
    }
}

pub(crate) fn build_decision_answer(
    chosen_option: &str,
    custom_text: &str,
    environment_id: &str,
) -> Option<v1::RequestAnswer> {
    let trimmed_custom = custom_text.trim();
    if !trimmed_custom.is_empty() {
        return Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::CustomRef(v1::Ref {
                kind: "custom_answer".to_owned(),
                id: trimmed_custom.to_owned(),
                revision: 1,
                environment_id: environment_id.to_owned(),
            })),
        });
    }
    if !chosen_option.is_empty() {
        return Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey(
                chosen_option.to_owned(),
            )),
        });
    }
    None
}

fn ensure_answer_input(
    req_id: &str,
    default_option: String,
    cx: &mut Context<DesktopSession>,
) -> gpui::Entity<text_input::TextInput> {
    let key = answer_input_key(req_id);
    let input = text_input::input_for(
        &key,
        TextInputConfig::single_line("Type a custom answer…"),
        cx,
    );
    let subscribed = cx
        .try_global::<NeedsYouUiState>()
        .is_some_and(|s| s.subscriptions.contains_key(&key));
    if !subscribed {
        let req_id_owned = req_id.to_owned();
        let input_for_sub = input.clone();
        let sub = cx.subscribe(&input, move |session, _entity, event, cx| match event {
            TextInputEvent::Change(_) => cx.notify(),
            TextInputEvent::Submit | TextInputEvent::SecondarySubmit => {
                let custom = input_for_sub.read(cx).text().to_owned();
                let chosen = cx
                    .try_global::<NeedsYouUiState>()
                    .and_then(|ui| ui.chosen_options.get(&req_id_owned).cloned())
                    .unwrap_or_else(|| default_option.clone());
                let env_id = session.snapshot.environment_id.clone();
                if let Some(answer) = build_decision_answer(&chosen, &custom, &env_id) {
                    session.answer_request(&req_id_owned, answer, cx);
                    input_for_sub.update(cx, |i, cx| i.clear(cx));
                }
            }
            _ => {}
        });
        cx.default_global::<NeedsYouUiState>()
            .subscriptions
            .insert(key, sub);
    }
    input
}

fn jump_to_agent(session: &mut DesktopSession, agent_id: &str, cx: &mut Context<DesktopSession>) {
    session.open_agent_inline_by_id(agent_id, cx);
    session.request_reveal_agent(agent_id.to_owned(), cx);
}

fn render_agent_source_link(
    info: &SourceInfo,
    element_id: impl Into<SharedString>,
    show_role_icon: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let label = match &info.thread_title {
        Some(thread) => format!("{} · {} · {thread}", info.title, info.detail),
        None => format!("{} · {}", info.title, info.detail),
    };
    let mut inner = div().flex().flex_row().items_center().gap(px(6.0));
    if show_role_icon {
        inner = inner.child(components::icon(
            theme::role_icon_name(&info.role_key),
            13.0,
            theme::MUTED,
        ));
    }
    inner = inner.child(
        components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, label)
            .font_weight(FontWeight::MEDIUM),
    );
    if !info.resolvable {
        return inner.into_any_element();
    }
    let agent_id = info.agent_id.clone();
    inner
        .id(element_id.into())
        .px(px(4.0))
        .py(px(2.0))
        .mx(px(-4.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme::ON_PRIMARY.alpha(0.05)))
        .child(components::icon("chevron-right", 12.0, theme::TERTIARY))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            jump_to_agent(s, &agent_id, cx);
        }))
        .into_any_element()
}

fn render_decision_source_heading(
    info: &SourceInfo,
    req_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut title_row = div().flex().flex_row().items_center().gap(px(5.0)).child(
        components::text(
            theme::size::NODE_TITLE + bump,
            theme::INK,
            info.title.clone(),
        )
        .font_weight(FontWeight::SEMIBOLD),
    );
    if info.resolvable {
        title_row = title_row.child(components::icon("chevron-right", 13.0, theme::TERTIARY));
    }

    let thread_context = match &info.thread_title {
        Some(thread) => format!("Thread · {thread}"),
        None => info.detail.clone(),
    };

    let heading = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(components::role_tile(&info.role_key))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(title_row)
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    thread_context,
                )),
        );

    if !info.resolvable {
        return heading.into_any_element();
    }

    let agent_id = info.agent_id.clone();
    heading
        .id(SharedString::from(format!("decision-source-{req_id}")))
        .px(px(6.0))
        .py(px(4.0))
        .mx(px(-6.0))
        .rounded(px(7.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme::ON_PRIMARY.alpha(0.04)))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            jump_to_agent(s, &agent_id, cx);
        }))
        .into_any_element()
}

fn render_switch_back_button(
    agent_id: &str,
    element_id: String,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let id_for_click = agent_id.to_owned();
    components::secondary_button(SharedString::from(element_id), "Switch back")
        .gap(px(5.0))
        .child(components::icon("rotate-ccw", 12.0, theme::ACCENT))
        .tooltip(components::text_tooltip(
            "Switch agent back to its primary route",
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.failback_agent(&id_for_click, cx);
        }))
        .into_any_element()
}

pub fn confirm_focused_request(
    session: &mut DesktopSession,
    req: &v1::OwnerRequest,
    cx: &mut Context<DesktopSession>,
) {
    let req_id = request_id(req);
    match &req.body {
        Some(v1::owner_request::Body::Decision(decision)) => {
            let default_opt = decision
                .options
                .iter()
                .find(|o| o.recommended)
                .or_else(|| decision.options.first())
                .map(|o| o.option_key.clone())
                .unwrap_or_default();
            let chosen = cx
                .try_global::<NeedsYouUiState>()
                .and_then(|ui| ui.chosen_options.get(&req_id).cloned())
                .unwrap_or(default_opt);
            let key = answer_input_key(&req_id);
            let input = text_input::input_for(
                &key,
                TextInputConfig::single_line("Type a custom answer…"),
                cx,
            );
            let custom = input.read(cx).text().to_owned();
            let env_id = session.snapshot.environment_id.clone();
            if let Some(answer) = build_decision_answer(&chosen, &custom, &env_id) {
                session.answer_request(&req_id, answer, cx);
                input.update(cx, |i, cx| i.clear(cx));
            }
        }
        Some(v1::owner_request::Body::Approval(_)) => {
            session.answer_request(
                &req_id,
                v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::Approval(
                        v1::ApprovalDecision::AllowOnce as i32,
                    )),
                },
                cx,
            );
        }
        Some(v1::owner_request::Body::Grant(_)) => {
            session.answer_request(
                &req_id,
                v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::Approval(
                        v1::ApprovalDecision::AllowScope as i32,
                    )),
                },
                cx,
            );
        }
        Some(v1::owner_request::Body::FailedCi(_)) => {
            session.answer_request(
                &req_id,
                v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey(
                        "assign-lead".to_owned(),
                    )),
                },
                cx,
            );
        }
        Some(v1::owner_request::Body::Escalation(_)) => {
            session.answer_request(
                &req_id,
                v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey("ack".to_owned())),
                },
                cx,
            );
        }
        Some(v1::owner_request::Body::ModelApproval(body)) => {
            if let Some(binding) = body.binding.as_ref() {
                session.approve_model(&req_id, binding.clone(), cx);
            }
        }
        Some(v1::owner_request::Body::BrowserOrigin(_)) => {
            session.answer_browser_origin_approval(&req_id, v1::ApprovalDecision::AllowOnce, cx);
        }
        None => {}
    }
}

/// Fills `layout.panel` (36px context bar + cross-thread request inbox).
pub fn render_needs_you(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let open = session.snapshot.open_requests();
    let total_count = open.len();
    let blocking_count = open.iter().filter(|r| r.blocking).count();

    let existing_handle = cx
        .try_global::<NeedsYouUiState>()
        .and_then(|ui| ui.focus_handle.clone());
    let focus_handle = match existing_handle {
        Some(handle) => handle,
        None => {
            let handle = cx.focus_handle();
            cx.default_global::<NeedsYouUiState>().focus_handle = Some(handle.clone());
            handle
        }
    };
    let (filter, raw_focus_idx) = cx
        .try_global::<NeedsYouUiState>()
        .map(|ui| (ui.filter, ui.focused_card_index))
        .unwrap_or_default();

    let filtered: Vec<&v1::OwnerRequest> = open
        .iter()
        .copied()
        .filter(|r| matches_filter(r, filter))
        .collect();

    let request_sources: HashSet<&str> = open.iter().map(|r| r.source_id.as_str()).collect();
    let standalone_failbacks: Vec<String> = if filter == InboxFilter::All {
        session
            .snapshot
            .agents
            .keys()
            .filter(|id| {
                !request_sources.contains(id.as_str())
                    && resolve_agent_route_view(&session.snapshot, id).can_switch_back
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    let total_cards = filtered.len() + standalone_failbacks.len();
    let focused_idx = if total_cards == 0 {
        0
    } else {
        raw_focus_idx.min(total_cards - 1)
    };

    let count_label = format!(
        "{total_count} {} · {blocking_count} blocking",
        if total_count == 1 {
            "request"
        } else {
            "requests"
        }
    );

    let toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(PANEL_TOOLBAR_H))
        .px(px(14.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::BG)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("inbox", 14.0, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, count_label)
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .pl(px(8.0))
                        .child(components::keycap("j/k"))
                        .child(components::keycap("1-9"))
                        .child(components::keycap(shortcuts::chord("↵"))),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .children(InboxFilter::ALL.into_iter().map(|tab| {
                    let active = filter == tab;
                    components::pill_chip(tab.label(), active)
                        .id(SharedString::from(format!("inbox-filter-{}", tab.label())))
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            let ui = cx.default_global::<NeedsYouUiState>();
                            ui.filter = tab;
                            ui.focused_card_index = 0;
                            cx.notify();
                        }))
                })),
        );

    let show_reverse_states = matches!(filter, InboxFilter::All | InboxFilter::Approvals);
    let body = if filtered.is_empty() && standalone_failbacks.is_empty() {
        let mut empty = div()
            .id("needs-you-scroll")
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .min_h_0()
            .overflow_y_scroll()
            .child(render_empty_state(total_count == 0, filter, bump, cx));
        if show_reverse_states {
            empty = empty.child(
                div()
                    .px(px(16.0))
                    .pb(px(16.0))
                    .child(render_reverse_states(session, bump, cx)),
            );
        }
        empty.into_any_element()
    } else {
        let mut primary_used = false;
        let mut cards = div()
            .id("needs-you-scroll")
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(16.0))
            .overflow_y_scroll();

        for (idx, req) in filtered.iter().copied().enumerate() {
            let is_focused = idx == focused_idx;
            match &req.body {
                Some(v1::owner_request::Body::Decision(decision)) => {
                    let use_primary = !primary_used;
                    primary_used = true;
                    cards = cards.child(render_decision_card(
                        session,
                        req,
                        decision,
                        use_primary,
                        is_focused,
                        bump,
                        cx,
                    ));
                }
                Some(v1::owner_request::Body::Approval(approval)) => {
                    let use_primary = !primary_used;
                    if use_primary {
                        primary_used = true;
                    }
                    cards = cards.child(render_approval_card(
                        session,
                        req,
                        approval,
                        use_primary,
                        is_focused,
                        bump,
                        cx,
                    ));
                }
                Some(v1::owner_request::Body::FailedCi(ci)) => {
                    let use_primary = !primary_used;
                    primary_used = true;
                    cards = cards.child(render_failed_ci_card(
                        session,
                        req,
                        ci,
                        use_primary,
                        is_focused,
                        bump,
                        cx,
                    ));
                }
                Some(v1::owner_request::Body::Grant(grant)) => {
                    cards =
                        cards.child(render_grant_card(session, req, grant, is_focused, bump, cx));
                }
                Some(v1::owner_request::Body::Escalation(esc)) => {
                    cards = cards.child(render_escalation_card(
                        session, req, esc, is_focused, bump, cx,
                    ));
                }
                Some(v1::owner_request::Body::ModelApproval(body)) => {
                    let use_primary = !primary_used;
                    if use_primary {
                        primary_used = true;
                    }
                    cards = cards.child(render_model_approval_card(
                        session,
                        req,
                        body,
                        use_primary,
                        is_focused,
                        bump,
                        cx,
                    ));
                }
                Some(v1::owner_request::Body::BrowserOrigin(body)) => {
                    let use_primary = !primary_used;
                    if use_primary {
                        primary_used = true;
                    }
                    cards = cards.child(render_browser_origin_card(
                        session,
                        req,
                        body,
                        use_primary,
                        is_focused,
                        bump,
                        cx,
                    ));
                }
                None => {}
            }
        }

        for (fb_offset, agent_id) in standalone_failbacks.iter().enumerate() {
            let is_focused = filtered.len() + fb_offset == focused_idx;
            cards = cards.child(render_failback_card(
                session, agent_id, is_focused, bump, cx,
            ));
        }

        if show_reverse_states {
            cards = cards.child(render_reverse_states(session, bump, cx));
        }

        cards.into_any_element()
    };

    div()
        .id("needs-you-root")
        .track_focus(&focus_handle)
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .on_key_down(
            cx.listener(move |session, event: &KeyDownEvent, window, cx| {
                let ks = &event.keystroke;
                let primary = shortcuts::is_primary_mod(&ks.modifiers);
                let input_focused = text_input::is_any_text_input_focused(window, cx);
                let cur_filter = cx
                    .try_global::<NeedsYouUiState>()
                    .map(|s| s.filter)
                    .unwrap_or_default();
                let open_reqs: Vec<v1::OwnerRequest> = session
                    .snapshot
                    .open_requests()
                    .into_iter()
                    .filter(|r| matches_filter(r, cur_filter))
                    .cloned()
                    .collect();
                let req_sources: HashSet<String> =
                    open_reqs.iter().map(|r| r.source_id.clone()).collect();
                let failback_ids: Vec<String> = if cur_filter == InboxFilter::All {
                    session
                        .snapshot
                        .agents
                        .keys()
                        .filter(|id| {
                            !req_sources.contains(id.as_str())
                                && resolve_agent_route_view(&session.snapshot, id).can_switch_back
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                let card_count = open_reqs.len() + failback_ids.len();
                if card_count == 0 {
                    return;
                }

                if primary && ks.key == "enter" && !ks.modifiers.shift && !ks.modifiers.alt {
                    let idx = cx
                        .try_global::<NeedsYouUiState>()
                        .map_or(0, |ui| ui.focused_card_index)
                        .min(card_count - 1);
                    if let Some(req) = open_reqs.get(idx) {
                        confirm_focused_request(session, req, cx);
                    } else if let Some(agent_id) = failback_ids.get(idx - open_reqs.len()) {
                        session.failback_agent(agent_id, cx);
                    }
                    cx.stop_propagation();
                    return;
                }

                if input_focused || primary || ks.modifiers.alt {
                    return;
                }

                match ks.key.as_str() {
                    "j" => {
                        let ui = cx.default_global::<NeedsYouUiState>();
                        ui.focused_card_index =
                            step_card_index(ui.focused_card_index, 1, card_count);
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "k" => {
                        let ui = cx.default_global::<NeedsYouUiState>();
                        ui.focused_card_index =
                            step_card_index(ui.focused_card_index, -1, card_count);
                        cx.notify();
                        cx.stop_propagation();
                    }
                    key => {
                        if let Some(opt_idx) = digit_key_to_option_index(key) {
                            let idx = cx
                                .try_global::<NeedsYouUiState>()
                                .map_or(0, |ui| ui.focused_card_index)
                                .min(card_count - 1);
                            if let Some(req) = open_reqs.get(idx)
                                && let Some(v1::owner_request::Body::Decision(decision)) = &req.body
                                && let Some(opt) = decision.options.get(opt_idx)
                            {
                                let req_id = request_id(req);
                                cx.default_global::<NeedsYouUiState>()
                                    .chosen_options
                                    .insert(req_id.clone(), opt.option_key.clone());
                                let input = text_input::input_for(
                                    &answer_input_key(&req_id),
                                    TextInputConfig::single_line("Type a custom answer…"),
                                    cx,
                                );
                                input.update(cx, |i, cx| i.clear(cx));
                                cx.notify();
                                cx.stop_propagation();
                            }
                        }
                    }
                }
            }),
        )
        .child(toolbar)
        .child(body)
        .into_any_element()
}

fn open_settings_routing(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    session.set_settings_open(true, cx);
    session.set_settings_tab(SettingsTab::Routing, cx);
}

fn render_model_approval_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    body: &v1::ModelApprovalBody,
    use_primary: bool,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = resolve_source_info(session, req);
    let labels = format_model_approval_labels(body);
    let role_key = body.role_key.clone();
    let model_key = body
        .binding
        .as_ref()
        .map(|binding| binding.selected_model.clone())
        .unwrap_or_default();
    let binding = body.binding.clone();
    let allow_disabled = binding.is_none();

    let allow_btn = if allow_disabled {
        components::disabled_cta(
            SharedString::from(format!("model-approval-allow-{req_id}")),
            labels.allow_label.clone(),
            "This approval card carries no binding to authorize.",
        )
        .into_any_element()
    } else {
        let btn = if use_primary {
            components::primary_button(
                SharedString::from(format!("model-approval-allow-{req_id}")),
                labels.allow_label.clone(),
            )
        } else {
            components::secondary_button(
                SharedString::from(format!("model-approval-allow-{req_id}")),
                labels.allow_label.clone(),
            )
        };
        let approve_req_id = req_id.clone();
        btn.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if let Some(binding) = binding.clone() {
                s.approve_model(&approve_req_id, binding, cx);
            }
        }))
        .into_any_element()
    };

    let fallback_id = req_id.clone();
    let fallback_btn = components::secondary_button(
        SharedString::from(format!("model-approval-fallback-{req_id}")),
        labels.fallback_label.clone(),
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.deny_model(&fallback_id, cx);
    }));

    let policy = session.model_approval_policy(&role_key, &model_key);
    let policy_revision = policy
        .map(|p| p.policy_revision)
        .filter(|revision| *revision > 0)
        .unwrap_or(labels.policy_revision);
    let policy_require = policy.is_none_or(|p| p.require_owner_approval);
    let policy_quota = policy.and_then(|p| p.min_remaining_quota_pct);
    let already_auto_allowed = !policy_require;
    let quick_role = role_key.clone();
    let quick_model = model_key.clone();
    let auto_allow_btn = if already_auto_allowed {
        components::disabled_cta(
            SharedString::from(format!("model-approval-auto-allow-{req_id}")),
            "Auto-allow policy",
            "Owner approval is already disabled for this role and model.",
        )
        .into_any_element()
    } else {
        components::secondary_button(
            SharedString::from(format!("model-approval-auto-allow-{req_id}")),
            "Auto-allow policy",
        )
        .child(components::icon("sliders-horizontal", 12.0, theme::MUTED))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.set_model_approval_policy(
                v1::ModelApprovalPolicy {
                    role_key: quick_role.clone(),
                    model_key: quick_model.clone(),
                    require_owner_approval: false,
                    min_remaining_quota_pct: policy_quota,
                    policy_revision,
                },
                cx,
            );
        }))
        .into_any_element()
    };
    let edit_policy_btn = components::secondary_button(
        SharedString::from(format!("model-approval-edit-policy-{req_id}")),
        "Edit policy",
    )
    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| open_settings_routing(s, cx)));

    let mut meta_row = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(8.0))
        .child(render_agent_source_link(
            &source,
            format!("model-approval-source-{req_id}"),
            false,
            bump,
            cx,
        ))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            format!("Role {}", body.role_key),
        ));
    if let Some(binding) = body.binding.as_ref() {
        meta_row = meta_row
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::BODY,
                binding.selected_model.clone(),
            ))
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                display_effort(&binding.reasoning_effort)
                    .map(str::to_owned)
                    .unwrap_or_else(|| "default effort".to_owned()),
            ));
    }
    if !body.primary_model.trim().is_empty() {
        meta_row = meta_row.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!("Primary {}", body.primary_model),
        ));
    }

    let mut detail_has_content = false;
    let mut detail_box = div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(px(10.0))
        .rounded(px(6.0))
        .bg(theme::BG)
        .border_1()
        .border_color(theme::hairline_rgba());
    if !labels.route_spec.trim().is_empty() {
        detail_has_content = true;
        detail_box = detail_box.child(components::mono(
            theme::size::MONO_LOG + bump,
            theme::BODY,
            labels.route_spec.clone(),
        ));
    }
    if !labels.account_id.trim().is_empty() {
        detail_has_content = true;
        detail_box = detail_box.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!(
                "Account {} · gen {} · policy rev {}",
                labels.account_id, labels.account_generation, labels.policy_revision
            ),
        ));
    }
    if !detail_has_content {
        detail_box = detail_box.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "No route binding metadata attached.",
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("zap", 14.0, theme::WARN))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::WARN,
                        "Scarce model approval",
                    )
                    .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::INK,
                format!("Approve {} for {}", model_key, body.role_key),
            )
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(meta_row)
        .child(detail_box)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(fallback_btn)
                .child(allow_btn),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pt(px(2.0))
                .child(auto_allow_btn)
                .child(edit_policy_btn),
        )
        .into_any_element()
}

fn render_browser_origin_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    body: &v1::BrowserOriginApprovalBody,
    use_primary: bool,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = resolve_source_info(session, req);
    let card = format_browser_origin_card(body);

    let allow_once_btn = if use_primary {
        components::primary_button(
            SharedString::from(format!("browser-origin-allow-once-{req_id}")),
            "Allow once",
        )
    } else {
        components::secondary_button(
            SharedString::from(format!("browser-origin-allow-once-{req_id}")),
            "Allow once",
        )
    }
    .on_click(cx.listener({
        let id = req_id.clone();
        move |s, _: &ClickEvent, _, cx| {
            s.answer_browser_origin_approval(&id, v1::ApprovalDecision::AllowOnce, cx);
        }
    }));
    let allow_scope_btn = components::secondary_button(
        SharedString::from(format!("browser-origin-allow-scope-{req_id}")),
        "Allow for binding",
    )
    .on_click(cx.listener({
        let id = req_id.clone();
        move |s, _: &ClickEvent, _, cx| {
            s.answer_browser_origin_approval(&id, v1::ApprovalDecision::AllowScope, cx);
        }
    }));
    let deny_btn = components::danger_button(
        SharedString::from(format!("browser-origin-deny-{req_id}")),
        "Deny",
    )
    .on_click(cx.listener({
        let id = req_id.clone();
        move |s, _: &ClickEvent, _, cx| {
            s.answer_browser_origin_approval(&id, v1::ApprovalDecision::Deny, cx);
        }
    }));

    let origins = format!("{} → {}", card.bound_origin, card.target_origin);
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("external-link", 14.0, theme::ACCENT))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::ACCENT,
                        "Browser origin approval",
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .child(components::pill_chip(card.tool_label, false)),
        )
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::INK,
                format!("Open external origin {}", card.target_origin),
            )
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(render_agent_source_link(
            &source,
            format!("browser-origin-source-{req_id}"),
            false,
            bump,
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(10.0))
                .rounded(px(6.0))
                .bg(theme::BG)
                .border_1()
                .border_color(theme::hairline_rgba())
                .child(components::mono(
                    theme::size::MONO_LOG + bump,
                    theme::INK,
                    origins,
                ))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    format!(
                        "{} · profile {} · tab {} · frame {}",
                        card.attachment_label, card.profile_id, card.tab_id, card.frame_id
                    ),
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!("Binding {}", card.binding_id),
                )),
        )
        .children((!card.summary.trim().is_empty()).then(|| {
            components::text(
                theme::size::CHROME + bump,
                theme::MUTED,
                card.summary.clone(),
            )
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(deny_btn)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(allow_scope_btn)
                        .child(allow_once_btn),
                ),
        )
        .into_any_element()
}

fn render_reverse_states(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let resolved = resolved_model_approvals(&session.snapshot);
    let relaxed_policies: Vec<&v1::ModelApprovalPolicy> = session
        .model_approval_policies()
        .into_iter()
        .filter(|policy| !policy.require_owner_approval)
        .collect();
    let bindings = active_browser_tab_bindings(&session.snapshot);
    let (show_all_recent, show_all_relaxed, show_all_bindings) = cx
        .try_global::<NeedsYouUiState>()
        .map(|ui| {
            (
                ui.show_all_recent_decisions,
                ui.show_all_relaxed_policies,
                ui.show_all_tab_bindings,
            )
        })
        .unwrap_or((false, false, false));

    let mut column = div().flex().flex_col().gap(px(14.0));

    if !resolved.is_empty() || !relaxed_policies.is_empty() {
        let mut section = div().flex().flex_col().gap(px(6.0)).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label(
                    "RECENT MODEL APPROVALS & RELAXED POLICIES",
                ))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    format!(
                        "{} resolved · {} relaxed",
                        resolved.len(),
                        relaxed_policies.len()
                    ),
                )),
        );
        let recent_len =
            visible_slice_len(resolved.len(), show_all_recent, MAX_VISIBLE_REVERSE_ITEMS);
        let resolved_len = resolved.len();
        for (req, body, resolution) in resolved.into_iter().take(recent_len) {
            let id = request_id(req);
            let labels = format_model_approval_labels(body);
            let decision = resolution
                .answer
                .as_ref()
                .and_then(|answer| answer.answer.as_ref());
            let (outcome_label, outcome_color) = match decision {
                Some(v1::request_answer::Answer::Approval(raw))
                    if *raw == v1::ApprovalDecision::AllowOnce as i32
                        || *raw == v1::ApprovalDecision::AllowScope as i32 =>
                {
                    ("Approved", theme::ACCENT)
                }
                Some(v1::request_answer::Answer::Approval(raw))
                    if *raw == v1::ApprovalDecision::Deny as i32 =>
                {
                    ("Standard model fallback", theme::RECONNECT)
                }
                _ => ("Resolved", theme::MUTED),
            };
            let title = match &labels.allow_label[..] {
                "Allow model" => format!("{} for {}", labels.fallback_label, body.role_key),
                label => format!("{label} · {}", labels.fallback_label),
            };
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::hairline_rgba())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w(px(0.0))
                        .child(components::text(
                            theme::size::CHROME + bump,
                            theme::INK,
                            title,
                        ))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            format!("{} · {}", id, labels.route_spec),
                        )),
                )
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        outcome_color,
                        outcome_label,
                    )
                    .font_weight(FontWeight::MEDIUM),
                );
            if let Some(v1::owner_request::Body::ModelApproval(body)) = &req.body {
                let role_key = body.role_key.clone();
                let model_key = body
                    .binding
                    .as_ref()
                    .map(|b| b.selected_model.clone())
                    .unwrap_or_default();
                let current = session.model_approval_policy(&role_key, &model_key);
                let revision = current
                    .map(|p| p.policy_revision)
                    .filter(|revision| *revision > 0)
                    .unwrap_or_else(|| labels.policy_revision.max(1));
                let require_now = current.is_none_or(|p| p.require_owner_approval);
                let quota = current.and_then(|p| p.min_remaining_quota_pct);
                let role_for_click = role_key.clone();
                let model_for_click = model_key.clone();
                let mut row_actions = div().flex().flex_row().items_center().gap(px(6.0)).child(
                    components::secondary_button(
                        SharedString::from(format!("recent-model-edit-{id}")),
                        "Edit policy",
                    )
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| open_settings_routing(s, cx))),
                );
                if !require_now {
                    row_actions = row_actions.child(
                        components::secondary_button(
                            SharedString::from(format!("recent-model-require-{id}")),
                            "Require approval",
                        )
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                s.set_model_approval_policy(
                                    v1::ModelApprovalPolicy {
                                        role_key: role_for_click.clone(),
                                        model_key: model_for_click.clone(),
                                        require_owner_approval: true,
                                        min_remaining_quota_pct: quota,
                                        policy_revision: revision,
                                    },
                                    cx,
                                );
                            },
                        )),
                    );
                }
                row = row.child(row_actions);
            }
            section = section.child(row);
        }
        if resolved_len > MAX_VISIBLE_REVERSE_ITEMS {
            let label = if show_all_recent {
                "Show fewer".to_owned()
            } else {
                format!("Show all ({resolved_len})")
            };
            section = section.child(
                components::secondary_button("reverse-recent-toggle", label).on_click(cx.listener(
                    |_, _: &ClickEvent, _, cx| {
                        let ui = cx.default_global::<NeedsYouUiState>();
                        ui.show_all_recent_decisions = !ui.show_all_recent_decisions;
                        cx.notify();
                    },
                )),
            );
        }
        let relaxed_len_total = relaxed_policies.len();
        let relaxed_len = visible_slice_len(
            relaxed_len_total,
            show_all_relaxed,
            MAX_VISIBLE_REVERSE_ITEMS,
        );
        for policy in relaxed_policies.into_iter().take(relaxed_len) {
            let role_key = policy.role_key.clone();
            let model_key = policy.model_key.clone();
            let revision = policy.policy_revision.max(1);
            let quota = policy.min_remaining_quota_pct;
            let require_btn = components::secondary_button(
                SharedString::from(format!("relaxed-policy-require-{role_key}-{model_key}")),
                "Require approval",
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.set_model_approval_policy(
                    v1::ModelApprovalPolicy {
                        role_key: role_key.clone(),
                        model_key: model_key.clone(),
                        require_owner_approval: true,
                        min_remaining_quota_pct: quota,
                        policy_revision: revision,
                    },
                    cx,
                );
            }));
            let edit_btn = components::secondary_button(
                SharedString::from(format!(
                    "relaxed-policy-edit-{}-{}",
                    policy.role_key, policy.model_key
                )),
                "Edit policy",
            )
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| open_settings_routing(s, cx)));
            section = section.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::hairline_rgba())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(components::text(
                                theme::size::CHROME + bump,
                                theme::INK,
                                format!("{} · {}", policy.role_key, policy.model_key),
                            ))
                            .child(components::metadata(
                                theme::size::CHROME_SMALL + bump,
                                format!("Auto-allowed · rev {}", policy.policy_revision),
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(edit_btn)
                            .child(require_btn),
                    ),
            );
        }
        let total_relaxed = relaxed_len_total;
        if total_relaxed > MAX_VISIBLE_REVERSE_ITEMS {
            let label = if show_all_relaxed {
                "Show fewer".to_owned()
            } else {
                format!("Show all ({total_relaxed})")
            };
            section = section.child(
                components::secondary_button("reverse-relaxed-toggle", label).on_click(
                    cx.listener(|_, _: &ClickEvent, _, cx| {
                        let ui = cx.default_global::<NeedsYouUiState>();
                        ui.show_all_relaxed_policies = !ui.show_all_relaxed_policies;
                        cx.notify();
                    }),
                ),
            );
        }
        column = column.child(section);
    }

    let refresh_bindings_btn =
        components::secondary_button("browser-bindings-refresh", "Refresh bindings")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_tab_bindings(cx)));
    let mut bindings_section = div().flex().flex_col().gap(px(6.0)).child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(components::section_label("ACTIVE BROWSER TAB BINDINGS"))
            .child(refresh_bindings_btn),
    );
    if bindings.is_empty() {
        bindings_section = bindings_section.child(
            div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::hairline_rgba())
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "No active browser tab bindings.",
                )),
        );
    } else {
        let bindings_total = bindings.len();
        let bindings_len =
            visible_slice_len(bindings_total, show_all_bindings, MAX_VISIBLE_REVERSE_ITEMS);
        for binding in bindings.into_iter().take(bindings_len) {
            let id = binding_id(binding).to_owned();
            let unbind_id = id.clone();
            let unbind_btn = components::secondary_button(
                SharedString::from(format!("browser-binding-unbind-{id}")),
                "Unbind tab",
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.unbind_tab(&unbind_id, cx);
            }));
            bindings_section = bindings_section.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::hairline_rgba())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w_0()
                            .child(components::mono(
                                theme::size::MONO_LOG + bump,
                                theme::INK,
                                binding.origin.clone(),
                            ))
                            .child(components::metadata(
                                theme::size::CHROME_SMALL + bump,
                                format!(
                                    "{} · {} · profile {} · tab {} · {}",
                                    attachment_label(binding.attachment),
                                    external_origin_approval_label(
                                        binding.external_origin_approval
                                    ),
                                    binding.profile_id,
                                    binding.tab_id,
                                    id
                                ),
                            )),
                    )
                    .child(unbind_btn),
            );
        }
        if bindings_total > MAX_VISIBLE_REVERSE_ITEMS {
            let label = if show_all_bindings {
                "Show fewer".to_owned()
            } else {
                format!("Show all ({bindings_total})")
            };
            bindings_section = bindings_section.child(
                components::secondary_button("reverse-bindings-toggle", label).on_click(
                    cx.listener(|_, _: &ClickEvent, _, cx| {
                        let ui = cx.default_global::<NeedsYouUiState>();
                        ui.show_all_tab_bindings = !ui.show_all_tab_bindings;
                        cx.notify();
                    }),
                ),
            );
        }
    }
    column = column.child(bindings_section);
    column.into_any_element()
}

fn render_empty_state(
    all_clear: bool,
    filter: InboxFilter,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut box_el = div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .p(px(24.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.0))
                .rounded(px(8.0))
                .bg(theme::STATUS_POSITIVE)
                .child(components::icon("check", 16.0, AgentState::Running.color())),
        )
        .child(
            components::text(
                theme::size::HEADING + bump,
                theme::INK,
                if all_clear {
                    "All clear — no agents waiting on you".to_owned()
                } else {
                    format!("No {} requests open", filter.label().to_lowercase())
                },
            )
            .font_weight(FontWeight::MEDIUM),
        );
    if !all_clear {
        box_el = box_el.child(
            components::secondary_button("inbox-clear-filter", "Show all").on_click(cx.listener(
                |_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<NeedsYouUiState>();
                    ui.filter = InboxFilter::All;
                    ui.focused_card_index = 0;
                    cx.notify();
                },
            )),
        );
    }
    box_el.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_decision_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    decision: &v1::DecisionBody,
    use_primary: bool,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = resolve_source_info(session, req);
    let default_opt = decision
        .options
        .iter()
        .find(|o| o.recommended)
        .or_else(|| decision.options.first())
        .map(|o| o.option_key.clone())
        .unwrap_or_default();

    let chosen_key = cx
        .try_global::<NeedsYouUiState>()
        .and_then(|s| s.chosen_options.get(&req_id).cloned())
        .unwrap_or_else(|| default_opt.clone());

    let custom_input_entity = ensure_answer_input(&req_id, default_opt, cx);
    let custom_text = custom_input_entity.read(cx).text().to_owned();
    let can_submit = !custom_text.trim().is_empty() || !chosen_key.is_empty();

    let blocking_consequence = req
        .blocking
        .then_some("Blocks downstream thread lanes until answered");

    let source_heading = render_decision_source_heading(&source, &req_id, bump, cx);

    let mut card_header_text = div().flex().flex_col().gap(px(2.0)).child(
        components::text(
            theme::size::CHROME_SMALL + bump,
            theme::NEEDS_YOU_DOT,
            if req.blocking {
                "Blocking decision"
            } else {
                "Decision"
            },
        )
        .font_weight(FontWeight::MEDIUM),
    );
    if let Some(consequence) = blocking_consequence {
        card_header_text = card_header_text.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            consequence,
        ));
    }

    let card_header = div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(26.0))
                .rounded(px(7.0))
                .bg(theme::STATUS_WARN)
                .child(components::icon(
                    AgentState::NeedsYou.icon_name(),
                    14.0,
                    theme::NEEDS_YOU_DOT,
                )),
        )
        .child(card_header_text);

    let options_col =
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .children(decision.options.iter().enumerate().map(|(opt_idx, opt)| {
                let active = chosen_key == opt.option_key && custom_text.trim().is_empty();
                let req_id_opt = req_id.clone();
                let opt_key = opt.option_key.clone();
                let input_to_clear = custom_input_entity.clone();

                let mut radio_dot = div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(16.0))
                    .rounded_full()
                    .border_1()
                    .border_color(if active {
                        theme::ACCENT
                    } else {
                        theme::EDGE_IDLE
                    });
                if active {
                    radio_dot =
                        radio_dot.child(div().size(px(6.0)).rounded_full().bg(theme::ACCENT));
                }

                let mut left = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .child(radio_dot);
                if opt_idx < 9 {
                    left = left.child(components::keycap(format!("{}", opt_idx + 1)));
                }
                left = left.child(
                    components::text(
                        theme::size::CHROME + bump,
                        if active { theme::INK } else { theme::BODY },
                        opt.label.clone(),
                    )
                    .font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    }),
                );

                let mut row = div()
                    .id(SharedString::from(format!(
                        "decision-opt-{req_id}-{}",
                        opt.option_key
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(px(38.0))
                    .px(px(12.0))
                    .rounded(px(7.0))
                    .bg(if active {
                        theme::ON_PRIMARY.alpha(0.05)
                    } else {
                        theme::ON_PRIMARY.alpha(0.0)
                    })
                    .cursor_pointer()
                    .hover(|s| {
                        s.bg(if active {
                            theme::ON_PRIMARY.alpha(0.07)
                        } else {
                            theme::ON_PRIMARY.alpha(0.03)
                        })
                    })
                    .child(left)
                    // Selecting a radio row updates choice only; explicit Send answer submits.
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        let ui = cx.default_global::<NeedsYouUiState>();
                        ui.chosen_options
                            .insert(req_id_opt.clone(), opt_key.clone());
                        input_to_clear.update(cx, |i, cx| i.clear(cx));
                        cx.notify();
                    }));

                if opt.recommended {
                    row = row.child(
                        components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::ACCENT,
                            "Recommended",
                        )
                        .font_weight(FontWeight::MEDIUM),
                    );
                }
                row
            }));

    let custom_input_box = div()
        .id(SharedString::from(format!("decision-custom-{req_id}")))
        .flex()
        .flex_row()
        .items_center()
        .min_h(px(36.0))
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(7.0))
        .bg(theme::BG)
        .border_1()
        .border_color(if custom_text.is_empty() {
            theme::hairline_rgba()
        } else {
            theme::LINE.hsla()
        })
        .hover(|s| s.border_color(theme::CARD_EDGE))
        .child(div().flex_1().min_w_0().child(custom_input_entity.clone()));

    let submit_req_id = req_id.clone();
    let submit_option = chosen_key.clone();
    let submit_custom = custom_text.clone();
    let input_for_submit = custom_input_entity.clone();

    let send_btn = if !can_submit {
        components::disabled_cta(
            SharedString::from(format!("decision-send-{req_id}")),
            "Send answer",
            "Select an option or enter a custom answer",
        )
        .into_any_element()
    } else {
        let send_fg = if use_primary {
            theme::ON_PRIMARY
        } else {
            theme::BODY
        };
        let mut btn = div()
            .id(SharedString::from(format!("decision-send-{req_id}")))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .h(px(30.0))
            .px(px(14.0))
            .rounded(px(7.0))
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(send_fg)
            .cursor_pointer()
            .child(components::icon("arrow-up", 13.0, send_fg))
            .child("Send answer");
        btn = if use_primary {
            btn.bg(theme::PRIMARY)
        } else {
            btn.bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
        };
        btn.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let env_id = s.snapshot.environment_id.clone();
            if let Some(answer) = build_decision_answer(&submit_option, &submit_custom, &env_id) {
                s.answer_request(&submit_req_id, answer, cx);
                input_for_submit.update(cx, |i, cx| i.clear(cx));
            }
        }))
        .into_any_element()
    };

    let mut footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .pt(px(2.0));
    if source.can_switch_back {
        footer = footer.child(render_switch_back_button(
            &source.agent_id,
            format!("decision-failback-{req_id}"),
            cx,
        ));
    } else {
        footer = footer.child(div());
    }
    footer = footer.child(send_btn);

    let content = div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(16.0))
        .child(card_header)
        .child(
            components::text(
                theme::size::HEADING + bump,
                theme::INK,
                decision.question.clone(),
            )
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(options_col)
        .child(custom_input_box)
        .child(footer);

    let card = div()
        .flex()
        .flex_row()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .overflow_hidden()
        .child(div().w(px(2.0)).flex_none().bg(theme::NEEDS_YOU_DOT))
        .child(content);

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(source_heading)
        .child(card)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_approval_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    approval: &v1::ApprovalBody,
    use_primary: bool,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = resolve_source_info(session, req);
    let cmd_open = cx
        .try_global::<NeedsYouUiState>()
        .is_some_and(|s| s.expanded_commands.contains(&req_id));

    let kind_label = match approval
        .kind
        .and_then(|k| v1::ApprovalKind::try_from(k).ok())
    {
        Some(v1::ApprovalKind::Command) => "Needs approval",
        _ => "Tool approval",
    };

    let detail_id = approval
        .detail_ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let review_id = req_id.clone();
    let approve_id = req_id.clone();
    let reject_id = req_id.clone();

    let review_btn = div()
        .id(SharedString::from(format!("approval-review-{req_id}")))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded(px(7.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::hairline_rgba())
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::BODY)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .child(components::icon("list-checks", 13.0, theme::MUTED))
        .child(if cmd_open {
            "Hide details"
        } else {
            "Review command"
        })
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<NeedsYouUiState>();
            if !ui.expanded_commands.remove(&review_id) {
                ui.expanded_commands.insert(review_id.clone());
            }
            cx.notify();
        }));

    let approve_btn = if use_primary {
        components::primary_button(
            SharedString::from(format!("approval-approve-{req_id}")),
            "Allow",
        )
    } else {
        components::secondary_button(
            SharedString::from(format!("approval-approve-{req_id}")),
            "Allow",
        )
    }
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.answer_request(
            &approve_id,
            v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::Approval(
                    v1::ApprovalDecision::AllowOnce as i32,
                )),
            },
            cx,
        );
    }));

    let source_link = render_agent_source_link(
        &source,
        format!("approval-source-{req_id}"),
        false,
        bump,
        cx,
    );

    let mut meta_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(source_link);
    if let Some(ref id) = detail_id {
        meta_row = meta_row.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            id.clone(),
        ));
    }

    let mut card = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(components::role_tile(&source.role_key))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    components::text(
                                        theme::size::CHROME_SMALL + bump,
                                        theme::NEEDS_YOU_DOT,
                                        kind_label,
                                    )
                                    .font_weight(FontWeight::MEDIUM),
                                )
                                .child(
                                    components::text(
                                        theme::size::NODE_TITLE + bump,
                                        theme::INK,
                                        approval.summary.clone(),
                                    )
                                    .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(meta_row),
                        ),
                )
                .child(review_btn),
        );

    if cmd_open {
        let preview_box = match approval_preview_lines(approval) {
            Some(lines) => {
                let mut box_div = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(theme::BG)
                    .border_1()
                    .border_color(theme::hairline_rgba());
                for (text, is_cmd) in lines {
                    box_div = box_div.child(components::mono(
                        theme::size::MONO_LOG + bump,
                        if is_cmd { theme::INK } else { theme::MUTED },
                        text,
                    ));
                }
                box_div
            }
            None => div()
                .p(px(10.0))
                .rounded(px(6.0))
                .bg(theme::BG)
                .border_1()
                .border_color(theme::hairline_rgba())
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "No command preview attached by runner",
                )),
        };
        card = card.child(preview_box);
    }

    let mut right_actions = div().flex().flex_row().items_center().gap(px(6.0));
    if source.can_switch_back {
        right_actions = right_actions.child(render_switch_back_button(
            &source.agent_id,
            format!("approval-failback-{req_id}"),
            cx,
        ));
    }
    right_actions = right_actions.child(approve_btn);

    card.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                components::danger_button(
                    SharedString::from(format!("approval-reject-{req_id}")),
                    "Reject",
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.answer_request(
                        &reject_id,
                        v1::RequestAnswer {
                            answer: Some(v1::request_answer::Answer::Approval(
                                v1::ApprovalDecision::Deny as i32,
                            )),
                        },
                        cx,
                    );
                })),
            )
            .child(right_actions),
    )
    .into_any_element()
}

fn render_failed_ci_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    ci: &v1::FailedCiBody,
    use_primary: bool,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let pr_id = &ci.pr_id;
    let check_name = &ci.check_name;
    let (location, excerpt) = failed_ci_display(ci);

    let pr_label = if pr_id == PR_92 {
        "Beacon PR #92".to_owned()
    } else if let Some(pr) = session.snapshot.prs.get(pr_id) {
        format!("{} #{}", pr.repo_id, pr.number)
    } else {
        format!("PR {pr_id}")
    };
    let source = resolve_source_info(session, req);

    let assign_req = req_id.clone();
    let defer_req = req_id.clone();

    let assign_btn = if use_primary {
        components::primary_button(
            SharedString::from(format!("ci-assign-lead-{req_id}")),
            "Assign to lead",
        )
    } else {
        components::secondary_button(
            SharedString::from(format!("ci-assign-lead-{req_id}")),
            "Assign to lead",
        )
    }
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.answer_request(
            &assign_req,
            v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::OptionKey(
                    "assign-lead".to_owned(),
                )),
            },
            cx,
        );
    }));

    let mut left_meta = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(components::icon(
            AgentState::Failed.icon_name(),
            14.0,
            AgentState::Failed.color(),
        ))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                AgentState::Failed.color(),
                "Failed CI",
            )
            .font_weight(FontWeight::MEDIUM),
        )
        .child(
            components::text(theme::size::CHROME + bump, theme::BODY, pr_label)
                .font_weight(FontWeight::MEDIUM),
        );
    if source.resolvable || source.thread_title.is_some() {
        left_meta = left_meta.child(render_agent_source_link(
            &source,
            format!("ci-source-{req_id}"),
            true,
            bump,
            cx,
        ));
    }

    let mut header_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(left_meta);
    if let Some(loc) = location {
        header_row = header_row.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            loc.to_owned(),
        ));
    }

    let excerpt_box = match excerpt {
        Some(text) => div()
            .p(px(10.0))
            .rounded(px(6.0))
            .bg(theme::BG)
            .border_1()
            .border_color(theme::hairline_rgba())
            .child(components::mono(
                theme::size::MONO_LOG + bump,
                theme::BODY,
                text.to_owned(),
            )),
        None => div()
            .p(px(10.0))
            .rounded(px(6.0))
            .bg(theme::BG)
            .border_1()
            .border_color(theme::hairline_rgba())
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "No failure excerpt attached by runner",
            )),
    };

    let card = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .child(header_row)
        .child(
            components::mono(
                theme::size::CONVERSATION + bump,
                theme::INK,
                check_name.to_owned(),
            )
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(excerpt_box);

    let mut right_actions = div().flex().flex_row().items_center().gap(px(6.0));
    if source.can_switch_back {
        right_actions = right_actions.child(render_switch_back_button(
            &source.agent_id,
            format!("ci-failback-{req_id}"),
            cx,
        ));
    }
    right_actions = right_actions
        .child(
            components::secondary_button(SharedString::from(format!("ci-defer-{req_id}")), "Defer")
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.answer_request(
                        &defer_req,
                        v1::RequestAnswer {
                            answer: Some(v1::request_answer::Answer::OptionKey("defer".to_owned())),
                        },
                        cx,
                    );
                })),
        )
        .child(assign_btn);

    card.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                components::secondary_button(
                    SharedString::from(format!("ci-open-logs-{req_id}")),
                    "Open CI logs",
                )
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.active_details = DetailsSubView::Log;
                    s.set_tab(PanelTab::Details, cx);
                })),
            )
            .child(right_actions),
    )
    .into_any_element()
}

fn render_grant_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    grant: &v1::GrantBody,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = resolve_source_info(session, req);
    let approve_id = req_id.clone();
    let reject_id = req_id.clone();
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(render_agent_source_link(
                    &source,
                    format!("grant-source-{req_id}"),
                    true,
                    bump,
                    cx,
                ))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::BODY,
                    format!("Grant {} paths in {}", grant.path_count, grant.repo_id),
                )),
        )
        .child(components::text(
            theme::size::CHROME + bump,
            theme::MUTED,
            grant.reason.clone(),
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    components::danger_button(
                        SharedString::from(format!("grant-deny-{req_id}")),
                        "Deny",
                    )
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.answer_request(
                            &reject_id,
                            v1::RequestAnswer {
                                answer: Some(v1::request_answer::Answer::Approval(
                                    v1::ApprovalDecision::Deny as i32,
                                )),
                            },
                            cx,
                        );
                    })),
                )
                .child(
                    components::secondary_button(
                        SharedString::from(format!("grant-allow-{req_id}")),
                        "Grant files",
                    )
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.answer_request(
                            &approve_id,
                            v1::RequestAnswer {
                                answer: Some(v1::request_answer::Answer::Approval(
                                    v1::ApprovalDecision::AllowScope as i32,
                                )),
                            },
                            cx,
                        );
                    })),
                ),
        )
        .into_any_element()
}

fn render_escalation_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    esc: &v1::EscalationBody,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = resolve_source_info(session, req);
    let ack_id = req_id.clone();

    let mut actions = div().flex().flex_row().items_center().gap(px(6.0));
    if source.can_switch_back {
        actions = actions.child(render_switch_back_button(
            &source.agent_id,
            format!("esc-failback-{req_id}"),
            cx,
        ));
    }
    actions = actions.child(
        components::secondary_button(
            SharedString::from(format!("esc-ack-{req_id}")),
            "Acknowledge",
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.answer_request(
                &ack_id,
                v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey("ack".to_owned())),
                },
                cx,
            );
        })),
    );

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .child(render_agent_source_link(
            &source,
            format!("esc-source-{req_id}"),
            true,
            bump,
            cx,
        ))
        .child(
            components::text(
                theme::size::HEADING + bump,
                theme::INK,
                esc.question.clone(),
            )
            .font_weight(FontWeight::MEDIUM),
        )
        .child(div().flex().flex_row().justify_end().child(actions))
        .into_any_element()
}

fn render_failback_card(
    session: &DesktopSession,
    agent_id: &str,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let route = resolve_agent_route_view(&session.snapshot, agent_id);
    let agent = session.agent(agent_id);
    let role_key = agent.map(|a| a.role_key.clone()).unwrap_or_default();
    let title = agent.map_or_else(|| agent_id.to_owned(), |a| a.title.clone());
    let thread_id = session.mission_id_for_agent(agent_id);
    let thread_title = session
        .snapshot
        .missions
        .get(&thread_id)
        .map(|m| m.title.clone())
        .filter(|t| !t.is_empty());
    let info = SourceInfo {
        agent_id: agent_id.to_owned(),
        title,
        detail: if role_key.is_empty() {
            "Agent".to_owned()
        } else {
            capitalize(&role_key)
        },
        role_key,
        thread_title,
        resolvable: session.resolve_agent_target(agent_id).is_some(),
        can_switch_back: true,
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if focused {
            theme::FOCUS.hsla()
        } else {
            theme::hairline_rgba()
        })
        .child(render_agent_source_link(
            &info,
            format!("failback-source-{agent_id}"),
            true,
            bump,
            cx,
        ))
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                theme::INK,
                format!("Running on fallback route ({})", route.display_full),
            )
            .font_weight(FontWeight::MEDIUM),
        )
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "Primary route is available again. Switch back when ready.",
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_end()
                .child(render_switch_back_button(
                    agent_id,
                    format!("failback-btn-{agent_id}"),
                    cx,
                )),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AssetSource;

    #[test]
    fn needs_you_icons_exist_in_assets() {
        let assets = crate::AkortAssets;
        for name in [
            "inbox",
            "check",
            "chevron-right",
            "arrow-up",
            "list-checks",
            "rotate-ccw",
            "ban",
            "zap",
            "external-link",
            "sliders-horizontal",
            "info",
            AgentState::NeedsYou.icon_name(),
            AgentState::Failed.icon_name(),
        ] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing needs_you icon: {path}"
            );
        }
    }

    #[test]
    fn matches_filter_routes_request_kinds() {
        let blocking_decision = v1::OwnerRequest {
            blocking: true,
            body: Some(v1::owner_request::Body::Decision(
                v1::DecisionBody::default(),
            )),
            ..Default::default()
        };
        let approval = v1::OwnerRequest {
            blocking: false,
            body: Some(v1::owner_request::Body::Approval(
                v1::ApprovalBody::default(),
            )),
            ..Default::default()
        };
        let ci = v1::OwnerRequest {
            blocking: false,
            body: Some(v1::owner_request::Body::FailedCi(
                v1::FailedCiBody::default(),
            )),
            ..Default::default()
        };

        assert!(matches_filter(&blocking_decision, InboxFilter::All));
        assert!(matches_filter(&blocking_decision, InboxFilter::Blocking));
        assert!(!matches_filter(&blocking_decision, InboxFilter::Approvals));

        assert!(matches_filter(&approval, InboxFilter::Approvals));
        assert!(!matches_filter(&approval, InboxFilter::Blocking));

        assert!(matches_filter(&ci, InboxFilter::Ci));
        assert!(!matches_filter(&ci, InboxFilter::Approvals));
    }

    #[test]
    fn approval_preview_never_fabricates_when_absent() {
        let empty = v1::ApprovalBody {
            summary: "Run snapshot".to_owned(),
            ..Default::default()
        };
        assert_eq!(approval_preview_lines(&empty), None);

        let populated = v1::ApprovalBody {
            summary: "Run snapshot".to_owned(),
            command_preview: Some("cargo test -p atlas".to_owned()),
            payload_preview: Some("{\"head\":\"abc123\"}".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            approval_preview_lines(&populated),
            Some(vec![
                ("cargo test -p atlas".to_owned(), true),
                ("{\"head\":\"abc123\"}".to_owned(), false),
            ])
        );
    }

    #[test]
    fn failed_ci_never_fabricates_location_or_excerpt() {
        let empty = v1::FailedCiBody {
            pr_id: "pr-92".to_owned(),
            check_name: "usage_export_day".to_owned(),
            ..Default::default()
        };
        assert_eq!(failed_ci_display(&empty), (None, None));

        let populated = v1::FailedCiBody {
            pr_id: "pr-92".to_owned(),
            check_name: "usage_export_day".to_owned(),
            location: Some("src/export.rs:216".to_owned()),
            excerpt: Some("day boundary mismatch".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            failed_ci_display(&populated),
            (Some("src/export.rs:216"), Some("day boundary mismatch"))
        );
    }

    #[test]
    fn decision_answer_never_submits_empty_phantom_text() {
        assert_eq!(build_decision_answer("", "   ", "env-1"), None);
        let custom = build_decision_answer("opt-a", "Every 10s", "env-1").unwrap();
        assert!(matches!(
            custom.answer,
            Some(v1::request_answer::Answer::CustomRef(ref r)) if r.id == "Every 10s"
        ));
        let opt = build_decision_answer("opt-a", "  ", "env-1").unwrap();
        assert!(matches!(
            opt.answer,
            Some(v1::request_answer::Answer::OptionKey(ref k)) if k == "opt-a"
        ));
    }

    #[test]
    fn keyboard_navigation_and_digit_mapping_are_clamped() {
        assert_eq!(step_card_index(0, -1, 3), 0);
        assert_eq!(step_card_index(0, 1, 3), 1);
        assert_eq!(step_card_index(2, 1, 3), 2);
        assert_eq!(step_card_index(5, 0, 0), 0);
        assert_eq!(digit_key_to_option_index("1"), Some(0));
        assert_eq!(digit_key_to_option_index("9"), Some(8));
        assert_eq!(digit_key_to_option_index("0"), None);
        assert_eq!(digit_key_to_option_index("j"), None);
    }
}
