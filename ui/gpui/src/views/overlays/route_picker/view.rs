//! Route picker layout.

use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, AnyElement, App, ClickEvent, Focusable as _, FontWeight,
    IntoElement, MouseButton, ParentElement, StatefulInteractiveElement, div, px,
};

use super::effort_row::{offers_effort, render_effort_row};
use super::*;
use crate::views::overlays::{AutoFocusSlot, auto_focus_hook, footer_hint, overlay_keycap};
use akort_ui_kit::components;
use akort_ui_kit::perf::ease_out_quint;
use akort_ui_kit::surface::placed;
use akort_ui_session::session::SettingsPage;

pub(in crate::views::overlays) fn render_route_picker(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let session_id = cx.entity_id();
    let input = route_picker_input(cx);
    let input_focus = input.focus_handle(cx);

    let (target_id, current_harness) = target_agent_and_harness(session);
    let current_view = target_id
        .as_deref()
        .map(|id| resolve_agent_route_view(&session.snapshot, id));
    let target_title = target_id
        .as_deref()
        .and_then(|id| session.agent(id))
        .map(|a| a.title.clone())
        .unwrap_or_else(|| "Active agent".to_owned());

    let (query, raw_selected, timing, context_mode, effort, open_gen, scroll_handle) = {
        let store = cx.default_global::<OverlayUiStore>();
        let st = &store.sessions.entry(session_id).or_default().route_picker;
        (
            st.search_query.clone(),
            st.selected_index,
            st.timing,
            st.context_mode,
            st.effort.clone(),
            st.open_gen,
            st.scroll_handle.clone(),
        )
    };

    let all_routes = build_route_candidates(&session.snapshot, target_id.as_deref(), "");
    let has_effort = effort.is_some() || offers_effort(&session.snapshot, &all_routes);
    let effort_h = if has_effort { EFFORT_H } else { 0.0 };
    let rect = fitted_route_picker_rect(layout, &all_routes, effort_h);
    let candidates = build_route_candidates(&session.snapshot, target_id.as_deref(), &query);
    let selected_idx = if candidates.is_empty() {
        0
    } else {
        raw_selected.min(candidates.len() - 1)
    };
    let selected_candidate = candidates
        .get(selected_idx)
        .map(|candidate| candidate.with_effort(effort.as_deref()));
    let effort_refusal = selected_candidate
        .as_ref()
        .and_then(|cand| effort::refusal(&session.snapshot, &cand.to_route_target()));
    let effort_row = has_effort.then(|| {
        let route = selected_candidate
            .as_ref()
            .map(RouteCandidate::to_route_target);
        render_effort_row(
            &session.snapshot,
            route.as_ref(),
            effort.as_deref(),
            bump,
            cx,
        )
    });

    let header = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .h(px(HEADER_H))
        .px(px(16.0))
        .child(
            components::title(
                theme::size::NODE_TITLE + bump,
                format!("Hand off {target_title}"),
            )
            .min_w_0()
            .truncate(),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .children(current_view.as_ref().map(|view| {
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::TERTIARY,
                        format!("Now on {}", view.display_full),
                    )
                    .truncate()
                })),
        )
        .child(
            overlay_keycap("Esc")
                .id("route-picker-esc")
                .cursor_pointer()
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.route_picker_open = false;
                    s.route_picker_target_agent = None;
                    cx.notify();
                })),
        );

    let focus_for_click = input_focus.clone();
    let search_bar = components::input_shell()
        .id("route-picker-search-bar")
        .flex_none()
        .mx(px(12.0))
        .cursor_text()
        .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            window.focus(&focus_for_click, cx);
        }))
        .child(components::icon("search", 14.0, theme::MUTED))
        .child(div().flex_1().min_w_0().child(input.clone()));

    let mut list = div()
        .id("route-picker-results-scroll")
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .px(px(12.0))
        .py(px(LIST_PAD))
        .overflow_y_scroll()
        .track_scroll(&scroll_handle);

    if candidates.is_empty() {
        list = list.child(components::empty_state(
            "search",
            "No matching routes",
            "Connect a provider or adjust your search.",
        ));
    } else {
        let mut last_harness = String::new();
        for (idx, candidate) in candidates.iter().enumerate() {
            if candidate.harness_key != last_harness {
                list = list.child(
                    components::section_label(candidate.harness_label.clone())
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(LABEL_H))
                        .px(px(8.0)),
                );
                last_harness = candidate.harness_key.clone();
            }

            let is_selected = idx == selected_idx;
            let cand_for_click = candidate.clone();
            let cur_harness_for_click = current_harness.clone();
            let child_ix = route_list_child_index(&candidates, idx);
            let row = render_route_row(candidate, is_selected, bump).on_click(cx.listener(
                move |s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    let was_selected = cx
                        .default_global::<OverlayUiStore>()
                        .sessions
                        .entry(session_id)
                        .or_default()
                        .route_picker
                        .selected_index
                        == idx;
                    let next_mode =
                        default_context_mode(&cur_harness_for_click, &cand_for_click.harness_key);
                    if was_selected {
                        let st = picker_state(session_id, cx);
                        let (cur_timing, cur_mode) = (st.timing, st.context_mode);
                        let candidate = cand_for_click.with_effort(st.effort.as_deref());
                        confirm_candidate(s, &candidate, cur_timing, cur_mode, cx);
                    } else {
                        let store = cx.default_global::<OverlayUiStore>();
                        let st = &mut store.sessions.entry(session_id).or_default().route_picker;
                        st.selected_index = idx;
                        st.context_mode = next_mode;
                        if let Some(ix) = child_ix {
                            st.scroll_handle.scroll_to_item(ix);
                        }
                        cx.notify();
                    }
                },
            ));
            list = list.child(row);
        }
    }

    let timing_control = components::segmented(
        [
            (
                "route-timing-after-turn",
                "After this turn",
                HandoffTiming::AfterCurrentTurn,
            ),
            (
                "route-timing-immediate",
                "Hand off now",
                HandoffTiming::Immediate,
            ),
        ]
        .map(|(id, label, value)| {
            segment_button(id, label, timing == value, bump).on_click(cx.listener(
                move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    picker_state(session_id, cx).timing = value;
                    cx.notify();
                },
            ))
        }),
    );

    let context_control = components::segmented(
        [
            (
                "route-ctx-smart-summary",
                "Smart summary",
                HandoffContextMode::SmartSummary,
            ),
            (
                "route-ctx-full-context",
                "Full context",
                HandoffContextMode::FullContext,
            ),
            (
                "route-ctx-fresh-start",
                "Fresh start",
                HandoffContextMode::FreshStart,
            ),
        ]
        .map(|(id, label, value)| {
            segment_button(id, label, context_mode == value, bump).on_click(cx.listener(
                move |_, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    picker_state(session_id, cx).context_mode = value;
                    cx.notify();
                },
            ))
        }),
    );

    let confirm_label = match timing {
        HandoffTiming::AfterCurrentTurn => "Stage switch",
        HandoffTiming::Immediate => "Hand off now",
    };

    let controls_band = div()
        .flex()
        .flex_col()
        .flex_none()
        .justify_center()
        .h(px(FOOTER_H))
        .gap(px(8.0))
        .px(px(12.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(timing_control)
                .child(context_control),
        )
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
                        .gap(px(10.0))
                        .child(footer_hint("↑↓", "Navigate", bump))
                        .child(footer_hint("↵", "Confirm", bump))
                        .child(
                            div()
                                .id("route-picker-all-routes")
                                .cursor_pointer()
                                .child(components::text(
                                    theme::size::TRAY_LABEL + bump,
                                    theme::WAITING_DOT,
                                    "All routes",
                                ))
                                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    s.open_settings(SettingsPage::Accounts, cx);
                                })),
                        ),
                )
                .child(if let Some(cand) = selected_candidate {
                    if let Some(refusal) = effort_refusal {
                        components::disabled_cta(
                            "route-picker-confirm-effort",
                            confirm_label,
                            refusal,
                        )
                        .h(px(28.0))
                        .px(px(10.0))
                        .into_any_element()
                    } else if cand.selectable {
                        components::primary_button("route-picker-confirm", confirm_label)
                            .h(px(28.0))
                            .px(px(12.0))
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                confirm_candidate(s, &cand, timing, context_mode, cx);
                            }))
                            .into_any_element()
                    } else {
                        components::disabled_cta(
                            "route-picker-confirm-disabled",
                            confirm_label,
                            cand.quota_label.clone(),
                        )
                        .h(px(28.0))
                        .px(px(10.0))
                        .into_any_element()
                    }
                } else {
                    components::disabled_cta(
                        "route-picker-confirm-empty",
                        confirm_label,
                        "Select a connected route",
                    )
                    .h(px(28.0))
                    .px(px(10.0))
                    .into_any_element()
                }),
        );

    let surface = components::l5_surface()
        .flex()
        .flex_col()
        .size_full()
        .overflow_hidden()
        .child(auto_focus_hook(
            input_focus,
            session_id,
            AutoFocusSlot::RoutePicker,
        ))
        .child(header)
        .child(search_bar)
        .child(list)
        .children(effort_row)
        .child(controls_band);

    let card_body = if cx.reduce_motion() {
        surface.into_any_element()
    } else {
        surface
            .with_animation(
                SharedString::from(format!("route-picker-anim-{open_gen}")),
                Animation::new(Duration::from_millis(120)).with_easing(ease_out_quint),
                |el, delta| el.opacity(0.2 + 0.8 * delta),
            )
            .into_any_element()
    };

    div()
        .absolute()
        .inset_0()
        .child(
            components::scrim("route-picker-backdrop", theme::POPOVER_SCRIM_ALPHA)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    s.route_picker_open = false;
                    s.route_picker_target_agent = None;
                    cx.notify();
                })),
        )
        .child(
            placed(rect)
                .id("route-picker-card")
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .child(card_body),
        )
        .into_any_element()
}

