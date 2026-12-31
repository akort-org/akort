//! Approval, browser, check, file access, escalation and fallback cards.

use akort_client::shadow::atlas::PR_92;
use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, px,
};

use super::card::{
    RequestCard, SourceInfo, body_text, confirm_button, detail_block, resolve_source_info, row,
    switch_back_button,
};
use super::model::{approval_preview_lines, failed_ci_display};
use super::selection::CardMark;
use super::{
    NeedsYouUiState, action_prompt, answering_actions, decision, format_browser_origin_card,
    model_approval, render_answer_notice, request_id, send_again_button,
};
use crate::v1;
use crate::v1::owner_request::Body;
use crate::v1::request_answer::Answer;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::theme;
use akort_ui_session::session::{
    DesktopSession, DetailsSubView, PanelTab, resolve_agent_route_view,
};

pub(super) fn render_request(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let source = resolve_source_info(session, req);
    let mut card = match req.body.as_ref()? {
        Body::Decision(body) => decision::decision_card(session, req, source, body, mark, bump, cx),
        Body::Approval(body) => approval_card(req, source, body, mark, bump, cx),
        Body::FailedCi(body) => failed_ci_card(session, req, source, body, mark, bump, cx),
        Body::Grant(body) => grant_card(req, source, body, mark, bump, cx),
        Body::Escalation(body) => escalation_card(req, source, body, mark, cx),
        Body::ModelApproval(body) => {
            model_approval::model_approval_card(session, req, source, body, mark, bump, cx)
        }
        Body::BrowserOrigin(body) => browser_origin_card(req, source, body, mark, bump, cx),
        Body::ActionPrompt(prompt) => {
            action_prompt::action_prompt_card(req, source, prompt, mark, bump, cx)
        }
    };
    let req_id = request_id(req);
    if session.is_answering(&req_id) {
        let id = format!("request-sending-{req_id}");
        card.actions = answering_actions(session, &req_id, id, cx);
    } else if session.can_send_again(&req_id) && !matches!(req.body, Some(Body::Decision(_))) {
        let again = send_again_button(&req_id, cx).into_any_element();
        card.actions.insert(0, again);
    }
    card.body
        .extend(render_answer_notice(session, &req_id, bump));
    Some(card.render(bump, cx))
}

fn answer(
    req_id: &str,
    answer: Answer,
    cx: &mut Context<DesktopSession>,
) -> impl Fn(&ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static {
    let req_id = req_id.to_owned();
    cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.answer_request(
            &req_id,
            v1::RequestAnswer {
                answer: Some(answer.clone()),
            },
            cx,
        );
    })
}

fn approval(decision: v1::ApprovalDecision) -> Answer {
    Answer::Approval(decision as i32)
}

fn approval_details(approval: &v1::ApprovalBody, bump: f32) -> AnyElement {
    let mut block = detail_block();
    if let Some(detail) = approval.detail_ref.as_ref().filter(|r| !r.id.is_empty()) {
        block = block.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            detail.id.clone(),
        ));
    }
    match approval_preview_lines(approval) {
        Some(lines) => block.children(lines.into_iter().map(|(text, is_command)| {
            components::mono(
                theme::size::MONO_LOG + bump,
                if is_command { theme::INK } else { theme::MUTED },
                text,
            )
        })),
        None => block.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "No command preview was attached to this request.",
        )),
    }
    .into_any_element()
}

fn has_provider_request_ref(body: &v1::ApprovalBody) -> bool {
    body.provider_request_ref
        .as_deref()
        .is_some_and(|raw| !raw.is_empty())
}

fn approval_scope_label(body: &v1::ApprovalBody) -> String {
    let tool = body
        .summary
        .trim()
        .strip_prefix("Allow ")
        .and_then(|rest| rest.strip_suffix('?'))
        .map(str::trim)
        .filter(|tool| !tool.is_empty());
    match tool {
        Some(tool) => format!("Always allow {tool} in this session"),
        None => "Always allow this in this session".to_owned(),
    }
}

