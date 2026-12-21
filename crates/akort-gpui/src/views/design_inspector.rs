//! Design inspector: a node's DesignGate, its artifact revisions, layer tree, preview and owner decisions.

use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, FontWeight, InteractiveElement,
    IntoElement, ListAlignment, ListOffset, ListState, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, list, prelude::FluentBuilder as _, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::DesktopSession;
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, AgentState};
use crate::v1;

pub mod akdesign;
pub mod canvas;
pub mod model;
pub mod redline;
pub mod state;
pub mod steer;
pub mod tokens;

pub use akdesign::{
    AkDesignPreviewState, AkDesignSource, close_akdesign_source, open_akdesign_source,
    refresh_akdesign_source,
};

pub use model::{
    Bounds, DesignDocument, ExternalFigMeta, FigRef, FlatLayerList, FlatLayerRow, LaidOutLayer,
    LayerKind, MAX_INSPECTOR_ARTBOARDS, MAX_INSPECTOR_ARTIFACT_BYTES, MAX_INSPECTOR_DEPTH,
    MAX_INSPECTOR_LAYERS, SCHEMA_VERSION, Stack, Tokens,
};
pub use state::{
    ArtifactCacheKey, ArtifactFetchState, DesignInspectorUiState, GateFeedbackMode, PendingPin,
    active_design_artifact, cached_canvas_layers, cached_tree_layers, canonical_expected_sha256,
    ensure_artifact_loaded, reset_ui_state, resolve_inspector_node_id, retry_artifact_fetch,
    select_node, sync_selected_node, toggle_layer_collapse, trigger_approve, trigger_revise,
    trigger_revoke_waiver, trigger_waive,
};

const PIN_INPUT_KEY: &str = "design-inspector-pin-note";
const GATE_INPUT_KEY: &str = "design-inspector-gate-reason";
const LEFT_PANE_W: f32 = 248.0;
const RIGHT_PANE_W: f32 = 264.0;
const LAYER_ROW_H: f32 = 24.0;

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
                .h(px(crate::layout::PANEL_TOOLBAR_H))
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

fn sync_layer_list_state(ui: &mut DesignInspectorUiState, key: String, count: usize) -> ListState {
    if ui.layer_list_state.is_none() {
        ui.layer_list_state = Some(ListState::new(
            count,
            ListAlignment::Top,
            px(LAYER_ROW_H * 8.0),
        ));
        ui.layer_list_key = key;
        ui.layer_list_count = count;
        return ui.layer_list_state.clone().expect("layer list state");
    }
    let state = ui.layer_list_state.clone().expect("layer list state");
    if ui.layer_list_key != key {
        state.reset(count);
        ui.layer_list_key = key;
        ui.layer_list_count = count;
    } else if ui.layer_list_count != count {
        let top = state.logical_scroll_top();
        state.splice(0..ui.layer_list_count, count);
        if count > 0 {
            state.scroll_to(ListOffset {
                item_ix: top.item_ix.min(count - 1),
                offset_in_item: top.offset_in_item,
            });
        }
        ui.layer_list_count = count;
    }
    state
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

fn gate_state_of(session: &DesktopSession, node_id: &str) -> Option<v1::DesignGateState> {
    session
        .design_gate(node_id)
        .and_then(|gate| gate.state)
        .and_then(|raw| v1::DesignGateState::try_from(raw).ok())
}

fn gate_state_label(state: Option<v1::DesignGateState>) -> &'static str {
    match state {
        Some(v1::DesignGateState::Approved) => "Approved",
        Some(v1::DesignGateState::Revise) => "Revise",
        Some(v1::DesignGateState::Waived) => "Waived",
        Some(v1::DesignGateState::Pending) | None => "Pending",
    }
}

fn gate_state_colors(state: Option<v1::DesignGateState>) -> (theme::Token, theme::Token) {
    match state {
        Some(v1::DesignGateState::Approved) => {
            (theme::STATUS_POSITIVE, AgentState::Running.color())
        }
        Some(v1::DesignGateState::Revise) => (theme::STATUS_WARN, AgentState::NeedsYou.color()),
        Some(v1::DesignGateState::Waived) => (theme::STATUS_PURPLE, theme::ACCENT),
        Some(v1::DesignGateState::Pending) | None => {
            (theme::STATUS_BLUE, AgentState::Waiting.color())
        }
    }
}

fn gate_badge(state: Option<v1::DesignGateState>, bump: f32) -> gpui::Div {
    let (fill, text) = gate_state_colors(state);
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(5.0))
        .bg(fill)
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
        .text_color(text)
        .font_weight(FontWeight::MEDIUM)
        .child(gate_state_label(state))
}

fn mono_small(text: impl Into<SharedString>, color: theme::Token, bump: f32) -> gpui::Div {
    components::mono(theme::size::MONO_COUNTER + bump, color, text)
}

fn section_card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
}

fn select_layer_row(
    weak: &gpui::WeakEntity<DesktopSession>,
    layer_id: String,
    pin: PendingPin,
    cx: &mut App,
) {
    let _ = weak.update(cx, |_, cx| {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.selected_layer_id = Some(layer_id.clone());
        if ui.pin_mode {
            ui.pending_pin = Some(pin.clone());
        }
        ui.last_status = None;
        cx.notify();
    });
}

fn layer_kind_icon(kind: LayerKind) -> &'static str {
    match kind {
        LayerKind::Artboard => "drafting-compass",
        LayerKind::Frame => "box",
        LayerKind::Rect => "square",
        LayerKind::Text => "file-text",
        LayerKind::Image => "film",
    }
}