fn render_route_row(
    candidate: &RouteCandidate,
    active: bool,
    bump: f32,
) -> gpui::Stateful<gpui::Div> {
    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .flex_1()
        .min_w_0()
        .child(
            div()
                .size(px(6.0))
                .rounded_full()
                .flex_none()
                .bg(candidate.health_color),
        )
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                if candidate.selectable {
                    theme::INK
                } else {
                    theme::MUTED
                },
                candidate.display_label(),
            )
            .font_weight(FontWeight::MEDIUM)
            .truncate(),
        );
    if candidate.is_current {
        left = left.child(components::state_pill(
            "Current",
            components::Tone::Info.fg(),
            components::Tone::Info.fill(),
        ));
    }

    let mut right = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(6.0));
    if let Some(env_badge) = &candidate.env_badge {
        let selector = format!("route-env:{env_badge}");
        right = right.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                env_badge.clone(),
            )
            .debug_selector(move || selector),
        );
    }
    let quota_color = match candidate.quota_remaining_pct {
        Some(pct) if pct <= 15 => AgentState::Failed.color(),
        Some(pct) if pct <= 35 => AgentState::NeedsYou.color(),
        Some(_) => theme::MUTED,
        None => theme::TERTIARY,
    };
    right = right
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            quota_color,
            candidate.quota_label.clone(),
        ))
        .child(
            div()
                .flex_none()
                .w(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .children(active.then(|| components::icon("check", 13.0, theme::INK))),
        );

    let row = div()
        .id(SharedString::from(candidate.id.clone()))
        .debug_selector({
            let selector = format!("route-row:{}", candidate.id);
            move || selector
        })
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .h(px(ROW_H))
        .px(px(8.0))
        .rounded(px(theme::radius::BTN))
        .border_1()
        .cursor_pointer()
        .child(left)
        .child(right);
    if active {
        row.bg(theme::TINT).border_color(theme::BORDER_PRIMARY)
    } else {
        row.border_color(gpui::transparent_black())
            .hover(|s| s.bg(theme::PALETTE))
    }
}

pub(super) fn segment_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    bump: f32,
) -> gpui::Stateful<gpui::Div> {
    components::segment(id, label, active)
        .px(px(6.0))
        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
}

pub(super) fn picker_state(session_id: EntityId, cx: &mut App) -> &mut RoutePickerState {
    &mut cx
        .default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .route_picker
}
