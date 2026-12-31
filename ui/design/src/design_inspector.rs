//! Design inspector: a design's review state, its canvas, and what is on it.

use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder as _, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::design_gates;
use akort_ui_session::session::DesktopSession;
use scene::ArtifactSource;

mod actions;
pub mod akdesign;
mod attach;
mod block;
pub mod decision;
mod design_files;
mod digests;
pub mod fetch;
mod findings;
mod gate;
mod layers;
pub mod loader;
#[doc(hidden)]
pub mod open;
pub mod picture_canvas;
mod pin;
mod presence;
mod receipt;
pub mod review;
pub mod scene;
mod sections;
mod selection;
pub mod state;
pub mod steer;
mod steps;
#[cfg(test)]
mod test_support;
mod thread_designs;
mod tokens;
mod viewer;

pub use akdesign::{
    AkDesignPreviewState, AkDesignSource, close_akdesign_source, open_akdesign_source,
    refresh_akdesign_source,
};

pub use attach::refusal as attach_refusal;
pub use decision::{
    GateDecision, PendingDecision, trigger_approve, trigger_attach, trigger_revise,
    trigger_revoke_waiver, trigger_waive,
};
pub use design_files::{
    attached_design, attachment_design_kind, infer_inline_design_title, suffix_of,
};
pub use digests::{latest_digest, publish_digest};
pub use fetch::{DesignProblem, ProblemKind};
pub use pin::trigger_pin_note;
pub use review::{
    DisplayedDesign, approve_block, confirm_feedback, feedback_block, pin_block, review_block,
    review_newer_design, sync_displayed_design,
};
pub use selection::{select_artboard, toggle_layer_collapse};
pub use state::{
    ArtifactCacheKey, ArtifactFetchState, DesignInspectorUiState, GateFeedbackMode, PendingPin,
    active_design_artifact, canonical_expected_sha256, ensure_artifact_loaded, reset_ui_state,
    resolve_inspector_node_id, retry_artifact_fetch, select_node, sync_selected_node,
};

const PIN_INPUT_KEY: &str = "design-inspector-pin-note";
const GATE_INPUT_KEY: &str = "design-inspector-gate-reason";
const RIGHT_PANE_W: f32 = 296.0;
const RIGHT_PANE_MIN_W: f32 = 236.0;
const CENTER_MIN_W: f32 = 300.0;

/// Fills `layout.panel` (36px toolbar + Design Inspector body).
pub fn render_design_inspector(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .h(px(akort_ui_kit::layout::PANEL_TOOLBAR_H))
                .px(px(14.0))
                .gap(px(8.0))
                .border_b_1()
                .border_color(theme::HAIRLINE)
                .child(components::icon("drafting-compass", 14.0, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Design Inspector")
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(render_design_inspector_body(session, bump, cx))
        .into_any_element()
}

fn ensure_design_input(
    key: &str,
    placeholder: &str,
    is_pin: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Entity<TextInput> {
    let input = text_input::input_for(key, TextInputConfig::single_line(placeholder), cx);
    let already = cx.try_global::<DesignInspectorUiState>().is_some_and(|ui| {
        if is_pin {
            ui.pin_input_sub.is_some()
        } else {
            ui.gate_input_sub.is_some()
        }
    });
    if !already {
        let sub = cx.subscribe(&input, |_, _, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                cx.notify();
            }
        });
        let ui = cx.default_global::<DesignInspectorUiState>();
        if is_pin {
            ui.pin_input_sub = Some(sub);
        } else {
            ui.gate_input_sub = Some(sub);
        }
    }
    input
}

fn row(gap: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(gap))
}

fn col(gap: f32) -> gpui::Div {
    div().flex().flex_col().min_w_0().gap(px(gap))
}

fn quiet(message: impl Into<SharedString>, bump: f32) -> gpui::Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, message)
}

fn section_card(label: &'static str, bump: f32) -> gpui::Div {
    section_card_with(label, None, bump)
}

/// A right-column section: a card with its name and an optional trailing action.
fn section_card_with(label: &'static str, action: Option<AnyElement>, bump: f32) -> gpui::Div {
    components::card()
        .flex_none()
        .gap(px(8.0))
        .p(px(14.0))
        .child(
            row(8.0)
                .justify_between()
                .min_h(px(24.0))
                .child(components::title(theme::size::NODE_TITLE + bump, label))
                .children(action),
        )
}