fn approval_card(
    req: &v1::OwnerRequest,
    source: SourceInfo,
    body: &v1::ApprovalBody,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let expanded = cx
        .try_global::<NeedsYouUiState>()
        .is_some_and(|s| s.expanded_commands.contains(&req_id));
    let kind = match body.kind.and_then(|k| v1::ApprovalKind::try_from(k).ok()) {
        Some(v1::ApprovalKind::Command) => "Command approval",
        _ => "Tool approval",
    };
    let review_id = req_id.clone();
    let mut actions = vec![
        components::ghost_button(
            SharedString::from(format!("approval-review-{req_id}")),
            if expanded {
                "Hide details"
            } else {
                "Review command"
            },
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<NeedsYouUiState>();
            if !ui.expanded_commands.remove(&review_id) {
                ui.expanded_commands.insert(review_id.clone());
            }
            cx.notify();
        }))
        .into_any_element(),
    ];
    if source.can_switch_back {
        let id = format!("approval-failback-{req_id}");
        actions.push(switch_back_button(&source.agent_id, id, CardMark::Idle, cx));
    }
    actions.push(
        components::danger_button(
            SharedString::from(format!("approval-reject-{req_id}")),
            "Reject",
        )
        .on_click(answer(&req_id, approval(v1::ApprovalDecision::Deny), cx))
        .into_any_element(),
    );
    if has_provider_request_ref(body) {
        let id = format!("approval-allow-scope-{req_id}");
        actions.push(
            components::secondary_button(
                SharedString::from(id.clone()),
                approval_scope_label(body),
            )
            .debug_selector(move || id)
            .on_click(answer(
                &req_id,
                approval(v1::ApprovalDecision::AllowScope),
                cx,
            ))
            .into_any_element(),
        );
    }
    actions.push(
        confirm_button(format!("approval-approve-{req_id}"), "Allow", mark)
            .on_click(answer(
                &req_id,
                approval(v1::ApprovalDecision::AllowOnce),
                cx,
            ))
            .into_any_element(),
    );
    RequestCard {
        source,
        source_id: format!("approval-source-{req_id}"),
        kind,
        tone: Tone::Neutral,
        blocking: req.blocking,
        mark,
        title: body.summary.clone(),
        body: expanded
            .then(|| approval_details(body, bump))
            .into_iter()
            .collect(),
        actions,
    }
}

fn failed_ci_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    source: SourceInfo,
    ci: &v1::FailedCiBody,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let (location, excerpt) = failed_ci_display(ci);
    let pr_label = if ci.pr_id == PR_92 {
        "Beacon PR #92".to_owned()
    } else if let Some(pr) = session.snapshot.prs.get(&ci.pr_id) {
        format!("{} #{}", pr.repo_id, pr.number)
    } else {
        format!("PR {}", ci.pr_id)
    };
    let mut meta = row().gap(px(8.0)).child(
        components::text(theme::size::NODE_TITLE + bump, theme::MUTED, pr_label).flex_none(),
    );
    if let Some(location) = location {
        meta = meta.child(
            components::mono(
                theme::size::MONO_LOG + bump,
                theme::MUTED,
                location.to_owned(),
            )
            .min_w_0()
            .truncate(),
        );
    }
    let excerpt = match excerpt {
        Some(text) => detail_block()
            .child(components::mono(
                theme::size::MONO_LOG + bump,
                theme::BODY,
                text.to_owned(),
            ))
            .into_any_element(),
        None => body_text("No failure excerpt was attached.", bump),
    };

    let mut actions = vec![
        components::ghost_button(
            SharedString::from(format!("ci-open-logs-{req_id}")),
            "Open logs",
        )
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.active_details = DetailsSubView::Log;
            s.set_tab(PanelTab::Details, cx);
        }))
        .into_any_element(),
    ];
    if source.can_switch_back {
        let id = format!("ci-failback-{req_id}");
        actions.push(switch_back_button(&source.agent_id, id, CardMark::Idle, cx));
    }
    actions.push(
        components::secondary_button(SharedString::from(format!("ci-defer-{req_id}")), "Defer")
            .on_click(answer(&req_id, Answer::OptionKey("defer".to_owned()), cx))
            .into_any_element(),
    );
    actions.push(
        confirm_button(format!("ci-assign-lead-{req_id}"), "Assign to lead", mark)
            .on_click(answer(
                &req_id,
                Answer::OptionKey("assign-lead".to_owned()),
                cx,
            ))
            .into_any_element(),
    );
    let check_name = ci.check_name.trim();
    RequestCard {
        source,
        source_id: format!("ci-source-{req_id}"),
        kind: "Failed check",
        tone: Tone::Danger,
        blocking: req.blocking,
        mark,
        title: if check_name.is_empty() {
            "A check failed".to_owned()
        } else {
            format!("{check_name} failed")
        },
        body: vec![meta.into_any_element(), excerpt],
        actions,
    }
}

fn grant_card(
    req: &v1::OwnerRequest,
    source: SourceInfo,
    grant: &v1::GrantBody,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let paths = if grant.path_count == 1 {
        "path"
    } else {
        "paths"
    };
    let reason = grant.reason.trim();
    RequestCard {
        source,
        source_id: format!("grant-source-{req_id}"),
        kind: "File access",
        tone: Tone::Neutral,
        blocking: req.blocking,
        mark,
        title: format!(
            "Allow access to {} {paths} in {}?",
            grant.path_count, grant.repo_id
        ),
        body: (!reason.is_empty())
            .then(|| body_text(reason.to_owned(), bump))
            .into_iter()
            .collect(),
        actions: vec![
            components::danger_button(SharedString::from(format!("grant-deny-{req_id}")), "Deny")
                .on_click(answer(&req_id, approval(v1::ApprovalDecision::Deny), cx))
                .into_any_element(),
            confirm_button(format!("grant-allow-{req_id}"), "Allow access", mark)
                .on_click(answer(
                    &req_id,
                    approval(v1::ApprovalDecision::AllowScope),
                    cx,
                ))
                .into_any_element(),
        ],
    }
}