fn render_gate_header(
    session: &DesktopSession,
    node_id: &str,
    artifact: Option<&v1::DesignArtifact>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let gate_state = gate_state_of(session, node_id);
    let is_waived = gate_state == Some(v1::DesignGateState::Waived);
    let node_chips: Vec<(String, String)> = {
        let mut seen = std::collections::BTreeSet::new();
        let mut nodes = Vec::new();
        for id in session.snapshot.design_gates.keys() {
            if seen.insert(id.clone()) {
                let title = session
                    .snapshot
                    .plan_nodes
                    .get(id)
                    .and_then(|n| n.title.clone())
                    .unwrap_or_else(|| id.clone());
                nodes.push((id.clone(), title));
            }
        }
        for artifact in session.snapshot.design_artifacts.values() {
            if !artifact.node_id.is_empty() && seen.insert(artifact.node_id.clone()) {
                let title = session
                    .snapshot
                    .plan_nodes
                    .get(&artifact.node_id)
                    .and_then(|n| n.title.clone())
                    .unwrap_or_else(|| artifact.node_id.clone());
                nodes.push((artifact.node_id.clone(), title));
            }
        }
        nodes.truncate(8);
        nodes
    };

    let (revision, digest) = match artifact {
        Some(a) => (
            format!("rev {}", a.revision),
            canonical_expected_sha256(&a.content_digest).to_owned(),
        ),
        None => ("rev —".to_owned(), "no artifact".to_owned()),
    };
    let digest_short = if digest.len() > 16 {
        format!("{}…", &digest[..16])
    } else {
        digest
    };

    let chips = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .children(node_chips.into_iter().map(|(id, title)| {
            let active = id == node_id;
            let click_id = id.clone();
            components::pill_chip(title, active)
                .id(SharedString::from(format!("design-node-{id}")))
                .h(px(22.0))
                .cursor_pointer()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    select_node(Some(click_id.clone()), cx);
                }))
        }));

    let approve_click_id = node_id.to_owned();
    let refresh_click_id = node_id.to_owned();

    let mut actions = div().flex().flex_row().items_center().gap(px(6.0));
    actions = actions.child(
        components::secondary_button("design-refresh", "Refresh")
            .debug_selector(|| "design-refresh".to_owned())
            .h(px(26.0))
            .gap(px(4.0))
            .child(components::icon("rotate-cw", 12.0, theme::MUTED))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.refresh_design_gate(&refresh_click_id, cx);
                retry_artifact_fetch(s, &refresh_click_id, cx);
            })),
    );
    let approve_enabled = !is_waived && artifact.is_some() && gate_state != vr_approved();
    if approve_enabled {
        actions = actions.child(
            components::primary_button("design-approve", "Approve")
                .debug_selector(|| "design-approve".to_owned())
                .h(px(26.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    match trigger_approve(s, &approve_click_id, cx) {
                        Ok(()) => {
                            cx.default_global::<DesignInspectorUiState>().last_status =
                                Some("Approved design gate".to_owned());
                        }
                        Err(message) => {
                            cx.default_global::<DesignInspectorUiState>().last_status =
                                Some(message.to_owned());
                        }
                    }
                    cx.notify();
                })),
        );
    } else {
        actions = actions.child(
            components::disabled_cta(
                "design-approve",
                "Approve",
                if is_waived {
                    "Revoke the waiver to approve"
                } else if gate_state == vr_approved() {
                    "Design gate already approved"
                } else {
                    "Attach a design artifact first"
                },
            )
            .debug_selector(|| "design-approve".to_owned())
            .h(px(26.0)),
        );
    }
    if !is_waived {
        actions = actions.child(
            components::secondary_button("design-revise", "Revise")
                .debug_selector(|| "design-revise".to_owned())
                .h(px(26.0))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DesignInspectorUiState>();
                    ui.feedback_mode = Some(GateFeedbackMode::Revise);
                    ui.last_status = None;
                    cx.notify();
                })),
        );
        actions = actions.child(
            components::secondary_button("design-waive", "Waive")
                .debug_selector(|| "design-waive".to_owned())
                .h(px(26.0))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DesignInspectorUiState>();
                    ui.feedback_mode = Some(GateFeedbackMode::Waive);
                    ui.last_status = None;
                    cx.notify();
                })),
        );
    }
    if is_waived {
        actions = actions.child(
            components::secondary_button("design-revoke-waiver", "Revoke waiver")
                .debug_selector(|| "design-revoke-waiver".to_owned())
                .h(px(26.0))
                .gap(px(4.0))
                .child(components::icon("rotate-ccw", 12.0, theme::MUTED))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DesignInspectorUiState>();
                    ui.feedback_mode = Some(GateFeedbackMode::RevokeWaiver);
                    ui.last_status = None;
                    cx.notify();
                })),
        );
    }

    let feedback_bar = {
        let (mode, mode_changed) = {
            let ui = cx.default_global::<DesignInspectorUiState>();
            let mode = ui.feedback_mode;
            let changed = ui.last_feedback_mode != mode;
            ui.last_feedback_mode = mode;
            (mode, changed)
        };
        match mode {
            None => None,
            Some(mode) => {
                let (placeholder, action_label) = match mode {
                    GateFeedbackMode::Revise => ("Revise feedback…", "Submit revise"),
                    GateFeedbackMode::Waive => ("Waiver reason…", "Submit waiver"),
                    GateFeedbackMode::RevokeWaiver => ("Revocation reason…", "Revoke waiver"),
                };
                let input = ensure_design_input(GATE_INPUT_KEY, placeholder, false, cx);
                if mode_changed {
                    input.update(cx, |input, cx| {
                        input.set_config(TextInputConfig::single_line(placeholder), cx);
                    });
                }
                let submit_node = node_id.to_owned();
                let submit_input = input.clone();
                Some(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::INPUT_EDGE)
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::MUTED,
                            match mode {
                                GateFeedbackMode::Revise => "Revise",
                                GateFeedbackMode::Waive => "Waive",
                                GateFeedbackMode::RevokeWaiver => "Revoke waiver",
                            },
                        ))
                        .child(div().flex_1().min_w_0().child(input.clone()))
                        .child(
                            components::primary_button("design-gate-submit", action_label)
                                .debug_selector(|| "design-gate-submit".to_owned())
                                .h(px(26.0))
                                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                    let text = submit_input.read(cx).text().to_owned();
                                    let result = match mode {
                                        GateFeedbackMode::Revise => {
                                            trigger_revise(s, &submit_node, &text, cx)
                                        }
                                        GateFeedbackMode::Waive => {
                                            trigger_waive(s, &submit_node, &text, cx)
                                        }
                                        GateFeedbackMode::RevokeWaiver => {
                                            trigger_revoke_waiver(s, &submit_node, &text, cx)
                                        }
                                    };
                                    let ui = cx.default_global::<DesignInspectorUiState>();
                                    match result {
                                        Ok(()) => {
                                            ui.feedback_mode = None;
                                            ui.last_status = Some(match mode {
                                                GateFeedbackMode::Revise => {
                                                    "Submitted revise feedback".to_owned()
                                                }
                                                GateFeedbackMode::Waive => {
                                                    "Submitted waiver".to_owned()
                                                }
                                                GateFeedbackMode::RevokeWaiver => {
                                                    "Submitted waiver revocation".to_owned()
                                                }
                                            });
                                            submit_input.update(cx, |input, cx| input.clear(cx));
                                        }
                                        Err(message) => {
                                            ui.last_status = Some(message.to_owned());
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            components::secondary_button("design-gate-cancel", "Cancel")
                                .debug_selector(|| "design-gate-cancel".to_owned())
                                .h(px(26.0))
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    cx.default_global::<DesignInspectorUiState>().feedback_mode =
                                        None;
                                    cx.notify();
                                })),
                        ),
                )
            }
        }
    };

    let mut block = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .flex_none()
        .px(px(12.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::NAV)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(chips)
                        .child(gate_badge(gate_state, bump))
                        .child(mono_small(
                            format!("{} · {}", revision, digest_short),
                            theme::TERTIARY,
                            bump,
                        )),
                )
                .child(actions),
        );
    if let Some(status) = cx
        .try_global::<DesignInspectorUiState>()
        .and_then(|ui| ui.last_status.clone())
    {
        block = block.child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::TERTIARY,
            format!("Note: {status}"),
        ));
    }
    if let Some(bar) = feedback_bar {
        block = block.child(bar);
    }
    block.into_any_element()
}