/// At most two decimals, because the engine computes in `f32`.
fn format_number(v: f64) -> String {
    let v = (v * 100.0).round() / 100.0;
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

/// The result of the last action in the inspector.
fn render_status_line(bump: f32, cx: &mut Context<DesktopSession>) -> Option<gpui::Div> {
    let status = cx
        .default_global::<DesignInspectorUiState>()
        .last_status
        .clone()?;
    Some(
        row(6.0)
            .child(components::icon("info", 12.0, theme::MUTED))
            .child(quiet(status, bump).truncate()),
    )
}

/// The design under review, once it is loaded.
fn viewed_design<'a>(
    shown: Option<&'a DisplayedDesign>,
    fetch_state: &'a ArtifactFetchState,
    selected_artboard: Option<&str>,
) -> Option<viewer::Viewed<'a>> {
    let shown = shown.filter(|shown| is_native(&shown.artifact))?;
    let design = fetch_state.design()?;
    Some(viewer::Viewed {
        design,
        artboard: selection::active_artboard(design, selected_artboard)?,
        artifact: Some(&shown.key),
    })
}

fn render_center_pane(
    session: &DesktopSession,
    shown: Option<&DisplayedDesign>,
    fetch_state: &ArtifactFetchState,
    viewed: Option<viewer::Viewed<'_>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let empty = |title: &'static str, body: String| {
        components::empty_state("drafting-compass", title, body).into_any_element()
    };
    let Some(DisplayedDesign { key, artifact }) = shown else {
        return empty(
            "No design attached",
            "Attach one above, or wait until an agent does.".to_owned(),
        );
    };
    match ArtifactSource::of(artifact) {
        Some(ArtifactSource::Native { .. }) => {}
        Some(source @ ArtifactSource::LinkedFigma { reference }) => {
            let card = sections::render_linked_figma_card(source, reference, bump, cx);
            return col(0.0)
                .size_full()
                .items_center()
                .justify_center()
                .p(px(24.0))
                .child(div().w_full().max_w(px(420.0)).child(card))
                .into_any_element();
        }
        None => {
            return empty(
                "No design file",
                "This version names neither a file nor a link.".to_owned(),
            );
        }
    }
    if let Some(viewed) = viewed {
        return viewer::render_stage("design-inspector-canvas", viewed, bump, cx)
            .children(pin::render_pin_composer(session, bump, cx))
            .into_any_element();
    }
    match fetch_state {
        ArtifactFetchState::Loaded { .. } => viewer::render_no_artboards(),
        ArtifactFetchState::Error { problem, .. } => {
            let node_id = key.node_id.clone();
            viewer::render_problem(
                "design-problem",
                "design-open-retry",
                problem,
                move |session, cx| retry_artifact_fetch(session, &node_id, cx),
                cx,
            )
        }
        ArtifactFetchState::Loading { .. } | ArtifactFetchState::Idle => empty(
            "Opening the design",
            format!("Fetching version {}.", artifact.revision),
        ),
    }
}

/// Whether the design is a file that Akort can draw, not a linked Figma file.
fn is_native(artifact: &v1::DesignArtifact) -> bool {
    matches!(
        ArtifactSource::of(artifact),
        Some(ArtifactSource::Native { .. })
    )
}

/// Renders the inspector body mounted by Details; its designs are let go once it leaves the screen.
pub fn render_design_inspector_body(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    col(0.0)
        .relative()
        .flex_1()
        .min_h_0()
        .size_full()
        .child(render_body(session, bump, cx))
        .child(presence::render_presence(cx.weak_entity()))
        .into_any_element()
}

/// The gate header and panes, a preview, or what there is to say instead.
fn render_body(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    state::sync_mission(session, cx);
    let mission_id = &session.active_mission_id;
    let list = design_gates::watch(session, mission_id, cx);
    let steps = steps::steps(&session.snapshot, mission_id);
    let thread = thread_designs::of_open_thread(session, cx);
    let preview = cx
        .default_global::<DesignInspectorUiState>()
        .akdesign_source()
        .cloned();
    let selected = if preview.is_none() {
        sync_selected_node(session, cx)
    } else {
        None
    };
    let current = match (&preview, &selected) {
        (Some(source), _) => steps::Current::Preview(source),
        (None, Some(node_id)) => steps::Current::Step(node_id),
        (None, None) => steps::Current::Nothing,
    };
    let has_designs = !thread.designs.is_empty();
    let body = match current {
        steps::Current::Preview(_) => akdesign::render_akdesign_inspector(session, bump, cx),
        steps::Current::Step(node_id) => render_review(session, node_id, &thread, bump, cx),
        steps::Current::Nothing => steps::render_nothing_open(&list, has_designs, cx),
    };
    // An empty pane says by itself what is wrong with the list.
    let is_empty = matches!(current, steps::Current::Nothing) && !has_designs;
    if is_empty {
        return body;
    }
    let switcher = steps::render_switcher(&list, &steps, &thread, current, bump, cx);
    with_switcher(switcher, body)
}

