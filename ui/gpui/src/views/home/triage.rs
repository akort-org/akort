//! Needs you on Overview: the first requests and paused leads, answerable in place.

use std::collections::HashSet;

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use crate::v1::owner_request::Body;
use crate::views::overlays::prompt_severity;
use crate::views::sidebar::resolve_project_favicon;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::format::relative_age;
use akort_ui_kit::project_icon::render_project_icon;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::command_center::{
    NeedsKey, NeedsScope, OVERVIEW_NEEDS, RequestPrimaryAction, safe_primary_action,
};
use akort_ui_session::project_index::ProjectIndex;
use akort_ui_session::request_text::request_question;
use akort_ui_session::session::{CommandCenterView, DesktopSession};
use akort_ui_work::needs_you::{
    self, InboxFilter, NeedsYouUiState, build_decision_answer, request_id,
};

use super::pulse::now_unix_secs;
use super::{GAP, HomePage, col, row, work};

pub const MAX_TRIAGE_CARDS: usize = OVERVIEW_NEEDS;

pub(super) fn request_mission<'a>(
    session: &'a DesktopSession,
    req: &'a v1::OwnerRequest,
) -> Option<(&'a str, &'a v1::Mission)> {
    let id = session.snapshot.needs_you_source(req).mission_id?;
    Some((id, session.snapshot.missions.get(id)?))
}

/// One card of the section.
pub(super) enum Need {
    Request(Box<v1::OwnerRequest>),
    /// A recovery batch by its id.
    Recovery(String),
}

pub(super) fn shown_needs(session: &DesktopSession, keys: Vec<NeedsKey>) -> Vec<Need> {
    let need = |key| match key {
        NeedsKey::Request(id) => {
            let request = session.snapshot.requests.get(&id);
            request.map(|request| Need::Request(Box::new(request.clone())))
        }
        NeedsKey::Recovery(id) => Some(Need::Recovery(id)),
    };
    keys.into_iter().filter_map(need).collect()
}

/// Threads with an open request, in every project.
pub(super) fn asking_threads(session: &DesktopSession) -> HashSet<&str> {
    let requests = session.requests_in(&NeedsScope::All);
    let threads = requests
        .into_iter()
        .filter_map(|req| request_mission(session, req));
    threads.map(|(id, _)| id).collect()
}

/// Open requests, optionally only those raised by one project's threads.
pub fn requests_for_project<'a>(
    session: &'a DesktopSession,
    project_id: Option<&str>,
) -> Vec<&'a v1::OwnerRequest> {
    session
        .requests_in(&project_id.map_or(NeedsScope::All, |id| NeedsScope::Project(id.to_owned())))
}

fn kind(req: &v1::OwnerRequest) -> (&'static str, Tone) {
    match &req.body {
        Some(Body::FailedCi(_)) => ("Failed check", Tone::Danger),
        Some(Body::ActionPrompt(prompt)) => prompt_severity(prompt),
        _ if req.blocking => ("Blocking", Tone::Warn),
        Some(Body::Decision(_)) => ("Decision", Tone::Warn),
        Some(Body::Escalation(_)) => ("Question", Tone::Warn),
        Some(
            Body::Approval(_) | Body::Grant(_) | Body::ModelApproval(_) | Body::BrowserOrigin(_),
        ) => ("Approval", Tone::Warn),
        None => ("Request", Tone::Warn),
    }
}

pub(super) fn render_caught_up(bump: f32) -> AnyElement {
    row()
        .debug_selector(|| "home-caught-up".to_owned())
        .justify_center()
        .gap(px(8.0))
        .py(px(12.0))
        .child(components::icon(
            "circle-check",
            15.0,
            AgentState::Running.color(),
        ))
        .child(components::text(
            theme::size::NODE_TITLE + bump,
            theme::MUTED,
            "You're all caught up",
        ))
        .into_any_element()
}