fn vr_approved() -> Option<v1::DesignGateState> {
    Some(v1::DesignGateState::Approved)
}

fn render_layer_row(
    row: &FlatLayerRow,
    selected: bool,
    hovered: bool,
    weak: &gpui::WeakEntity<DesktopSession>,
    bump: f32,
) -> AnyElement {
    let indent = 8.0 + row.depth as f32 * 12.0;
    let row_id = row.id.clone();
    let row_id_for_toggle = row.id.clone();
    let row_id_for_hover = row.id.clone();
    let has_children = row.has_children;
    let collapsed = row.collapsed;
    let kind = row.kind;
    let label = row.label.clone();

    let toggle: AnyElement = if has_children {
        let weak_toggle = weak.clone();
        let toggle_id = row_id_for_toggle.clone();
        let toggle_click = move |_: &ClickEvent, _: &mut gpui::Window, cx: &mut gpui::App| {
            let _ = weak_toggle.update(cx, |_, cx| {
                state::toggle_layer_collapse_raw(&toggle_id, cx);
                cx.notify();
            });
        };
        div()
            .id(SharedString::from(format!(
                "design-toggle-{row_id_for_toggle}"
            )))
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .cursor_pointer()
            .hover(|s| s.bg(theme::RAISED))
            .child(components::icon(
                if collapsed {
                    "chevron-right"
                } else {
                    "chevron-down"
                },
                11.0,
                theme::MUTED,
            ))
            .on_click(toggle_click)
            .into_any_element()
    } else {
        div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .into_any_element()
    };

    let weak_row = weak.clone();
    let weak_hover = weak.clone();
    let pin_for_click = state::pending_pin_for_row(row);
    let row = div()
        .id(SharedString::from(format!("design-layer-{row_id}")))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .h(px(LAYER_ROW_H))
        .pl(px(indent))
        .pr(px(6.0))
        .rounded(px(4.0))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .text_color(if selected { theme::INK } else { theme::BODY })
        .bg(if selected {
            theme::TINT
        } else if hovered {
            theme::RAISED
        } else {
            theme::PANEL
        })
        .cursor_pointer()
        .child(toggle)
        .child(components::icon(
            layer_kind_icon(kind),
            11.0,
            if selected {
                theme::ACCENT
            } else {
                theme::MUTED
            },
        ))
        .child(div().flex_1().min_w_0().child(components::mono(
            theme::size::TRAY_LABEL + bump,
            if selected { theme::INK } else { theme::BODY },
            label,
        )))
        .on_hover(move |hovered: &bool, _, cx: &mut App| {
            let _ = weak_hover.update(cx, |_, cx| {
                let ui = cx.default_global::<DesignInspectorUiState>();
                if *hovered {
                    ui.hovered_layer_id = Some(row_id_for_hover.clone());
                } else if ui.hovered_layer_id.as_deref() == Some(row_id_for_hover.as_str()) {
                    ui.hovered_layer_id = None;
                }
                cx.notify();
            });
        })
        .on_click(move |_: &ClickEvent, _, cx: &mut App| {
            select_layer_row(&weak_row, row_id.clone(), pin_for_click.clone(), cx);
        });
    row.into_any_element()
}

