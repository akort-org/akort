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
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, FontWeight, Global, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, WindowId, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::{LayoutRects, PANEL_TOOLBAR_H};
use akort_ui_kit::shortcuts;
use akort_ui_kit::text_input::{self, TextInputConfig, TextInputEvent};
use akort_ui_kit::theme;
use akort_ui_session::command_center::{NeedsScope, primary_resolve_action};
use akort_ui_session::session::{DesktopSession, resolve_agent_route_view};

pub use akort_ui_session::command_center::request_matches_approvals_filter;
pub use akort_ui_session::request_text::{
    ModelApprovalLabels, active_browser_tab_bindings, format_model_approval_labels,
};
pub use model::{BrowserOriginCardView, format_browser_origin_card, resolved_model_approvals};

#[doc(hidden)]
pub use outcome::{
    answering_actions, render_answer_notice, render_answer_outcomes, send_again_button,
};
pub use selection::focused_request_id;
#[doc(hidden)]
pub use selection::reveal_request;
use selection::{
    CardContent, CardMark, InboxCard, InboxSelection, focus_when_revealed, selectable,
};

#[doc(hidden)]
pub use akort_ui_session::command_center::InboxFilter;

const PAGE_W: f32 = 960.0;
const CUSTOM_ANSWER_PLACEHOLDER: &str = "Type a custom answer…";

pub const MAX_VISIBLE_REVERSE_ITEMS: usize = 10;

pub fn visible_slice_len(total: usize, expanded: bool, cap: usize) -> usize {
    if expanded { total } else { total.min(cap) }
}

