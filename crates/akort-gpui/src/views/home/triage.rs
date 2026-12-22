//! Needs you: the few requests that block work, answerable in place.

use std::collections::HashSet;

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components::{self, Tone};
use crate::project_icon::render_project_icon;
use crate::session::{DesktopSession, PanelTab};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::v1::owner_request::Body;
use crate::views::needs_you::{
    self, InboxFilter, NeedsYouUiState, build_decision_answer, format_model_approval_labels,
    request_id,
};
use crate::views::sidebar::{ProjectGroup, resolve_project_favicon};

use super::pulse::now_unix_secs;
use super::{GAP, col, row};

pub const MAX_TRIAGE_CARDS: usize = 4;

pub(super) fn request_mission<'a>(
    session: &'a DesktopSession,
    req: &'a v1::OwnerRequest,
) -> Option<(&'a str, &'a v1::Mission)> {
    let id = session.snapshot.needs_you_source(req).mission_id?;
    Some((id, session.snapshot.missions.get(id)?))
}

/// Everything Home shows about open requests, read once per render.
pub(super) struct HomeRequests<'a> {
    /// Requests to answer, narrowed to the filtered project.
    pub(super) requests: Vec<&'a v1::OwnerRequest>,
    /// Threads with an open request, in every project.
    pub(super) asking: HashSet<&'a str>,
}

impl<'a> HomeRequests<'a> {
    pub(super) fn project(session: &'a DesktopSession, project_id: Option<&str>) -> Self {
        let mut requests = session.owner_requests();
        let mut asking = HashSet::new();
        requests.retain(|req| {
            let mission = request_mission(session, req);
            asking.extend(mission.map(|(id, _)| id));
            project_id
                .is_none_or(|project| mission.is_some_and(|(_, m)| m.project_id.trim() == project))
        });
        Self { requests, asking }
    }
}

/// Open requests, optionally only those raised by one project's threads.
pub fn requests_for_project<'a>(
    session: &'a DesktopSession,
    project_id: Option<&str>,
) -> Vec<&'a v1::OwnerRequest> {
    HomeRequests::project(session, project_id).requests
}

/// `None` when the time is missing or in the future, so the card omits it.
pub fn relative_age(created_at_secs: Option<i64>, now_secs: i64) -> Option<String> {
    let age = now_secs - created_at_secs.filter(|secs| *secs > 0)?;
    Some(match age {
        ..0 => return None,
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{}m ago", age / 60),
        3_600..86_400 => format!("{}h ago", age / 3_600),
        _ => format!("{}d ago", age / 86_400),
    })
}

fn kind(req: &v1::OwnerRequest) -> (&'static str, Tone) {
    match &req.body {
        Some(Body::FailedCi(_)) => ("Failed check", Tone::Danger),
        _ if req.blocking => ("Blocking", Tone::Warn),
        Some(Body::Decision(_)) => ("Decision", Tone::Warn),
        Some(Body::Escalation(_)) => ("Question", Tone::Warn),
        Some(
            Body::Approval(_) | Body::Grant(_) | Body::ModelApproval(_) | Body::BrowserOrigin(_),
        ) => ("Approval", Tone::Warn),
        None => ("Request", Tone::Warn),
    }
}