fn render_layer_pane(
    session: &DesktopSession,
    doc: &Arc<DesignDocument>,
    artboard_id: Option<&str>,
    flat: &Arc<FlatLayerList>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (selected_layer_id, hovered_layer_id) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (ui.selected_layer_id.clone(), ui.hovered_layer_id.clone())
    };
    let list_key = format!(
        "{}::{}",
        session.active_mission_id,
        artboard_id.unwrap_or("")
    );
    let list_state = sync_layer_list_state(
        cx.default_global::<DesignInspectorUiState>(),
        list_key,
        flat.rows.len(),
    );
    let weak = cx.weak_entity();
    let truncated_flat = flat.truncated;
    let truncated_doc = doc.truncated_layers;
    let header_count = format!("{} / {} cap", flat.rows.len(), MAX_INSPECTOR_LAYERS);

    let mut pane = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .flex_none()
        .w(px(LEFT_PANE_W))
        .h_full()
        .p(px(8.0))
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .bg(theme::BG)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("LAYERS"))
                .child(mono_small(header_count, theme::TERTIARY, bump)),
        );
    if truncated_flat > 0 || truncated_doc > 0 {
        pane = pane.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .p(px(6.0))
                .rounded(px(5.0))
                .bg(theme::STATUS_WARN)
                .border_1()
                .border_color(AgentState::NeedsYou.color())
                .child(components::icon(
                    "triangle",
                    12.0,
                    AgentState::NeedsYou.color(),
                ))
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::INK,
                    format!(
                        "Layer tree truncated: {} hidden by cap, {} by document limit",
                        truncated_flat, truncated_doc
                    ),
                )),
        );
    }
    if flat.rows.is_empty() {
        pane = pane.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "No layers for this artboard.",
        ));
        return pane.into_any_element();
    }
    let flat_for_list = Arc::clone(flat);
    let list = div()
        .flex_1()
        .min_h(px(0.0))
        .child(
            list(list_state, move |ix, _window, _cx| {
                let Some(row) = flat_for_list.rows.get(ix) else {
                    return div().into_any_element();
                };
                let selected = selected_layer_id.as_deref() == Some(row.id.as_str());
                let hovered = hovered_layer_id.as_deref() == Some(row.id.as_str());
                render_layer_row(row, selected, hovered, &weak, bump)
            })
            .size_full(),
        )
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::TERTIARY,
            format!(
                "{} visible rows · bounded at {MAX_INSPECTOR_LAYERS}",
                flat.total_visible
            ),
        ));
    pane.child(list).into_any_element()
}

fn render_external_fig_card(
    artifact: &v1::DesignArtifact,
    meta: Option<&ExternalFigMeta>,
    bump: f32,
    compact: bool,
) -> AnyElement {
    let (source_ref, revision, digest, file_key, fig_node, url) = match meta {
        Some(meta) => (
            meta.source_ref.clone(),
            meta.revision,
            meta.content_digest.clone(),
            meta.file_key.clone(),
            meta.node_id.clone(),
            meta.url.clone(),
        ),
        None => {
            let source_ref = match artifact.source.as_ref() {
                Some(v1::design_artifact::Source::ExternalRef(r)) => r.clone(),
                Some(v1::design_artifact::Source::Path(p)) => p.clone(),
                None => "external".to_owned(),
            };
            (
                source_ref,
                artifact.revision,
                artifact.content_digest.clone(),
                None,
                None,
                None,
            )
        }
    };
    let digest = canonical_expected_sha256(&digest).to_owned();
    let mut card = section_card()
        .debug_selector(|| "design-external-fig-card".to_owned())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("external-link", 13.0, theme::ACCENT))
                .child(components::section_label(if compact {
                    "EXTERNAL .FIG METADATA"
                } else {
                    "EXTERNAL .FIG ARTIFACT"
                })),
        )
        .child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            "Metadata only · never fetched from disk",
        ))
        .child(meta_row("Source", &source_ref, bump))
        .child(meta_row("Revision", &revision.to_string(), bump))
        .child(meta_row("Digest", &digest, bump));
    if let Some(key) = file_key {
        card = card.child(meta_row("File key", &key, bump));
    }
    if let Some(node) = fig_node {
        card = card.child(meta_row("Node", &node, bump));
    }
    if let Some(url) = url {
        card = card.child(meta_row("URL", &url, bump));
    }
    card.into_any_element()
}

fn meta_row(label: &str, value: &str, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            theme::MUTED,
            label.to_owned(),
        ))
        .child(div().flex().flex_row().child(components::mono(
            theme::size::TRAY_LABEL + bump,
            theme::BODY,
            value.to_owned(),
        )))
}

