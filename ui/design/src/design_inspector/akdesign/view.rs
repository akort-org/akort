//! Preview rendering for a standalone design file: header, stage, findings and layers.

use gpui::{
    AnyElement, ClickEvent, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use super::super::attach::{render_preview_actions, render_step_picker};
use super::super::findings::{Finding, of_design, render_findings, sorted};
use super::super::sections::render_inspector_pane;
use super::super::selection::active_artboard;
use super::super::steps::steps;
use super::super::viewer::{Viewed, render_no_artboards, render_problem, render_stage, show};
use super::super::{col, render_split, render_status_line, row};
use super::*;
use akort_ui_kit::components::{self, Tone, empty_state, mono, state_pill, title};
use akort_ui_kit::theme::{self, size};

fn count(n: u32, noun: &str) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("{n} {noun}{plural}")
}

fn status(state: &AkDesignPreviewState) -> (String, Tone) {
    match state {
        AkDesignPreviewState::Idle
        | AkDesignPreviewState::Released { .. }
        | AkDesignPreviewState::Loading { .. } => ("Rendering".into(), Tone::Info),
        AkDesignPreviewState::Unavailable { .. } => ("Unavailable".into(), Tone::Warn),
        AkDesignPreviewState::Error { .. } => ("Failed".into(), Tone::Danger),
        AkDesignPreviewState::Ready {
            design: Err(problem),
            ..
        } => {
            if problem.is_unsupported() {
                ("Unavailable".into(), Tone::Warn)
            } else {
                ("Failed".into(), Tone::Danger)
            }
        }
        AkDesignPreviewState::Ready { response: r, .. } => {
            if r.error_count > 0 {
                (count(r.error_count, "error"), Tone::Danger)
            } else if r.warning_count > 0 {
                (count(r.warning_count, "warning"), Tone::Warn)
            } else if r.check_passed {
                ("Checks passed".into(), Tone::Positive)
            } else {
                ("Checks failed".into(), Tone::Danger)
            }
        }
    }
}

fn render_header(
    session: &DesktopSession,
    state: &AkDesignPreviewState,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let source = state.source();
    let name = match state {
        AkDesignPreviewState::Ready { response, .. } if !response.title.trim().is_empty() => {
            response.title.clone()
        }
        _ => source.map_or_else(|| "Design".into(), AkDesignSource::display_title),
    };
    let kind = source.map_or(".akdesign", AkDesignSource::pill_label);
    let steps = steps(&session.snapshot, &session.active_mission_id);
    let has_reviews = !steps.is_empty();
    let close_label = if has_reviews {
        "Back to reviews"
    } else {
        "Close design"
    };
    let (label, tone) = status(state);
    let refresh = components::icon_button("akdesign-refresh", "rotate-cw", false)
        .debug_selector(|| "akdesign-refresh".to_owned())
        .tooltip(components::text_tooltip("Render again"))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| refresh_akdesign_source(s, cx)));
    let close = components::ghost_button("akdesign-close", close_label)
        .debug_selector(|| "akdesign-close".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| close_akdesign_source(cx)));
    let attach = render_preview_actions(session, state, cx);
    let left = row(8.0)
        .flex_1()
        .child(title(size::NODE_TITLE + bump, name).truncate())
        .child(
            mono(size::MONO_COUNTER + bump, theme::TERTIARY, kind)
                .flex_none()
                .debug_selector(move || format!("akdesign-pill-{kind}")),
        )
        .child(state_pill(label, tone.fg(), tone.fill()));
    col(8.0)
        .debug_selector(|| "akdesign-header".into())
        .flex_none()
        .px(px(16.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            row(12.0).child(left).child(
                row(4.0)
                    .flex_none()
                    .child(close)
                    .child(refresh)
                    .children(attach),
            ),
        )
        .children(render_step_picker(&steps, bump, cx))
        .children(render_status_line(bump, cx))
        .into_any_element()
}

fn render_preview_findings(
    resp: &RenderDesignPreviewResponse,
    design: Option<&Arc<LoadedDesign>>,
    bump: f32,
    cx: &App,
) -> AnyElement {
    let reported = resp.diagnostics.iter().map(Finding::from);
    let engine = design.into_iter().flat_map(|design| of_design(design, cx));
    let findings = sorted(reported.chain(engine));
    let remark = if !resp.unavailable_reason.is_empty() {
        let reason = &resp.unavailable_reason;
        Some(format!("The host could not draw this design: {reason}"))
    } else if !findings.is_empty() {
        None
    } else if resp.check_passed {
        Some("Every design check passed.".to_owned())
    } else {
        Some("The checks failed without listing a reason.".to_owned())
    };
    let remarks = remark.into_iter().collect();
    render_findings("akdesign-diagnostics-card", &findings, remarks, None, bump)
}

fn render_message(
    selector: &'static str,
    icon: &'static str,
    heading: &'static str,
    body: String,
    retry: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut message = empty_state(icon, heading, body).debug_selector(move || selector.to_owned());
    if retry {
        let button = components::secondary_button("akdesign-retry", "Try again")
            .debug_selector(|| "akdesign-retry".to_owned())
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| refresh_akdesign_source(s, cx)));
        message = message.child(div().pt(px(8.0)).child(button));
    }
    message.into_any_element()
}

pub fn render_akdesign_inspector(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if matches!(ui.akdesign_state, AkDesignPreviewState::Released { .. }) {
        refresh_akdesign_source(session, cx);
    }
    let state = cx
        .default_global::<DesignInspectorUiState>()
        .akdesign_state
        .clone();
    let header = render_header(session, &state, bump, cx);
    let center = match &state {
        AkDesignPreviewState::Idle
        | AkDesignPreviewState::Released { .. }
        | AkDesignPreviewState::Loading { .. } => {
            let name = state
                .source()
                .map_or_else(|| "the design".into(), AkDesignSource::display_title);
            render_message(
                "akdesign-loading-card",
                "drafting-compass",
                "Rendering the preview",
                name,
                false,
                cx,
            )
        }
        AkDesignPreviewState::Unavailable { reason, .. } => render_message(
            "akdesign-unavailable-card",
            "triangle",
            "No preview for this design",
            reason.clone(),
            true,
            cx,
        ),
        AkDesignPreviewState::Error { message, .. } => render_message(
            "akdesign-error-card",
            "circle-x",
            "The preview failed",
            message.clone(),
            true,
            cx,
        ),
        AkDesignPreviewState::Ready {
            response, design, ..
        } => {
            let selected = cx
                .default_global::<DesignInspectorUiState>()
                .selected_artboard_id
                .clone();
            let loaded = design.as_ref().ok();
            let viewed = loaded.and_then(|design| {
                Some(Viewed {
                    design,
                    artboard: active_artboard(design, selected.as_deref())?,
                    artifact: None,
                })
            });
            let center = match (design, viewed) {
                (Ok(_), Some(viewed)) => {
                    show(session, viewed, cx);
                    render_stage("akdesign-artboard-img", viewed, bump, cx).into_any_element()
                }
                (Ok(_), None) => render_no_artboards(),
                (Err(problem), _) => render_problem(
                    "akdesign-error-card",
                    "akdesign-retry",
                    problem,
                    |session, cx| refresh_akdesign_source(session, cx),
                    cx,
                ),
            };
            let findings = render_preview_findings(response, loaded, bump, cx);
            let right = render_inspector_pane(findings, viewed, bump, cx);
            return render_split(header, center, Some(right));
        }
    };
    render_split(header, center, None)
}