pub(super) fn render_triage(
    session: &DesktopSession,
    page: &HomePage,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let now = now_unix_secs();
    let (count, bump) = (page.needs_count, page.rows.bump);
    let mut header = row()
        .h(px(24.0))
        .gap(px(8.0))
        .child(components::section_label("NEEDS YOU"))
        .child(components::count_pill(count, Tone::Warn))
        .child(div().flex_1());
    if count > page.needs.len() {
        header = header.child(
            components::ghost_button("home-needs-you-all", "View all")
                .debug_selector(|| "home-needs-you-all".to_owned())
                .h(px(24.0))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.default_global::<NeedsYouUiState>().filter = InboxFilter::All;
                    s.open_command_center(CommandCenterView::NeedsYou, cx);
                })),
        );
    }
    let two_column = page.rows.two_column && page.needs.len() > 1;
    let columns = if two_column { 2 } else { 1 };
    let mut section = col().gap(px(GAP)).child(header);
    for pair in page.needs.chunks(columns) {
        let mut line = div().flex().flex_row().items_stretch().gap(px(GAP));
        for need in pair {
            let card = match need {
                Need::Request(req) => {
                    let index = &page.rows.cards.index;
                    let card = render_card(session, index, req, now, bump, cx);
                    Some((request_id(req), card))
                }
                Need::Recovery(id) => {
                    work::render_recovery(session, id, bump, cx).map(|card| (id.clone(), card))
                }
            };
            let tracked = card.map(|(id, card)| page.exposure.track_request(id, card));
            let cell = div().flex().flex_row().items_stretch().flex_1().min_w_0();
            line = line.child(cell.children(tracked));
        }
        if pair.len() < columns {
            line = line.child(div().flex_1());
        }
        section = section.child(line);
    }
    section.into_any_element()
}

fn run_primary(
    session: &mut DesktopSession,
    request_id: &str,
    action: &RequestPrimaryAction,
    cx: &mut Context<DesktopSession>,
) {
    match action {
        RequestPrimaryAction::DecisionOption { option_key, .. } => {
            let env_id = session.snapshot.environment_id.clone();
            if let Some(answer) = build_decision_answer(option_key, "", &env_id) {
                session.answer_request(request_id, answer, cx);
            }
        }
        RequestPrimaryAction::ActionPrompt(action) => {
            session.execute_action_prompt_action(request_id, action, cx);
        }
    }
}

fn render_card(
    session: &DesktopSession,
    index: &ProjectIndex,
    req: &v1::OwnerRequest,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = session.snapshot.needs_you_source(req);
    let project = request_mission(session, req).and_then(|(_, mission)| {
        let mut projects = index.active.iter().map(|threads| &threads.project);
        projects.find(|project| project.id == mission.project_id)
    });
    let thread = source.mission_title.or(source.agent_title);
    let (kind_label, tone) = kind(req);
    let age = relative_age(req.created_at.as_ref().map(|t| t.seconds), now);

    let mut heading = row().flex_1().gap(px(8.0));
    if let Some(project) = project {
        let favicon = resolve_project_favicon(project, session, cx);
        heading = heading
            .child(render_project_icon(
                &project.name,
                project.settings.as_ref(),
                favicon,
                18.0,
            ))
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    project.name.clone(),
                )
                .flex_none(),
            );
    }
    if let Some(thread) = thread {
        heading = heading.child(
            components::title(theme::size::NODE_TITLE + bump, thread.to_owned())
                .min_w_0()
                .truncate(),
        );
    }

    let mut actions = row().gap(px(8.0));
    if session.is_answering(&req_id) {
        let id = format!("home-sending-{req_id}");
        actions = actions.children(needs_you::answering_actions(session, &req_id, id, cx));
    } else if session.can_send_again(&req_id) {
        actions = actions.child(needs_you::send_again_button(&req_id, cx));
    } else if let Some(action) = safe_primary_action(req) {
        let answer_id = req_id.clone();
        let label = action.label().to_owned();
        let id = SharedString::from(format!("home-answer-{req_id}"));
        let selector = id.to_string();
        actions = actions.child(
            components::primary_button(id, "")
                .debug_selector(move || selector)
                .min_w_0()
                .child(div().min_w_0().truncate().child(label))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    run_primary(s, &answer_id, &action, cx);
                })),
        );
    }
    let review_id = req_id.clone();
    let id = SharedString::from(format!("home-review-{req_id}"));
    let selector = id.to_string();
    actions = actions
        .child(
            components::secondary_button(id, "Review")
                .debug_selector(move || selector)
                .flex_none()
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.open_request(&review_id, cx);
                })),
        )
        .child(div().flex_1());
    if let Some(age) = age {
        actions = actions.child(
            components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, age).flex_none(),
        );
    }

    // As high as its neighbour in the same line.
    let mut card = components::card()
        .h_full()
        .p(px(16.0))
        .gap(px(12.0))
        .border_color(theme::BORDER_AMBER)
        .child(
            row()
                .gap(px(12.0))
                .child(heading)
                .child(components::state_pill(kind_label, tone.fg(), tone.fill())),
        );
    if let Some(question) = request_question(req) {
        card = card.child(
            components::text(theme::size::CONVERSATION + bump, theme::BODY, question)
                .font_weight(FontWeight::NORMAL)
                .line_height(px(theme::size::CONVERSATION_LINE + bump))
                .line_clamp(2),
        );
    }
    card.children(needs_you::render_answer_notice(session, &req_id, bump))
        .child(div().flex_1())
        .child(actions)
        .into_any_element()
}