fn render_center_pane(
    _session: &DesktopSession,
    node_id: &str,
    artifact: Option<&v1::DesignArtifact>,
    doc: Option<&Arc<DesignDocument>>,
    fetch_state: &ArtifactFetchState,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut pane = div()
        .id("design-center-scroll")
        .flex()
        .flex_col()
        .gap(px(10.0))
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .p(px(12.0))
        .overflow_y_scroll();

    let Some(artifact) = artifact else {
        return pane
            .child(
                section_card()
                    .child(components::section_label("NO DESIGN ARTIFACT"))
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        format!("Attach a .akort.design.json or .fig reference to {node_id} to inspect it."),
                    )),
            )
            .into_any_element();
    };

    if model::is_external_fig_artifact(artifact) || !model::is_native_design_artifact(artifact) {
        let meta = model::external_fig_metadata(artifact, doc.and_then(|d| d.fig.as_ref()));
        return pane
            .child(render_external_fig_card(
                artifact,
                meta.as_ref(),
                bump,
                false,
            ))
            .into_any_element();
    }

    match fetch_state {
        ArtifactFetchState::Loading { key } => {
            pane = pane.child(
                section_card()
                    .child(components::section_label("LOADING ARTIFACT"))
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        format!("Fetching {} rev {}…", key.artifact_id, key.revision),
                    )),
            );
            return pane.into_any_element();
        }
        ArtifactFetchState::Error { message, .. } => {
            pane = pane.child(
                section_card()
                    .child(components::section_label("ARTIFACT FETCH FAILED"))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::DANGER,
                        message.clone(),
                    )),
            );
            return pane.into_any_element();
        }
        ArtifactFetchState::Loaded { doc, .. } => {
            let artboard_id = cx
                .try_global::<DesignInspectorUiState>()
                .and_then(|ui| ui.selected_artboard_id.clone());
            pane = pane.child(canvas::render_canvas(
                _session,
                doc,
                artboard_id.as_deref(),
                bump,
                cx,
            ));
            pane = pane.child(render_pin_composer(
                _session, node_id, artifact, doc, bump, cx,
            ));
            if let Some(fig) = doc.fig.as_ref() {
                let meta = model::external_fig_metadata(artifact, Some(fig));
                pane = pane.child(render_external_fig_card(
                    artifact,
                    meta.as_ref(),
                    bump,
                    true,
                ));
            }
            return pane.into_any_element();
        }
        ArtifactFetchState::Idle => {}
    }

    pane = pane.child(
        section_card()
            .child(components::section_label("ARTIFACT NOT LOADED"))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Preparing authorized artifact fetch.",
            )),
    );
    pane.into_any_element()
}

fn render_pin_composer(
    _session: &DesktopSession,
    node_id: &str,
    artifact: &v1::DesignArtifact,
    doc: &Arc<DesignDocument>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (pin_mode, pending_pin) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (ui.pin_mode, ui.pending_pin.clone())
    };
    let input = ensure_design_input(PIN_INPUT_KEY, "Pin note for the agent…", true, cx);

    let toggle = components::pill_chip("Pin mode", pin_mode)
        .id("design-pin-mode")
        .debug_selector(|| "design-pin-mode".to_owned())
        .cursor_pointer()
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            ui.pin_mode = !ui.pin_mode;
            if !ui.pin_mode {
                ui.pending_pin = None;
            }
            cx.notify();
        }));

    let mut summary = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(toggle);
    if let Some(pin) = &pending_pin {
        let layer = pin
            .layer_id
            .as_deref()
            .map(|id| format!("layer {id}"))
            .unwrap_or_else(|| "artboard".to_owned());
        let bounds = pin
            .layer_bounds
            .map(|b| {
                format!(
                    "bounds ({}, {}, {}, {})",
                    format_number(b.x),
                    format_number(b.y),
                    format_number(b.width),
                    format_number(b.height)
                )
            })
            .unwrap_or_default();
        summary = summary
            .child(components::icon("pin", 12.0, theme::ACCENT))
            .child(components::mono(
                theme::size::TRAY_LABEL + bump,
                theme::INK,
                format!(
                    "pin ({}, {}) · {layer} · {bounds}",
                    format_number(pin.x),
                    format_number(pin.y)
                ),
            ));
    } else {
        summary = summary.child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            "Enable pin mode and click a layer to place a pin.",
        ));
    }

    let send_node = node_id.to_owned();
    let send_artifact = artifact.clone();
    let send_doc = doc.clone();
    let send_pin = pending_pin.clone();
    let send_input = input.clone();
    let can_send = pending_pin.is_some() && pin_mode;
    let send_button = components::primary_button("design-pin-send", "Send pin steer")
        .debug_selector(|| "design-pin-send".to_owned())
        .h(px(26.0))
        .when(!can_send, |el| {
            el.bg(theme::PANEL).text_color(theme::DISABLED)
        });
    let send_button = if can_send {
        send_button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let Some(pin) = send_pin.as_ref() else {
                return;
            };
            let payload = steer::DesignPin {
                node_id: send_node.clone(),
                artifact_id: send_artifact
                    .r#ref
                    .as_ref()
                    .map(|r| r.id.clone())
                    .unwrap_or_else(|| format!("{send_node}@{}", send_artifact.revision)),
                artifact_revision: send_artifact.revision,
                content_digest: send_artifact.content_digest.clone(),
                artboard_id: pin.artboard_id.clone(),
                layer_id: pin.layer_id.clone(),
                layer_kind: pin.layer_kind,
                x: pin.x,
                y: pin.y,
                layer_bounds: pin.layer_bounds,
                note: send_input.read(cx).text().to_owned(),
            };
            match steer::dispatch_pin_steer(s, &payload, cx) {
                Ok(mode) => {
                    let ui = cx.default_global::<DesignInspectorUiState>();
                    ui.pending_pin = None;
                    ui.last_status = Some(match mode {
                        steer::PinDispatchMode::SteerActiveTurn => {
                            format!("Pin steered active turn on {}", pin.artboard_id)
                        }
                        steer::PinDispatchMode::QueueMessage => {
                            format!("Pin queued for agent on {}", pin.artboard_id)
                        }
                    });
                    send_input.update(cx, |input, cx| input.clear(cx));
                }
                Err(message) => {
                    cx.default_global::<DesignInspectorUiState>().last_status =
                        Some(message.to_owned());
                }
            }
            let _ = &send_doc;
            cx.notify();
        }))
    } else {
        send_button
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(10.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(summary)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_1().min_w_0().child(input.clone()))
                .child(send_button),
        )
        .into_any_element()
}

