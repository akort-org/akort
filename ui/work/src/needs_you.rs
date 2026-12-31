//! Needs you: cross-thread inbox, blocking first, explicit Send answer, approvals and failback.

mod action_prompt;
mod browser_tabs;
mod card;
mod decision;
mod history;
mod model;
mod model_approval;
mod outcome;
mod requests;
mod selection;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use gpui::{
    AnyElement, ClickEvent, Context, FocusHandle, FontWeight, Global, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutRects, PANEL_TOOLBAR_H};
use akort_ui_kit::shortcuts;
use akort_ui_kit::text_input::{self, TextInputConfig, TextInputEvent};
use akort_ui_kit::theme;
use akort_ui_session::command_center::{NeedsScope, primary_resolve_action};
use akort_ui_session::session::DesktopSession;

pub use akort_ui_session::request_text::{
    ModelApprovalLabels, active_browser_tab_bindings, format_model_approval_labels,
};
pub use model::{
    BrowserOriginCardView, format_browser_origin_card, request_matches_approvals_filter,
    resolved_model_approvals,
};

#[doc(hidden)]
pub use outcome::{
    answering_actions, render_answer_notice, render_answer_outcomes, send_again_button,
};
pub use selection::focused_request_id;
#[doc(hidden)]
pub use selection::reveal_request;
use selection::{InboxCard, InboxSelection, focus_when_revealed, selectable};

const PAGE_W: f32 = 960.0;
const CUSTOM_ANSWER_PLACEHOLDER: &str = "Type a custom answer…";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[doc(hidden)]
pub enum InboxFilter {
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

    /// Resolved approvals and connected browser tabs belong to these filters.
    const fn shows_history(self) -> bool {
        matches!(self, Self::All | Self::Approvals)
    }
}

pub const MAX_VISIBLE_REVERSE_ITEMS: usize = 10;

pub fn visible_slice_len(total: usize, expanded: bool, cap: usize) -> usize {
    if expanded { total } else { total.min(cap) }
}

#[derive(Default)]
#[doc(hidden)]
pub struct NeedsYouUiState {
    #[doc(hidden)]
    pub filter: InboxFilter,
    last_scope: Option<NeedsScope>,
    selection: InboxSelection,
    chosen_options: HashMap<String, String>,
    expanded_commands: HashSet<String>,
    show_all_recent_decisions: bool,
    show_all_relaxed_policies: bool,
    show_all_tab_bindings: bool,
    subscriptions: HashMap<String, Subscription>,
    focus_handle: Option<FocusHandle>,
}

impl Global for NeedsYouUiState {}

#[doc(hidden)]
pub fn request_id(req: &v1::OwnerRequest) -> String {
    req.r#ref
        .as_ref()
        .map_or_else(String::new, |r| r.id.clone())
}

fn answer_input_key(req_id: &str) -> String {
    format!("needs-you-answer-{req_id}")
}

fn matches_filter(req: &v1::OwnerRequest, filter: InboxFilter) -> bool {
    match filter {
        InboxFilter::All => true,
        InboxFilter::Blocking => req.blocking,
        InboxFilter::Approvals => request_matches_approvals_filter(req),
        InboxFilter::Ci => matches!(req.body, Some(v1::owner_request::Body::FailedCi(_))),
    }
}

fn digit_key_to_option_index(key: &str) -> Option<usize> {
    let bytes = key.as_bytes();
    if bytes.len() == 1 && (b'1'..=b'9').contains(&bytes[0]) {
        Some((bytes[0] - b'1') as usize)
    } else {
        None
    }
}

#[doc(hidden)]
pub fn build_decision_answer(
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
    cx: &mut Context<DesktopSession>,
) -> gpui::Entity<text_input::TextInput> {
    let key = answer_input_key(req_id);
    let input = text_input::input_for(
        &key,
        TextInputConfig::single_line(CUSTOM_ANSWER_PLACEHOLDER),
        cx,
    );
    let subscribed = cx
        .try_global::<NeedsYouUiState>()
        .is_some_and(|s| s.subscriptions.contains_key(&key));
    if !subscribed {
        let card = InboxCard::Request(req_id.to_owned());
        let sub = cx.subscribe(&input, move |session, _, event, cx| match event {
            TextInputEvent::Change(_) => cx.notify(),
            TextInputEvent::Submit | TextInputEvent::SecondarySubmit => {
                confirm_or_choose(session, &card, cx);
            }
            _ => {}
        });
        cx.default_global::<NeedsYouUiState>()
            .subscriptions
            .insert(key, sub);
    }
    input
}

