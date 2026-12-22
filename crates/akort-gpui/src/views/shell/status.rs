//! The bottom status strip and its update pill.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{
    DesktopSession, DetailsSubView, EnvTab, ManagementView, PanelTab, RoutingTab,
};
use crate::theme::{self, AgentState};
use crate::v1;

use super::open_update_settings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePillModel {
    pub label: String,
    pub icon: &'static str,
    pub fill: theme::Token,
    pub color: theme::Token,
}

/// Projects daemon update status into the footer Update pill; hidden when idle/up-to-date.
pub fn footer_update_pill(status: Option<&v1::UpdateStatus>) -> Option<UpdatePillModel> {
    let status = status?;
    let phase = status
        .phase
        .and_then(|raw| v1::UpdatePhase::try_from(raw).ok())
        .unwrap_or(v1::UpdatePhase::Idle);
    let available_version = status
        .available
        .as_ref()
        .map(|c| c.version.trim())
        .filter(|v| !v.is_empty());
    let staged_version = status
        .staged
        .as_ref()
        .map(|c| c.version.trim())
        .filter(|v| !v.is_empty());
    match phase {
        v1::UpdatePhase::Idle | v1::UpdatePhase::Checking => None,
        v1::UpdatePhase::Available => Some(UpdatePillModel {
            label: available_version
                .map_or_else(|| "Update available".to_owned(), |v| format!("Update v{v}")),
            icon: "arrow-up",
            fill: theme::STATUS_BLUE,
            color: AgentState::Waiting.color(),
        }),
        v1::UpdatePhase::Staging => {
            let label = match status.progress.as_ref() {
                Some(p) if p.total_bytes > 0 => {
                    let pct = ((p.downloaded_bytes as f64 / p.total_bytes as f64) * 100.0)
                        .clamp(0.0, 100.0)
                        .round() as u32;
                    format!("Downloading {pct}%")
                }
                _ => "Downloading update".to_owned(),
            };
            Some(UpdatePillModel {
                label,
                icon: "arrow-up",
                fill: theme::STATUS_WARN,
                color: theme::RECONNECT,
            })
        }
        v1::UpdatePhase::Staged => Some(UpdatePillModel {
            label: staged_version.or(available_version).map_or_else(
                || "Update ready".to_owned(),
                |v| format!("Update ready · v{v}"),
            ),
            icon: "arrow-up",
            fill: theme::STATUS_PURPLE,
            color: theme::ACCENT,
        }),
        v1::UpdatePhase::Draining => Some(UpdatePillModel {
            label: "Draining for update".to_owned(),
            icon: "arrow-up",
            fill: theme::STATUS_WARN,
            color: theme::RECONNECT,
        }),
        v1::UpdatePhase::Applying => Some(UpdatePillModel {
            label: "Restarting to update".to_owned(),
            icon: "rotate-cw",
            fill: theme::STATUS_WARN,
            color: theme::RECONNECT,
        }),
        v1::UpdatePhase::RolledBack => Some(UpdatePillModel {
            label: "Update rolled back".to_owned(),
            icon: "circle-x",
            fill: theme::STATUS_RED,
            color: theme::DANGER,
        }),
        v1::UpdatePhase::Failed => Some(UpdatePillModel {
            label: "Update failed".to_owned(),
            icon: "circle-x",
            fill: theme::STATUS_RED,
            color: theme::DANGER,
        }),
    }
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M tok", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

fn format_status_usage(snapshot: &akort_client::StoreSnapshot) -> String {
    if snapshot.usage_samples.is_empty() {
        return "Usage".to_owned();
    }
    let mut input = 0u64;
    let mut cached = 0u64;
    let mut output = 0u64;
    let mut cost_micros = 0u64;
    for sample in snapshot.usage_samples.values() {
        input = input.saturating_add(sample.input_tokens);
        cached = cached.saturating_add(sample.cached_tokens);
        output = output.saturating_add(sample.output_tokens);
        cost_micros = cost_micros.saturating_add(sample.cost_micros.unwrap_or(0));
    }
    let total = input.saturating_add(cached).saturating_add(output);
    if total == 0 && cost_micros == 0 {
        return "Usage".to_owned();
    }
    let cached_pct = if total > 0 {
        ((cached as f64 / total as f64) * 100.0).round() as u32
    } else {
        0
    };
    let cost_usd = cost_micros as f64 / 1_000_000.0;
    format!(
        "{} · {cached_pct}% cached · ${cost_usd:.2}",
        format_compact_tokens(total)
    )
}

pub(super) fn render_status(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let env_label = snapshot
        .environments
        .get(&snapshot.environment_id)
        .map(|e| e.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Local".to_owned());
    let latency = match snapshot
        .environments
        .get(&snapshot.environment_id)
        .and_then(|e| e.latency_ms)
    {
        Some(ms) if ms > 0 => format!("{ms} ms"),
        _ => "Local".to_owned(),
    };
    let connection_text = if session.dev_mode {
        format!("{env_label} · {latency}")
    } else if latency == "Local" {
        "Connected".to_owned()
    } else {
        format!("Connected · {latency}")
    };
    let size = theme::size::MONO_COUNTER + bump;

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .child(
            div()
                .id("status-env")
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .h(px(22.0))
                .px(px(6.0))
                .rounded(px(5.0))
                .hover(|s| s.bg(theme::RAISED))
                .cursor_pointer()
                .child(components::icon("wifi", 13.0, theme::MUTED))
                .child(components::mono(size, theme::MUTED, connection_text))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Environments(EnvTab::Machines)), cx);
                })),
        )
        .child(div().w(px(1.0)).h(px(12.0)).flex_none().bg(theme::LINE))
        .child(
            div()
                .id("status-resources")
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::HAIRLINE)
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .child(components::icon("cpu", 13.0, theme::MUTED))
                .child(components::mono(size, theme::BODY, "Resources"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.active_details = DetailsSubView::Resources;
                    s.set_tab(PanelTab::Details, cx);
                })),
        );

    if let Some(notice) = &session.status_notice {
        left = left.child(
            div()
                .id("status-notice")
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .cursor_pointer()
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.clear_status_notice(cx)))
                .child(components::mono(size, theme::ACCENT, notice.clone()).truncate()),
        );
    }

    let mut right = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(10.0));

    if let Some(pill) = footer_update_pill(session.update_status()) {
        right = right.child(
            div()
                .id("status-update-pill")
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .h(px(22.0))
                .px(px(8.0))
                .rounded_full()
                .bg(pill.fill)
                .border_1()
                .border_color(pill.color.alpha(0.35))
                .hover(|s| s.border_color(pill.color))
                .cursor_pointer()
                .child(components::icon(pill.icon, 12.0, pill.color))
                .child(components::mono(size, pill.color, pill.label))
                .tooltip(components::text_tooltip("Open Settings → Updates"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    open_update_settings(s, cx);
                })),
        );
    }

    right = right.child(
        div()
            .id("status-usage")
            .flex()
            .items_center()
            .h(px(22.0))
            .px(px(6.0))
            .rounded(px(5.0))
            .hover(|s| s.bg(theme::RAISED))
            .cursor_pointer()
            .child(components::mono(
                size,
                theme::MUTED,
                format_status_usage(snapshot),
            ))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.open_management(Some(ManagementView::Routing(RoutingTab::Usage)), cx);
            })),
    );

    if session.dev_mode {
        right = right.child(
            div()
                .flex()
                .items_center()
                .h(px(20.0))
                .px(px(7.0))
                .rounded(px(5.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::HAIRLINE)
                .child(components::mono(
                    size,
                    theme::TERTIARY,
                    session.backend_label.clone(),
                )),
        );
    }

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .size_full()
        .px(px(12.0))
        .bg(theme::NAV)
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .child(right)
        .into_any_element()
}