fn format_number(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

fn render_inspector_pane(
    doc: Option<&Arc<DesignDocument>>,
    flat: Option<&FlatLayerList>,
    extra: Option<AnyElement>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let selected_layer_id = cx
        .default_global::<DesignInspectorUiState>()
        .selected_layer_id
        .clone();
    let held_layer: Option<FlatLayerRow> = flat.and_then(|flat| {
        selected_layer_id
            .as_deref()
            .and_then(|id| flat.rows.iter().find(|row| row.id == id).cloned())
    });

    let mut pane = div()
        .id("design-inspector-pane-scroll")
        .flex()
        .flex_col()
        .gap(px(10.0))
        .flex_none()
        .w(px(RIGHT_PANE_W))
        .h_full()
        .p(px(12.0))
        .border_l_1()
        .border_color(theme::HAIRLINE)
        .overflow_y_scroll();

    let Some(doc) = doc else {
        return pane
            .child(components::section_label("INSPECTOR"))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Load a native .akort.design.json artifact to inspect layers, redlines and tokens.",
            ))
            .into_any_element();
    };

    pane = pane.child(components::section_label("SELECTED LAYER"));
    match &held_layer {
        Some(row) => {
            let swatch = row
                .resolved_fill
                .as_deref()
                .and_then(model::parse_hex_color)
                .map(|color| {
                    div()
                        .size(px(14.0))
                        .rounded(px(3.0))
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .bg(color)
                });
            let geometry = section_card()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::icon(
                            layer_kind_icon(row.kind),
                            12.0,
                            theme::MUTED,
                        ))
                        .child(components::mono(
                            theme::size::CHROME_SMALL + bump,
                            theme::INK,
                            row.id.clone(),
                        ))
                        .child(components::text(
                            theme::size::TRAY_LABEL + bump,
                            theme::MUTED,
                            row.kind.label(),
                        )),
                )
                .child(meta_row(
                    "Geometry",
                    &format!(
                        "x {} · y {} · w {} · h {}",
                        format_number(row.bounds.x),
                        format_number(row.bounds.y),
                        format_number(row.bounds.width),
                        format_number(row.bounds.height)
                    ),
                    bump,
                ));
            let geometry = if let Some(swatch) = swatch {
                geometry.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(swatch)
                        .child(components::mono(
                            theme::size::TRAY_LABEL + bump,
                            theme::BODY,
                            format!(
                                "{} → {}",
                                row.fill.as_deref().unwrap_or("—"),
                                row.resolved_fill.as_deref().unwrap_or("unresolved")
                            ),
                        )),
                )
            } else {
                geometry.child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "No fill",
                ))
            };
            pane = pane.child(geometry);

            let css = tokens::format_layer_css(row, &doc.tokens);
            let css_for_copy = css.clone();
            pane = pane.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(components::section_label("CSS"))
                    .child(
                        components::secondary_button("design-copy-css", "Copy CSS")
                            .debug_selector(|| "design-copy-css".to_owned())
                            .h(px(24.0))
                            .gap(px(4.0))
                            .child(components::icon("clipboard-check", 11.0, theme::MUTED))
                            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    css_for_copy.clone(),
                                ));
                                cx.default_global::<DesignInspectorUiState>().last_status =
                                    Some("Copied layer CSS".to_owned());
                                cx.notify();
                            })),
                    ),
            );
            pane = pane.child(
                div()
                    .p(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme::TILE)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        css,
                    )),
            );
        }
        None => {
            pane = pane.child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Select a layer in the tree or canvas.",
            ));
        }
    }

    if let Some(row) = held_layer.as_ref().cloned() {
        let ui = cx.default_global::<DesignInspectorUiState>();
        let hovered_id = ui.hovered_layer_id.clone();
        if let Some(flat) = flat {
            let target = hovered_id
                .as_deref()
                .and_then(|id| flat.rows.iter().find(|r| r.id == id && r.id != row.id))
                .or_else(|| {
                    row.parent_id
                        .as_deref()
                        .and_then(|id| flat.rows.iter().find(|r| r.id == id))
                })
                .or_else(|| {
                    flat.rows
                        .iter()
                        .find(|r| r.kind == LayerKind::Artboard && r.artboard_id == row.artboard_id)
                });
            if let Some(target) = target {
                let measurement = redline::compute_redlines(
                    (row.id.as_str(), row.bounds),
                    (target.id.as_str(), target.bounds),
                );
                let mut lines = Vec::new();
                if let Some(gap) = measurement.horizontal_gap {
                    lines.push(format!("horizontal gap {}", redline::format_px(gap)));
                }
                if let Some(gap) = measurement.vertical_gap {
                    lines.push(format!("vertical gap {}", redline::format_px(gap)));
                }
                if let Some(inset) = measurement.top_inset {
                    lines.push(format!("top {}", redline::format_px(inset)));
                }
                if let Some(inset) = measurement.right_inset {
                    lines.push(format!("right {}", redline::format_px(inset)));
                }
                if let Some(inset) = measurement.bottom_inset {
                    lines.push(format!("bottom {}", redline::format_px(inset)));
                }
                if let Some(inset) = measurement.left_inset {
                    lines.push(format!("left {}", redline::format_px(inset)));
                }
                let summary = if lines.is_empty() {
                    format!("overlaps {}", target.id)
                } else {
                    format!("{} · vs {}", lines.join(" · "), target.id)
                };
                pane = pane.child(
                    section_card()
                        .child(components::section_label("REDLINE SPACING"))
                        .child(components::mono(
                            theme::size::TRAY_LABEL + bump,
                            theme::BODY,
                            summary,
                        )),
                );
            }
        }
    }

    let tokens = &doc.tokens;
    let mut token_list = div().flex().flex_col().gap(px(4.0));
    for (name, value) in &tokens.colors {
        let copy_value = tokens::format_token_declaration(tokens::TokenGroup::Color, name, value);
        let copy_for_click = copy_value.clone();
        let name_for_click = name.clone();
        token_list = token_list.child(
            div()
                .id(SharedString::from(format!("design-token-color-{name}")))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .h(px(24.0))
                .px(px(6.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .size(px(12.0))
                                .rounded(px(2.0))
                                .border_1()
                                .border_color(theme::CARD_EDGE)
                                .bg(model::parse_hex_color(value)
                                    .unwrap_or_else(|| theme::MUTED.hsla())),
                        )
                        .child(components::mono(
                            theme::size::TRAY_LABEL + bump,
                            theme::BODY,
                            format!("${name}"),
                        )),
                )
                .child(components::mono(
                    theme::size::TRAY_LABEL + bump,
                    theme::TERTIARY,
                    value.clone(),
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_for_click.clone()));
                    cx.default_global::<DesignInspectorUiState>().last_status =
                        Some(format!("Copied {name_for_click}"));
                    cx.notify();
                })),
        );
    }
    for (name, value) in &tokens.spacing {
        let declaration = tokens::format_token_declaration(
            tokens::TokenGroup::Spacing,
            name,
            &redline::format_px(*value),
        );
        let copy_for_click = declaration.clone();
        let name_for_click = name.clone();
        token_list = token_list.child(
            div()
                .id(SharedString::from(format!("design-token-spacing-{name}")))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .h(px(24.0))
                .px(px(6.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::mono(
                    theme::size::TRAY_LABEL + bump,
                    theme::BODY,
                    format!("spacing.{name}"),
                ))
                .child(components::mono(
                    theme::size::TRAY_LABEL + bump,
                    theme::TERTIARY,
                    redline::format_px(*value),
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_for_click.clone()));
                    cx.default_global::<DesignInspectorUiState>().last_status =
                        Some(format!("Copied spacing.{name_for_click}"));
                    cx.notify();
                })),
        );
    }
    for (name, value) in &tokens.font_sizes {
        let declaration = tokens::format_token_declaration(
            tokens::TokenGroup::FontSize,
            name,
            &redline::format_px(*value),
        );
        let copy_for_click = declaration.clone();
        let name_for_click = name.clone();
        token_list = token_list.child(
            div()
                .id(SharedString::from(format!("design-token-font-{name}")))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .h(px(24.0))
                .px(px(6.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::mono(
                    theme::size::TRAY_LABEL + bump,
                    theme::BODY,
                    format!("font_size.{name}"),
                ))
                .child(components::mono(
                    theme::size::TRAY_LABEL + bump,
                    theme::TERTIARY,
                    redline::format_px(*value),
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_for_click.clone()));
                    cx.default_global::<DesignInspectorUiState>().last_status =
                        Some(format!("Copied font_size.{name_for_click}"));
                    cx.notify();
                })),
        );
    }
    let all_css = tokens::format_all_tokens_css(tokens);
    let all_css_for_copy = all_css.clone();
    let mut tokens_card = section_card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(components::section_label("TOKENS"))
            .child(
                components::secondary_button("design-copy-root-css", "Copy :root CSS")
                    .debug_selector(|| "design-copy-root-css".to_owned())
                    .h(px(24.0))
                    .gap(px(4.0))
                    .child(components::icon("clipboard-check", 11.0, theme::MUTED))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(all_css_for_copy.clone()));
                        cx.default_global::<DesignInspectorUiState>().last_status =
                            Some("Copied :root CSS".to_owned());
                        cx.notify();
                    })),
            ),
    );
    if tokens.colors.is_empty() && tokens.spacing.is_empty() && tokens.font_sizes.is_empty() {
        tokens_card = tokens_card.child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            "No tokens defined in this document.",
        ));
    } else {
        tokens_card = tokens_card.child(token_list);
    }
    pane = pane.child(tokens_card);

    if let Some(fig) = doc.fig.as_ref() {
        pane = pane.child(
            section_card()
                .child(components::section_label("EMBEDDED .FIG REFERENCE"))
                .child(meta_row("File key", &fig.file_key, bump))
                .child(meta_row(
                    "Node",
                    fig.node_id.as_deref().unwrap_or("—"),
                    bump,
                ))
                .child(meta_row("URL", fig.url.as_deref().unwrap_or("—"), bump)),
        );
    }

    if let Some(extra) = extra {
        pane = pane.child(extra);
    }

    pane.into_any_element()
}