fn escalation_card(
    req: &v1::OwnerRequest,
    source: SourceInfo,
    esc: &v1::EscalationBody,
    mark: CardMark,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let mut actions = Vec::new();
    if source.can_switch_back {
        let id = format!("esc-failback-{req_id}");
        actions.push(switch_back_button(&source.agent_id, id, CardMark::Idle, cx));
    }
    actions.push(
        confirm_button(format!("esc-ack-{req_id}"), "Acknowledge", mark)
            .on_click(answer(&req_id, Answer::OptionKey("ack".to_owned()), cx))
            .into_any_element(),
    );
    RequestCard {
        source,
        source_id: format!("esc-source-{req_id}"),
        kind: "Question",
        tone: Tone::Neutral,
        blocking: req.blocking,
        mark,
        title: esc.question.clone(),
        body: Vec::new(),
        actions,
    }
}

fn browser_origin_card(
    req: &v1::OwnerRequest,
    source: SourceInfo,
    body: &v1::BrowserOriginApprovalBody,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let view = format_browser_origin_card(body);
    let respond = |decision: v1::ApprovalDecision| {
        let id = req_id.clone();
        cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.answer_browser_origin_approval(&id, decision, cx);
        })
    };
    let actions = vec![
        components::danger_button(
            SharedString::from(format!("browser-origin-deny-{req_id}")),
            "Deny",
        )
        .on_click(respond(v1::ApprovalDecision::Deny))
        .into_any_element(),
        components::secondary_button(
            SharedString::from(format!("browser-origin-allow-scope-{req_id}")),
            "Allow for this tab",
        )
        .on_click(respond(v1::ApprovalDecision::AllowScope))
        .into_any_element(),
        confirm_button(
            format!("browser-origin-allow-once-{req_id}"),
            "Allow once",
            mark,
        )
        .on_click(respond(v1::ApprovalDecision::AllowOnce))
        .into_any_element(),
    ];

    let target = if view.target_origin.trim().is_empty() {
        "another site".to_owned()
    } else {
        view.target_origin.clone()
    };
    let origins = if view.bound_origin.is_empty() {
        target.clone()
    } else {
        format!("{} → {target}", view.bound_origin)
    };
    let mut parts = Vec::new();
    if !view.summary.trim().is_empty() {
        parts.push(body_text(view.summary.clone(), bump));
    }
    parts.push(
        detail_block()
            .id(SharedString::from(format!(
                "browser-origin-detail-{req_id}"
            )))
            .tooltip(components::text_tooltip(format!(
                "Profile {} · tab {} · frame {} · {}",
                view.profile_id, view.tab_id, view.frame_id, view.binding_id
            )))
            .child(components::mono(
                theme::size::MONO_LOG + bump,
                theme::INK,
                origins,
            ))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                format!("{} · {}", view.tool_label, view.attachment_label),
            ))
            .into_any_element(),
    );
    RequestCard {
        source,
        source_id: format!("browser-origin-source-{req_id}"),
        kind: "Browser access",
        tone: Tone::Neutral,
        blocking: req.blocking,
        mark,
        title: format!("Allow the browser to open {target}?"),
        body: parts,
        actions,
    }
}

pub(super) fn render_failback_card(
    session: &DesktopSession,
    agent_id: &str,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let route = resolve_agent_route_view(&session.snapshot, agent_id);
    let agent = session.agent(agent_id);
    let source = SourceInfo {
        agent_id: agent_id.to_owned(),
        title: agent.map_or_else(|| agent_id.to_owned(), |a| a.title.clone()),
        role_key: agent.map(|a| a.role_key.clone()).unwrap_or_default(),
        thread_title: session
            .snapshot
            .missions
            .get(&session.mission_id_for_agent(agent_id))
            .map(|m| m.title.clone())
            .filter(|t| !t.is_empty()),
        resolvable: session.resolve_agent_target(agent_id).is_some(),
        can_switch_back: true,
    };
    let button = switch_back_button(agent_id, format!("failback-btn-{agent_id}"), mark, cx);
    RequestCard {
        source,
        source_id: format!("failback-source-{agent_id}"),
        kind: "Fallback route",
        tone: Tone::Neutral,
        blocking: false,
        mark,
        title: format!("Running on fallback route ({})", route.display_full),
        body: vec![body_text(
            "The primary route is available again. Switch back when ready.",
            bump,
        )],
        actions: vec![button],
    }
    .render(bump, cx)
}

#[cfg(test)]
#[path = "permission_card_tests.rs"]
mod tests;
