//! Connection-recovery banner and its lead drawer.

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::session::DesktopSession;

pub(super) fn outcome_badge(status: Option<i32>) -> (&'static str, theme::Token, theme::Token) {
    match status.and_then(|s| v1::RecoveryOutcomeStatus::try_from(s).ok()) {
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeResumed) => (
            "Resumed",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeStillPaused) => {
            ("Paused", theme::STATUS_WARN, AgentState::NeedsYou.color())
        }
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeFailedRetryable) => {
            ("Needs retry", theme::STATUS_RED, AgentState::Failed.color())
        }
        Some(v1::RecoveryOutcomeStatus::RecoveryOutcomeSkipped) => {
            ("Skipped", theme::RAISED, theme::MUTED)
        }
        None => ("Paused", theme::STATUS_WARN, theme::RECONNECT),
    }
}

pub(super) fn render_recovery_banner(
    session: &DesktopSession,
    layout: &LayoutRects,
    banner: &akort_client::RecoveryBanner,
    covers: &super::Covers,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let outcomes: Vec<&v1::RecoveryLeadOutcome> = session
        .snapshot
        .recovery_outcomes
        .iter()
        .filter(|((rid, _), _)| rid == &banner.recovery_id)
        .map(|(_, o)| o)
        .collect();
    let drawer_open = session.open_recovery_drawer_id() == Some(banner.recovery_id.as_str());
    // Buttons belong to the batch they were painted for, so a click never reaches a newer one.
    let button_id = |name: &str| SharedString::from(format!("{name}-{}", banner.recovery_id));
    let toggle_id = banner.recovery_id.clone();
    let resume_id = banner.recovery_id.clone();
    let dismiss_id = banner.recovery_id.clone();
    let banner_w = 560.0_f32.min((layout.window.w - 24.0).max(320.0));
    let x = (layout.window.w - banner_w - 16.0).max(8.0).round();
    let y = (layout.chrome.bottom() + 8.0).round();
    let headline = if banner.unresolved_count == 0 {
        "Connection restored · all leads resumed".to_owned()
    } else {
        format!(
            "Connection restored · {} leads paused",
            banner.unresolved_count
        )
    };

    let mut card = div()
        .flex()
        .flex_col()
        .w(px(banner_w))
        .rounded(px(radius::INPUT))
        .bg(theme::WARN)
        .border_1()
        .border_color(theme::RECONNECT.alpha(0.5))
        .shadow_lg()
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(40.0))
                .px(px(12.0))
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(components::icon(
                            theme::RECONNECTING.glyph,
                            14.0,
                            theme::RECONNECT,
                        ))
                        .child(
                            components::text(theme::size::CHROME + bump, theme::INK, headline)
                                .font_weight(FontWeight::MEDIUM)
                                .truncate(),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_none()
                        .gap(px(6.0))
                        .child(
                            components::secondary_button(
                                "recovery-toggle-drawer",
                                if drawer_open { "Hide" } else { "Details" },
                            )
                            .h(px(24.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                move |s, _: &ClickEvent, _, cx| {
                                    if s.open_recovery_drawer_id() == Some(toggle_id.as_str()) {
                                        s.close_recovery_drawer(cx);
                                    } else {
                                        s.open_recovery_drawer(toggle_id.clone(), cx);
                                    }
                                },
                            )),
                        )
                        .child(
                            components::secondary_button(
                                button_id("recovery-resume-all"),
                                "Resume all",
                            )
                            .h(px(24.0))
                            .border_color(theme::RECONNECT)
                            .text_color(theme::RECONNECT)
                            .on_click(cx.listener(
                                move |s, _: &ClickEvent, _, cx| {
                                    s.open_recovery_drawer(resume_id.clone(), cx);
                                    s.resume_all_recovery(&resume_id, cx);
                                },
                            )),
                        )
                        .child(
                            components::secondary_button(button_id("recovery-dismiss"), "Dismiss")
                                .h(px(24.0))
                                .px(px(8.0))
                                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                    s.close_recovery_drawer(cx);
                                    s.dismiss_recovery_banner(&dismiss_id, cx);
                                })),
                        ),
                ),
        );

    if drawer_open {
        let mut rows: Vec<(String, Option<i32>, String)> = outcomes
            .iter()
            .map(|o| (o.lead_id.clone(), o.status, o.detail.clone()))
            .collect();
        for ((rid, lead_id), entry) in session.snapshot.recovery_leads.iter() {
            if rid == &banner.recovery_id
                && entry.unresolved
                && !rows.iter().any(|(id, _, _)| id == lead_id)
            {
                let status = entry.last_outcome.as_ref().and_then(|o| o.status);
                let detail = entry
                    .last_outcome
                    .as_ref()
                    .map(|o| o.detail.clone())
                    .unwrap_or_else(|| "Paused during disconnect".to_owned());
                rows.push((lead_id.clone(), status, detail));
            }
        }
        let retry_id = banner.recovery_id.clone();
        let mut drawer = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(8.0))
            .border_t_1()
            .border_color(theme::RECONNECT.alpha(0.25))
            .bg(theme::PANEL);
        if rows.is_empty() {
            drawer = drawer.child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                format!(
                    "{} of {} paused leads awaiting resume.",
                    banner.unresolved_count, banner.total_leads
                ),
            ));
        } else {
            for (lead_id, status, detail) in rows.into_iter().take(6) {
                let (label, fill, color) = outcome_badge(status);
                let name = session
                    .agent(&lead_id)
                    .map_or_else(|| lead_id.clone(), |a| a.title.clone());
                drawer = drawer.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .h(px(24.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(
                                    components::mono(
                                        theme::size::MONO_COUNTER + bump,
                                        color,
                                        label,
                                    )
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(radius::CHIP))
                                    .bg(fill),
                                )
                                .child(
                                    components::text(
                                        theme::size::CHROME_SMALL + bump,
                                        theme::INK,
                                        name,
                                    )
                                    .truncate(),
                                ),
                        )
                        .child(
                            components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, detail)
                                .truncate(),
                        ),
                );
            }
        }
        drawer = drawer.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .pt(px(4.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!(
                        "batch {} · {} unresolved",
                        banner.recovery_id, banner.unresolved_count
                    ),
                ))
                .child(
                    components::secondary_button(
                        button_id("recovery-retry-unresolved"),
                        "Retry unresolved",
                    )
                    .h(px(24.0))
                    .border_color(theme::RECONNECT)
                    .text_color(theme::RECONNECT)
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.resume_all_recovery(&retry_id, cx);
                    })),
                ),
        );
        card = card.child(drawer);
    }

    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(card)
        .child(covers.probe())
        .into_any_element()
}