/// Renders the inspector body mounted by Details; returns the full gate header and panes.
pub fn render_design_inspector_body(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if cx
        .try_global::<DesignInspectorUiState>()
        .and_then(DesignInspectorUiState::akdesign_source)
        .is_some()
    {
        return akdesign::render_akdesign_inspector(session, bump, cx);
    }

    if session.snapshot.design_gates.is_empty() && session.snapshot.design_artifacts.is_empty() {
        return div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .gap(px(6.0))
            .child(components::icon("drafting-compass", 20.0, theme::TERTIARY))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::BODY,
                "No design gates yet",
            ))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Attach a .akort.design.json or .fig artifact to a UI plan node to inspect it here.",
            ))
            .into_any_element();
    }

    let Some(node_id) = sync_selected_node(session, cx) else {
        return div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Select a plan node to inspect its design gate.",
            ))
            .into_any_element();
    };

    let artifact = active_design_artifact(session, &node_id);
    if let Some(artifact) = artifact
        && !model::is_external_fig_artifact(artifact)
        && model::is_native_design_artifact(artifact)
    {
        ensure_artifact_loaded(session, &node_id, artifact, cx);
    }

    let (fetch_state, selected_artboard_raw) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (ui.fetch_state.clone(), ui.selected_artboard_id.clone())
    };
    let loaded_doc = match &fetch_state {
        ArtifactFetchState::Loaded { doc, .. } => Some(doc.clone()),
        _ => None,
    };

    let is_native = artifact.is_some_and(|a| {
        !model::is_external_fig_artifact(a) && model::is_native_design_artifact(a)
    });
    let flat_and_artboard = loaded_doc.as_ref().and_then(|doc| {
        let artboard_id = selected_artboard_raw
            .as_deref()
            .filter(|id| doc.artboards.iter().any(|board| board.id == *id))
            .or_else(|| doc.artboards.first().map(|board| board.id.as_str()))
            .map(str::to_owned);
        if cx
            .try_global::<DesignInspectorUiState>()
            .and_then(|ui| ui.selected_artboard_id.clone())
            .is_none()
            && let Some(id) = artboard_id.as_ref()
        {
            cx.default_global::<DesignInspectorUiState>()
                .selected_artboard_id = Some(id.clone());
        }
        artboard_id.as_deref().map(|artboard_id| {
            let tree_flat = cached_tree_layers(doc, artboard_id, cx);
            let canvas_flat = cached_canvas_layers(doc, artboard_id, cx);
            (tree_flat, canvas_flat, artboard_id.to_owned())
        })
    });

    let header = render_gate_header(session, &node_id, artifact, bump, cx);

    let left = match (is_native, loaded_doc.as_ref(), flat_and_artboard.as_ref()) {
        (true, Some(doc), Some((tree_flat, _, artboard_id))) => {
            render_layer_pane(session, doc, Some(artboard_id), tree_flat, bump, cx)
        }
        (true, _, _) => div()
            .flex_none()
            .w(px(LEFT_PANE_W))
            .h_full()
            .p(px(8.0))
            .border_r_1()
            .border_color(theme::HAIRLINE)
            .child(components::section_label("LAYERS"))
            .into_any_element(),
        _ => div()
            .flex_none()
            .w(px(LEFT_PANE_W))
            .h_full()
            .p(px(8.0))
            .border_r_1()
            .border_color(theme::HAIRLINE)
            .child(components::section_label("LAYERS"))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "External .fig metadata has no layer tree.",
            ))
            .into_any_element(),
    };

    let center = render_center_pane(
        session,
        &node_id,
        artifact,
        loaded_doc.as_ref(),
        &fetch_state,
        bump,
        cx,
    );
    let right = render_inspector_pane(
        loaded_doc.as_ref(),
        flat_and_artboard
            .as_ref()
            .map(|(_, canvas_flat, _)| canvas_flat.as_ref()),
        None,
        bump,
        cx,
    );

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h(px(0.0))
                .overflow_hidden()
                .child(left)
                .child(center)
                .child(right),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource;

    use super::*;

    #[test]
    fn design_inspector_icons_exist_in_assets() {
        let assets = crate::AkortAssets;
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
        ] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing design inspector icon: {path}"
            );
        }
    }

    #[test]
    fn gate_badge_labels_cover_every_state() {
        assert_eq!(gate_state_label(None), "Pending");
        assert_eq!(
            gate_state_label(Some(v1::DesignGateState::Pending)),
            "Pending"
        );
        assert_eq!(
            gate_state_label(Some(v1::DesignGateState::Approved)),
            "Approved"
        );
        assert_eq!(
            gate_state_label(Some(v1::DesignGateState::Revise)),
            "Revise"
        );
        assert_eq!(
            gate_state_label(Some(v1::DesignGateState::Waived)),
            "Waived"
        );
    }

    #[test]
    fn design_inspector_source_has_no_animations() {
        let with_animation = format!(".with_{}(", "animation");
        let animation_new = format!("{}::new(", "Animation");
        let request_frame = format!("request_{}_frame", "animation");
        let running = format!("{}_icon(", "running");
        for source in [
            include_str!("design_inspector.rs"),
            include_str!("design_inspector/akdesign.rs"),
            include_str!("design_inspector/canvas.rs"),
            include_str!("design_inspector/state.rs"),
        ] {
            assert!(!source.contains(&with_animation), "animation found");
            assert!(!source.contains(&animation_new), "animation found");
            assert!(!source.contains(&request_frame), "animation found");
            assert!(!source.contains(&running), "animation found");
        }
    }
}