fn question(req: &v1::OwnerRequest) -> Option<String> {
    let text = match req.body.as_ref()? {
        Body::Decision(b) => b.question.clone(),
        Body::Escalation(b) => b.question.clone(),
        Body::Grant(b) => b.reason.clone(),
        Body::Approval(b) => b.summary.clone(),
        Body::FailedCi(b) if b.check_name.trim().is_empty() => String::new(),
        Body::FailedCi(b) => format!("{} failed", b.check_name.trim()),
        Body::ModelApproval(b) => format!("{}?", format_model_approval_labels(b).allow_label),
        Body::BrowserOrigin(b) if !b.summary.trim().is_empty() => b.summary.clone(),
        Body::BrowserOrigin(b) if !b.target_origin.trim().is_empty() => {
            format!("Allow the browser to open {}?", b.target_origin.trim())
        }
        Body::BrowserOrigin(_) => String::new(),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn recommended_option(req: &v1::OwnerRequest) -> Option<&v1::DecisionOption> {
    match req.body.as_ref()? {
        Body::Decision(decision) => decision
            .options
            .iter()
            .find(|o| o.recommended && !o.option_key.is_empty() && !o.label.trim().is_empty()),
        _ => None,
    }
}

/// Opens the Needs you tab of the request's thread with that request selected and focused.
fn review_request(session: &mut DesktopSession, req_id: &str, cx: &mut Context<DesktopSession>) {
    let mission = session
        .snapshot
        .requests
        .get(req_id)
        .and_then(|req| request_mission(session, req))
        .map(|(id, _)| id.to_owned());
    if let Some(mission) = mission.filter(|id| *id != session.active_mission_id) {
        session.select_mission(mission, cx);
    }
    session.set_tab(PanelTab::NeedsYou, cx);
    needs_you::reveal_request(req_id, cx);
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
    groups: &[ProjectGroup],
    requests: &[&v1::OwnerRequest],
    two_column: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let now = now_unix_secs();
    let mut header = row()
        .h(px(24.0))
        .gap(px(8.0))
        .child(components::section_label("NEEDS YOU"))
        .child(components::count_pill(requests.len(), Tone::Warn))
        .child(div().flex_1());
    if requests.len() > MAX_TRIAGE_CARDS {
        header = header.child(
            components::ghost_button("home-needs-you-all", "View all")
                .debug_selector(|| "home-needs-you-all".to_owned())
                .h(px(24.0))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.set_tab(PanelTab::NeedsYou, cx);
                    cx.default_global::<NeedsYouUiState>().filter = InboxFilter::All;
                })),
        );
    }
    let shown = &requests[..requests.len().min(MAX_TRIAGE_CARDS)];
    let columns = if two_column && shown.len() > 1 { 2 } else { 1 };
    let mut section = col().gap(px(GAP)).child(header);
    for pair in shown.chunks(columns) {
        let mut line = div().flex().flex_row().items_stretch().gap(px(GAP));
        for req in pair {
            line = line.child(render_card(session, groups, req, now, bump, cx));
        }
        if pair.len() < columns {
            line = line.child(div().flex_1());
        }
        section = section.child(line);
    }
    section.into_any_element()
}

fn render_card(
    session: &DesktopSession,
    groups: &[ProjectGroup],
    req: &v1::OwnerRequest,
    now: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let req_id = request_id(req);
    let source = session.snapshot.needs_you_source(req);
    let project = request_mission(session, req)
        .and_then(|(_, mission)| groups.iter().find(|g| g.id == mission.project_id));
    let thread = source.mission_title.or(source.agent_title);
    let (kind_label, tone) = kind(req);
    let age = relative_age(req.created_at.as_ref().map(|t| t.seconds), now);

    let mut heading = row().flex_1().gap(px(8.0));
    if let Some(group) = project {
        let favicon = resolve_project_favicon(group, session, cx);
        heading = heading
            .child(render_project_icon(
                &group.name,
                group.settings.as_ref(),
                favicon,
                18.0,
            ))
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    group.name.clone(),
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
        actions = actions.child(needs_you::sending_button(format!("home-sending-{req_id}")));
    } else if let Some(option) = recommended_option(req) {
        let (answer_id, option_key) = (req_id.clone(), option.option_key.clone());
        let id = SharedString::from(format!("home-answer-{req_id}"));
        let selector = id.to_string();
        actions = actions.child(
            components::primary_button(id, "")
                .debug_selector(move || selector)
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child(option.label.trim().to_owned()),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let env_id = s.snapshot.environment_id.clone();
                    if let Some(answer) = build_decision_answer(&option_key, "", &env_id) {
                        s.answer_request(&answer_id, answer, cx);
                    }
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
                    review_request(s, &review_id, cx);
                })),
        )
        .child(div().flex_1());
    if let Some(age) = age {
        actions = actions.child(
            components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, age).flex_none(),
        );
    }

    let mut card = components::card()
        .flex_1()
        .p(px(16.0))
        .gap(px(12.0))
        .border_color(theme::BORDER_AMBER)
        .child(
            row()
                .gap(px(12.0))
                .child(heading)
                .child(components::state_pill(kind_label, tone.fg(), tone.fill())),
        );
    if let Some(question) = question(req) {
        card = card.child(
            components::text(theme::size::CONVERSATION + bump, theme::BODY, question)
                .font_weight(FontWeight::NORMAL)
                .line_height(px(theme::size::CONVERSATION_LINE + bump))
                .line_clamp(2),
        );
    }
    if let Some(reason) = session.answer_error(&req_id) {
        card = card.child(needs_you::answer_error(&req_id, reason, bump));
    }
    card.child(div().flex_1()).child(actions).into_any_element()
}