#[derive(Default)]
#[doc(hidden)]
pub struct NeedsYouUiState {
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

type CoverCheck = Rc<dyn Fn(&DesktopSession, &App) -> bool>;

/// How the main window tells whether a layer lies over its page; it alone knows them all.
struct InboxCover {
    window_id: WindowId,
    is_covered: CoverCheck,
}

impl Global for InboxCover {}

/// Asked before the inbox takes the focus or a key, because layers open without a redraw of the inbox.
pub fn follow_cover(
    window_id: WindowId,
    is_covered: impl Fn(&DesktopSession, &App) -> bool + 'static,
    cx: &mut App,
) {
    cx.set_global(InboxCover {
        window_id,
        is_covered: Rc::new(is_covered),
    });
}

/// Ends `follow_cover`, unless another window has taken over since.
pub fn forget_cover(window_id: WindowId, cx: &mut App) {
    let cover = cx.try_global::<InboxCover>();
    if cover.is_some_and(|cover| cover.window_id == window_id) {
        cx.remove_global::<InboxCover>();
    }
}

fn is_covered(session: &DesktopSession, cx: &App) -> bool {
    let cover = cx.try_global::<InboxCover>();
    cover.is_some_and(|cover| (cover.is_covered)(session, cx))
}

/// Whether the inbox must draw again once nothing lies over it.
pub fn waits_for_uncover(cx: &App) -> bool {
    let ui = cx.try_global::<NeedsYouUiState>();
    ui.is_some_and(|ui| ui.selection.waits_for_view())
}

#[doc(hidden)]
pub fn request_id(req: &v1::OwnerRequest) -> String {
    req.r#ref
        .as_ref()
        .map_or_else(String::new, |r| r.id.clone())
}

fn answer_input_key(req_id: &str) -> String {
    format!("needs-you-answer-{req_id}")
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
    if is_covered(session, cx) {
        return;
    }
    let scope = session.needs_scope();
    let ui = cx.default_global::<NeedsYouUiState>();
    sync_scope(ui, &scope);
    let cards = visible_cards(session, session.center.inbox_filter);
    let Some(index) = cards.order.iter().position(|listed| listed == card) else {
        return;
    };
    if !ui
        .selection
        .is_actionable(card, cards.content(session, index).as_ref())
    {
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

/// Cards on screen under `filter`: matching requests, then agents that can leave a fallback route.
fn visible_cards(session: &DesktopSession, filter: InboxFilter) -> VisibleCards<'_> {
    let scope = session.needs_scope();
    let requests: Vec<_> = session
        .requests_in(&scope)
        .into_iter()
        .filter(|r| r.body.is_some() && filter.matches(r))
        .collect();
    let failbacks = if filter == InboxFilter::All {
        session.failback_agents_in(&scope)
    } else {
        Vec::new()
    };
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

impl VisibleCards<'_> {
    fn content(&self, session: &DesktopSession, index: usize) -> Option<CardContent> {
        match self.order.get(index)? {
            InboxCard::Request(_) => {
                let request = (*self.requests.get(index)?).clone();
                Some(CardContent::Request(Box::new(request)))
            }
            InboxCard::Failback(agent_id) => {
                let route = resolve_agent_route_view(&session.snapshot, agent_id);
                Some(CardContent::Route {
                    pin_generation: route.pin_generation,
                    name: route.display_full,
                })
            }
        }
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
    let target = session.pending_reveal()?;
    session
        .requests_in(scope)
        .into_iter()
        .find(|req| req.body.is_some() && request_id(req) == target)
}

/// Applies a pending reveal to `ui`; returns true if the session's inbox filter must be cleared.
fn apply_reveal(req: &v1::OwnerRequest, filter: InboxFilter, ui: &mut NeedsYouUiState) -> bool {
    ui.selection
        .reveal_card(InboxCard::Request(request_id(req)));
    !filter.matches(req)
}

fn handle_key(
    session: &mut DesktopSession,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    if is_covered(session, cx) {
        return;
    }
    let ks = &event.keystroke;
    let primary = shortcuts::is_primary_mod(&ks.modifiers);
    let input_focused = text_input::is_any_text_input_focused(window, cx);
    let scope = session.needs_scope();
    let ui = cx.default_global::<NeedsYouUiState>();
    sync_scope(ui, &scope);
    let cards = visible_cards(session, session.center.inbox_filter);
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
        && ui
            .selection
            .is_actionable(&card, cards.content(session, index).as_ref())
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

fn set_filter(session: &mut DesktopSession, filter: InboxFilter, cx: &mut Context<DesktopSession>) {
    cx.default_global::<NeedsYouUiState>().selection.restart();
    session.set_inbox_filter(filter, cx);
    // The restarted selection shows even if the filter was active already.
    cx.notify();
}

fn toolbar_summary(shown: &[&v1::OwnerRequest]) -> String {
    let blocking = shown.iter().filter(|r| r.blocking).count();
    let noun = if shown.len() == 1 {
        "request"
    } else {
        "requests"
    };
    match (shown.len(), blocking) {
        (0, _) => "No open requests".to_owned(),
        (total, 0) => format!("{total} {noun}"),
        (total, blocking) => format!("{total} {noun} · {blocking} blocking"),
    }
}

fn render_toolbar(
    session: &DesktopSession,
    shown: &[&v1::OwnerRequest],
    filter: InboxFilter,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let summary = toolbar_summary(shown);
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
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| set_filter(s, tab, cx)))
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
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| set_filter(s, InboxFilter::All, cx))),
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
    let mut filter = session.center.inbox_filter;
    let reveal_action = {
        let ui = cx.default_global::<NeedsYouUiState>();
        sync_scope(ui, &scope);
        pending_reveal_target(session, &scope).map(|req| {
            let clear_filter = apply_reveal(req, filter, ui);
            (request_id(req), clear_filter)
        })
    };
    if let Some((expected, clear_filter)) = reveal_action {
        if clear_filter {
            filter = InboxFilter::All;
        }
        let session_entity = cx.entity();
        cx.defer(move |cx| {
            session_entity.update(cx, |s, cx| {
                if s.pending_reveal() == Some(expected.as_str()) {
                    let _ = s.take_reveal_request();
                    if clear_filter {
                        s.set_inbox_filter(InboxFilter::All, cx);
                    }
                }
            });
        });
    }
    let ui = cx.default_global::<NeedsYouUiState>();
    let scroll = ui.selection.scroll_handle();
    let cards = visible_cards(session, filter);
    let current = ui.selection.resolve(&cards.order);
    let mut drawn = current.and_then(|index| cards.content(session, index));
    let VisibleCards {
        requests,
        failbacks,
        order,
    } = cards;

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
        let drawn = drawn.take_if(|_| mark == CardMark::Chosen);
        column = column.children(content.map(|content| {
            let el = selectable(card, mark, drawn, content, cx);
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
        .child(focus_when_revealed(focus_handle, cx.entity()))
        .child(render_toolbar(session, &requests, filter, bump, cx))
        .child(body)
        .into_any_element()
}