/// Every keyboard confirmation: acts on a chosen card on screen, else only chooses and reveals it.
fn confirm_or_choose(
    session: &mut DesktopSession,
    card: &InboxCard,
    cx: &mut Context<DesktopSession>,
) {
    let scope = session.needs_scope();
    let ui = cx.default_global::<NeedsYouUiState>();
    sync_scope(ui, &scope);
    let cards = visible_cards(session, ui.filter);
    let Some(index) = cards.order.iter().position(|listed| listed == card) else {
        return;
    };
    if !ui.selection.is_actionable(card) {
        ui.selection.choose_and_reveal(card.clone());
        cx.notify();
        return;
    }
    match card {
        InboxCard::Request(_) => {
            let request = cards.requests[index].clone();
            confirm_focused_request(session, &request, cx);
        }
        InboxCard::Failback(agent_id) => session.failback_agent(agent_id, cx),
    }
}

/// Drops an accepted answer from its form, but nothing the user changed since sending it.
fn forget_sent_answer(
    req_id: &str,
    option: &str,
    custom: &str,
    input: &gpui::Entity<text_input::TextInput>,
    cx: &mut Context<DesktopSession>,
) {
    if input.read(cx).text() == custom {
        input.update(cx, |i, cx| i.clear(cx));
    }
    let chosen = &mut cx.default_global::<NeedsYouUiState>().chosen_options;
    if chosen.get(req_id).is_some_and(|key| key == option) {
        chosen.remove(req_id);
    }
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
                TextInputConfig::single_line(CUSTOM_ANSWER_PLACEHOLDER),
                cx,
            );
            let custom = input.read(cx).text().to_owned();
            let env_id = session.snapshot.environment_id.clone();
            if let Some(answer) = build_decision_answer(&chosen, &custom, &env_id) {
                session.answer_request_then(&req_id.clone(), answer, cx, move |_, cx| {
                    forget_sent_answer(&req_id, &chosen, &custom, &input, cx);
                });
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
        Some(v1::owner_request::Body::ActionPrompt(prompt)) => {
            if let Some(action) = primary_resolve_action(prompt) {
                session.execute_action_prompt_action(&req_id, action, cx);
            }
        }
        None => {}
    }
}

struct VisibleCards<'a> {
    requests: Vec<&'a v1::OwnerRequest>,
    failbacks: Vec<String>,
    /// Both of the above, in the order they are shown and stepped through.
    order: Vec<InboxCard>,
}

/// Cards on screen: matching requests, then agents that can leave a fallback route.
fn visible_cards(session: &DesktopSession, filter: InboxFilter) -> VisibleCards<'_> {
    let scope = session.needs_scope();
    let open = session.requests_in(&scope);
    let failbacks = if filter == InboxFilter::All {
        session.failback_agents_in(&scope)
    } else {
        Vec::new()
    };
    let requests: Vec<_> = open
        .into_iter()
        .filter(|r| r.body.is_some() && matches_filter(r, filter))
        .collect();
    let order = requests
        .iter()
        .map(|req| InboxCard::Request(request_id(req)))
        .chain(failbacks.iter().cloned().map(InboxCard::Failback))
        .collect();
    VisibleCards {
        requests,
        failbacks,
        order,
    }
}

fn sync_scope(ui: &mut NeedsYouUiState, scope: &NeedsScope) {
    if ui.last_scope.as_ref() != Some(scope) {
        ui.selection.restart();
        ui.last_scope = Some(scope.clone());
    }
}

fn pending_reveal_target<'a>(
    session: &'a DesktopSession,
    scope: &NeedsScope,
) -> Option<&'a v1::OwnerRequest> {
    let target = session.center.reveal_request.as_deref()?;
    session
        .requests_in(scope)
        .into_iter()
        .find(|req| req.body.is_some() && request_id(req) == target)
}

fn apply_reveal(req: &v1::OwnerRequest, ui: &mut NeedsYouUiState) {
    if !matches_filter(req, ui.filter) {
        ui.filter = InboxFilter::All;
    }
    ui.selection
        .reveal_card(InboxCard::Request(request_id(req)));
}

