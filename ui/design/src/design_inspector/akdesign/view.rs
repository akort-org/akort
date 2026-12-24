//! Preview rendering for a standalone design file: header, stage, findings and layers.

use gpui::{
    AnyElement, ClickEvent, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
};

use super::super::sections::{Inspected, render_inspector_pane};
use super::super::state::{cached_canvas_layers, cached_tree_layers};
use super::super::{
    active_artboard_id, canvas, col, quiet, render_canvas_bar, render_split, render_status_line,
    row, section_card_with,
};
use super::*;
use akort_ui_kit::components::{
    self, Tone, count_pill, empty_state, mono, state_pill, text, title,
};
use akort_ui_kit::theme::{self, radius, size};

const MAX_DIAG: usize = 50;

fn count(n: u32, noun: &str) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("{n} {noun}{plural}")
}

fn status(state: &AkDesignPreviewState) -> (String, Tone) {
    match state {
        AkDesignPreviewState::Idle | AkDesignPreviewState::Loading { .. } => {
            ("Rendering".into(), Tone::Info)
        }
        AkDesignPreviewState::Unavailable { .. } => ("Unavailable".into(), Tone::Warn),
        AkDesignPreviewState::Error { .. } => ("Failed".into(), Tone::Danger),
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
    let has_reviews =
        !session.snapshot.design_gates.is_empty() || !session.snapshot.design_artifacts.is_empty();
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
            row(12.0)
                .child(left)
                .child(row(4.0).flex_none().child(close).child(refresh)),
        )
        .children(render_status_line(bump, cx))
        .into_any_element()
}

fn finding_row(item: &v1::DesignDiagnosticItem, bump: f32) -> AnyElement {
    let (label, tone) = match item.severity.trim().to_ascii_lowercase().as_str() {
        "error" | "err" => ("Error", Tone::Danger),
        "warning" | "warn" => ("Warning", Tone::Warn),
        _ => ("Note", Tone::Neutral),
    };
    let headline = if item.message.trim().is_empty() {
        "This check gave no explanation".to_owned()
    } else {
        item.message.clone()
    };
    let mut origin = item.rule.clone();
    if !item.node_id.is_empty() {
        if !origin.is_empty() {
            origin.push_str(" · ");
        }
        origin.push_str(&format!("#{}", item.node_id));
    }
    col(6.0)
        .py(px(10.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(text(size::NODE_TITLE + bump, theme::INK, headline).line_height(px(18.0 + bump)))
        .child(
            row(8.0)
                .child(state_pill(label, tone.fg(), tone.fill()))
                .when(!origin.is_empty(), |el| {
                    el.child(mono(size::MONO_COUNTER + bump, theme::TERTIARY, origin).truncate())
                }),
        )
        .into_any_element()
}

fn render_findings(resp: &RenderDesignPreviewResponse, bump: f32) -> AnyElement {
    let total = resp.diagnostics.len();
    let badge = (total > 0).then(|| count_pill(total, Tone::Neutral).into_any_element());
    let card = section_card_with("Findings", badge, bump)
        .debug_selector(|| "akdesign-diagnostics-card".into());
    if total == 0 {
        let message = if resp.check_passed {
            "Every design check passed."
        } else {
            "The checks failed without listing a reason."
        };
        return card.child(quiet(message, bump)).into_any_element();
    }
    let rows = resp
        .diagnostics
        .iter()
        .take(MAX_DIAG)
        .map(|item| finding_row(item, bump));
    card.gap(px(4.0))
        .pb(px(4.0))
        .children(rows)
        .when(total > MAX_DIAG, |card| {
            let more = format!("{} more not shown", total - MAX_DIAG);
            card.child(quiet(more, bump).pb(px(8.0)))
        })
        .into_any_element()
}

fn render_stage(
    resp: &RenderDesignPreviewResponse,
    image: Option<&Arc<RenderImage>>,
    image_error: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let dims = if resp.width > 0 && resp.height > 0 {
        Some((resp.width, resp.height))
    } else {
        image.map(|image| {
            let size = image.size(0);
            (size.width.0.max(1) as u32, size.height.0.max(1) as u32)
        })
    };
    let mut stage = col(0.0)
        .size_full()
        .child(render_canvas_bar(None, bump, cx));
    if let Some(error) = image_error {
        stage = stage.child(
            row(8.0)
                .flex_none()
                .m(px(12.0))
                .p(px(12.0))
                .rounded(px(radius::INPUT))
                .bg(theme::STATUS_RED)
                .child(components::icon("circle-x", 14.0, theme::DANGER))
                .child(
                    text(
                        size::CHROME + bump,
                        theme::DANGER,
                        format!("The preview image could not be shown: {error}"),
                    )
                    .flex_1()
                    .min_w_0(),
                ),
        );
    }
    let stage = match (image, dims) {
        (Some(image), Some((w, h))) => stage.child(canvas::render_image_canvas(
            "akdesign-artboard-img",
            Arc::clone(image),
            w,
            h,
            bump,
            cx,
        )),
        _ => stage.child(empty_state(
            "drafting-compass",
            "No preview image",
            "This design rendered without a picture. Its findings are on the right.",
        )),
    };
    stage.into_any_element()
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
    let state = cx
        .default_global::<DesignInspectorUiState>()
        .akdesign_state
        .clone();
    let header = render_header(session, &state, bump, cx);
    let center = match &state {
        AkDesignPreviewState::Idle | AkDesignPreviewState::Loading { .. } => {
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
            response,
            parsed_doc,
            image,
            image_error,
            ..
        } => {
            let stage = render_stage(response, image.as_ref(), image_error.as_deref(), bump, cx);
            let findings = render_findings(response, bump);
            let right = render_right(session, parsed_doc.as_ref(), findings, bump, cx);
            return render_split(header, stage, Some(right));
        }
    };
    render_split(header, center, None)
}

fn render_right(
    session: &DesktopSession,
    doc: Option<&Arc<DesignDocument>>,
    findings: AnyElement,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let selected = cx
        .default_global::<DesignInspectorUiState>()
        .selected_artboard_id
        .clone();
    let Some((doc, artboard_id)) =
        doc.and_then(|doc| Some((doc, active_artboard_id(doc, selected.as_deref())?)))
    else {
        return render_inspector_pane(session, None, Some(findings), bump, cx);
    };
    let tree = cached_tree_layers(doc, &artboard_id, cx);
    let canvas = cached_canvas_layers(doc, &artboard_id, cx);
    let inspected = Inspected {
        doc,
        artifact: None,
        key: None,
        artboard_id: &artboard_id,
        tree: &tree,
        canvas: &canvas,
    };
    render_inspector_pane(session, Some(inspected), Some(findings), bump, cx)
}