fn with_switcher(switcher: Option<AnyElement>, body: AnyElement) -> AnyElement {
    col(0.0)
        .size_full()
        .children(switcher)
        .child(div().flex().flex_col().flex_1().min_h_0().child(body))
        .into_any_element()
}

/// The gate header and the panes of one step.
fn render_review(
    session: &DesktopSession,
    node_id: &str,
    thread: &thread_designs::Listed,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let shown = sync_displayed_design(session, node_id, cx);
    if let Some(shown) = shown.as_ref().filter(|shown| is_native(&shown.artifact)) {
        ensure_artifact_loaded(session, node_id, &shown.artifact, cx);
    }
    let ui = cx.default_global::<DesignInspectorUiState>();
    let (fetch_state, selected) = (ui.fetch_state.clone(), ui.selected_artboard_id.clone());
    let report = ui.document_report.clone();
    let viewed = viewed_design(shown.as_ref(), &fetch_state, selected.as_deref());
    if let Some(viewed) = viewed {
        viewer::show(session, viewed, cx);
    }
    let header = gate::render_gate_header(session, node_id, shown.as_ref(), thread, bump, cx);
    let center = render_center_pane(session, shown.as_ref(), &fetch_state, viewed, bump, cx);
    let is_shown_native = shown
        .as_ref()
        .is_some_and(|shown| is_native(&shown.artifact));
    let design = fetch_state.design().filter(|_| is_shown_native);
    let right = design.map(|design| {
        let findings = findings::render_review_findings(node_id, design, report.as_ref(), bump, cx);
        sections::render_inspector_pane(findings, viewed, bump, cx)
    });
    render_split(header, center, right)
}

fn render_split(header: AnyElement, center: AnyElement, right: Option<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(CENTER_MIN_W))
                        .h_full()
                        .child(center),
                )
                .children(right),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource;

    use super::*;

    #[test]
    fn design_inspector_icons_exist_in_assets() {
        let assets = akort_ui_kit::assets::AkortAssets;
        for name in [
            "drafting-compass",
            "pin",
            "check",
            "rotate-cw",
            "rotate-ccw",
            "chevron-down",
            "chevron-right",
            "box",
            "square",
            "file-text",
            "film",
            "triangle",
            "clipboard-check",
            "external-link",
            "circle-check",
            "circle-x",
            "info",
            "layers",
            "x",
            "clock",
            "triangle-alert",
        ] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing design inspector icon: {path}"
            );
        }
    }

    #[test]
    fn numbers_hide_the_noise_of_single_precision() {
        assert_eq!(format_number(f64::from(33.3_f32)), "33.3");
        assert_eq!(format_number(100.25), "100.25");
        assert_eq!(format_number(-0.001), "0");
    }

    #[test]
    fn design_inspector_source_has_no_animations() {
        let with_animation = format!(".with_{}(", "animation");
        let animation_new = format!("{}::new(", "Animation");
        let request_frame = format!("request_{}_frame", "animation");
        let running = format!("{}_icon(", "running");
        for source in [
            include_str!("design_inspector.rs"),
            include_str!("design_inspector/actions.rs"),
            include_str!("design_inspector/akdesign.rs"),
            include_str!("design_inspector/akdesign/view.rs"),
            include_str!("design_inspector/attach.rs"),
            include_str!("design_inspector/block.rs"),
            include_str!("design_inspector/decision.rs"),
            include_str!("design_inspector/findings.rs"),
            include_str!("design_inspector/gate.rs"),
            include_str!("design_inspector/layers.rs"),
            include_str!("design_inspector/open.rs"),
            include_str!("design_inspector/pin.rs"),
            include_str!("design_inspector/receipt.rs"),
            include_str!("design_inspector/review.rs"),
            include_str!("design_inspector/sections.rs"),
            include_str!("design_inspector/state.rs"),
            include_str!("design_inspector/steps.rs"),
            include_str!("design_inspector/tokens.rs"),
            include_str!("design_inspector/viewer.rs"),
        ] {
            assert!(!source.contains(&with_animation), "animation found");
            assert!(!source.contains(&animation_new), "animation found");
            assert!(!source.contains(&request_frame), "animation found");
            assert!(!source.contains(&running), "animation found");
        }
    }
}