fn handle_key(
    session: &mut DesktopSession,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    let ks = &event.keystroke;
    let primary = shortcuts::is_primary_mod(&ks.modifiers);
    let input_focused = text_input::is_any_text_input_focused(window, cx);
    let scope = session.needs_scope();
    let ui = cx.default_global::<NeedsYouUiState>();
    sync_scope(ui, &scope);
    let cards = visible_cards(session, ui.filter);
    let Some(index) = ui.selection.resolve(&cards.order) else {
        return;
    };
    let card = cards.order[index].clone();

    if primary && ks.key == "enter" && !ks.modifiers.shift && !ks.modifiers.alt {
        confirm_or_choose(session, &card, cx);
        cx.stop_propagation();
        return;
    }
    if input_focused || primary || ks.modifiers.alt {
        return;
    }

    let step = match ks.key.as_str() {
        "j" | "down" => Some(1),
        "k" | "up" => Some(-1),
        _ => None,
    };
    if let Some(step) = step {
        cx.default_global::<NeedsYouUiState>()
            .selection
            .step(step, &cards.order);
    } else if let Some(opt_idx) = digit_key_to_option_index(&ks.key)
        && ui.selection.is_actionable(&card)
        && let Some(req) = cards.requests.get(index)
        && let Some(v1::owner_request::Body::Decision(decision)) = &req.body
        && let Some(opt) = decision.options.get(opt_idx)
    {
        let req_id = request_id(req);
        cx.default_global::<NeedsYouUiState>()
            .chosen_options
            .insert(req_id.clone(), opt.option_key.clone());
        let input = text_input::input_for(
            &answer_input_key(&req_id),
            TextInputConfig::single_line(CUSTOM_ANSWER_PLACEHOLDER),
            cx,
        );
        input.update(cx, |i, cx| i.clear(cx));
    } else {
        return;
    }
    cx.notify();
    cx.stop_propagation();
}

fn set_filter(filter: InboxFilter, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<NeedsYouUiState>();
    ui.filter = filter;
    ui.selection.restart();
    cx.notify();
}

fn render_toolbar(
    session: &DesktopSession,
    scope: &NeedsScope,
    filter: InboxFilter,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let open = session.requests_in(scope);
    let blocking = open.iter().filter(|r| r.blocking).count();
    let noun = if open.len() == 1 {
        "request"
    } else {
        "requests"
    };
    let summary = match (open.len(), blocking) {
        (0, _) => "No open requests".to_owned(),
        (total, 0) => format!("{total} {noun}"),
        (total, blocking) => format!("{total} {noun} · {blocking} blocking"),
    };
    let hint = format!(
        "j / k or ↑ / ↓ to choose a request · 1–9 to pick an option · {} to confirm",
        shortcuts::chord("↵")
    );
    let mut toolbar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .flex_none()
        .h(px(PANEL_TOOLBAR_H))
        .px(px(20.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::NAV)
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, summary)
                .font_weight(FontWeight::MEDIUM)
                .flex_none(),
        )
        .child(
            div()
                .id("needs-you-shortcuts")
                .flex_none()
                .child(components::icon("keyboard", 14.0, theme::TERTIARY))
                .tooltip(components::text_tooltip(hint)),
        )
        .child(div().flex_1());
    if filter.shows_history() && session.snapshot.tab_bindings.is_empty() {
        toolbar = toolbar.child(
            components::icon_button("browser-bindings-refresh", "rotate-cw", false)
                .size(px(24.0))
                .tooltip(components::text_tooltip("Check for connected browser tabs"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_tab_bindings(cx))),
        );
    }
    toolbar
        .child(components::segmented(InboxFilter::ALL.map(|tab| {
            components::segment(
                SharedString::from(format!("inbox-filter-{}", tab.label())),
                tab.label(),
                filter == tab,
            )
            .debug_selector(move || format!("inbox-filter-{}", tab.label()))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| set_filter(tab, cx)))
        })))
        .into_any_element()
}

fn render_empty_state(
    scope: &NeedsScope,
    all_clear: bool,
    filter: InboxFilter,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if all_clear {
        let (title, detail) = match scope {
            NeedsScope::Thread(_) => (
                "Nothing needs you in this thread",
                "Questions, approvals and failed checks from this thread will show up here.",
            ),
            NeedsScope::Project(_) => (
                "Nothing needs you in this project",
                "Questions, approvals and failed checks from this project will show up here.",
            ),
            NeedsScope::All => (
                "You're all caught up",
                "Questions, approvals and failed checks that need you will show up here.",
            ),
        };
        return components::empty_state("circle-check", title, detail).into_any_element();
    }
    let what = match filter {
        InboxFilter::All => "open requests",
        InboxFilter::Blocking => "blocking requests",
        InboxFilter::Approvals => "approvals waiting",
        InboxFilter::Ci => "failed checks",
    };
    components::empty_state(
        "inbox",
        format!("No {what}"),
        "Other requests are still open under All.",
    )
    .child(
        components::secondary_button("inbox-clear-filter", "Show all")
            .mt(px(8.0))
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| set_filter(InboxFilter::All, cx))),
    )
    .into_any_element()
}

/// The scroll handle of `needs-you-scroll`, for callers that track card exposure.
pub fn inbox_scroll(cx: &mut Context<DesktopSession>) -> ScrollHandle {
    cx.default_global::<NeedsYouUiState>()
        .selection
        .scroll_handle()
}

/// Fills `layout.panel` (36px context bar + scoped request inbox).
pub fn render_needs_you(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_needs_you_tracked(session, layout, &|_, card| card, cx)
}

/// Same as [`render_needs_you`], passing every request card through `track` with its request id.
pub fn render_needs_you_tracked(
    session: &DesktopSession,
    layout: &LayoutRects,
    track: &dyn Fn(&str, AnyElement) -> AnyElement,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let handle = cx.default_global::<NeedsYouUiState>().focus_handle.clone();
    let focus_handle = handle.unwrap_or_else(|| {
        let handle = cx.focus_handle();
        cx.default_global::<NeedsYouUiState>().focus_handle = Some(handle.clone());
        handle
    });
    let scope = session.needs_scope();
    let reveal_id = {
        let ui = cx.default_global::<NeedsYouUiState>();
        sync_scope(ui, &scope);
        pending_reveal_target(session, &scope).map(|req| {
            apply_reveal(req, ui);
            request_id(req)
        })
    };
    if let Some(expected) = reveal_id {
        let session_entity = cx.entity();
        cx.defer(move |cx| {
            session_entity.update(cx, |s, _| {
                if s.center.reveal_request.as_deref() == Some(expected.as_str()) {
                    let _ = s.take_reveal_request();
                }
            });
        });
    }
    let ui = cx.default_global::<NeedsYouUiState>();
    let filter = ui.filter;
    let scroll = ui.selection.scroll_handle();
    let VisibleCards {
        requests,
        failbacks,
        order,
    } = visible_cards(session, filter);
    ui.selection.resolve(&order);

    let outcomes = render_answer_outcomes(session, bump, cx);
    let has_outcomes = !outcomes.is_empty();
    let mut column = components::page_column(PAGE_W)
        .flex_none()
        .gap(px(12.0))
        .children(outcomes);
    let empty = requests.is_empty() && failbacks.is_empty();
    for (idx, card) in order.into_iter().enumerate() {
        let mark = cx.default_global::<NeedsYouUiState>().selection.mark(&card);
        let req_id = match &card {
            InboxCard::Request(id) => Some(id.clone()),
            InboxCard::Failback(_) => None,
        };
        let content = match (&card, requests.get(idx)) {
            (InboxCard::Request(_), Some(req)) => {
                requests::render_request(session, req, mark, bump, cx)
            }
            (InboxCard::Failback(agent_id), _) => Some(requests::render_failback_card(
                session, agent_id, mark, bump, cx,
            )),
            (InboxCard::Request(_), None) => None,
        };
        column = column.children(content.map(|content| {
            let el = selectable(card, mark, content, cx);
            match req_id {
                Some(id) => track(&id, el),
                None => el,
            }
        }));
    }
    let mut has_history = false;
    if filter.shows_history() {
        let sections = [
            history::render_model_history(session, bump, cx),
            browser_tabs::render_browser_tabs(session, bump, cx),
        ];
        has_history = sections.iter().any(Option::is_some);
        column = column.children(sections.into_iter().flatten());
    }

    let mut body = div()
        .id("needs-you-scroll")
        .flex_1()
        .flex()
        .flex_col()
        .min_h_0()
        .track_scroll(&scroll)
        .overflow_y_scroll();
    if empty {
        body = body.child(render_empty_state(
            &scope,
            session.requests_in(&scope).is_empty(),
            filter,
            cx,
        ));
    }
    if !empty || has_history || has_outcomes {
        body = body.child(div().flex_none().w_full().p(px(20.0)).child(column));
    }

    div()
        .id("needs-you-root")
        .track_focus(&focus_handle)
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .capture_key_down(|event, _, cx| {
            // A held Enter must not choose a card and then confirm it.
            if event.is_held && event.keystroke.key == "enter" {
                cx.stop_propagation();
            }
        })
        .on_key_down(cx.listener(handle_key))
        .child(focus_when_revealed(focus_handle))
        .child(render_toolbar(session, &scope, filter, bump, cx))
        .child(body)
        .into_any_element()
}
