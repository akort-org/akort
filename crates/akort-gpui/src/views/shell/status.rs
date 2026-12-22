//! The bottom status strip and its update pill.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{
    DesktopSession, DetailsSubView, EnvTab, ManagementView, PanelTab, RoutingTab,
};
use crate::theme::{self, AgentState, radius};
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

/// Totals behind the usage readout; `None` until a sample reports tokens or cost.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusUsage {
    tokens: String,
    cached_pct: u32,
    cost: String,
}

fn status_usage(snapshot: &akort_client::StoreSnapshot) -> Option<StatusUsage> {
    let (mut input, mut cached, mut output, mut cost_micros) = (0u64, 0u64, 0u64, 0u64);
    for sample in snapshot.usage_samples.values() {
        input = input.saturating_add(sample.input_tokens);
        cached = cached.saturating_add(sample.cached_tokens);
        output = output.saturating_add(sample.output_tokens);
        cost_micros = cost_micros.saturating_add(sample.cost_micros.unwrap_or(0));
    }
    let total = input.saturating_add(cached).saturating_add(output);
    if total == 0 && cost_micros == 0 {
        return None;
    }
    let tokens = if total >= 1_000_000 {
        format!("{:.2}M", total as f64 / 1_000_000.0)
    } else if total >= 1_000 {
        format!("{:.1}k", total as f64 / 1_000.0)
    } else {
        total.to_string()
    };
    Some(StatusUsage {
        tokens,
        cached_pct: (cached as f64 / total.max(1) as f64 * 100.0).round() as u32,
        cost: format!("${:.2}", cost_micros as f64 / 1_000_000.0),
    })
}

/// Words are sans and numbers are mono throughout the strip.
fn word(text: impl Into<SharedString>, bump: f32) -> gpui::Div {
    components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, text)
}

fn number(text: impl Into<SharedString>, bump: f32) -> gpui::Div {
    components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, text)
}

fn separator(bump: f32) -> gpui::Div {
    components::text(theme::size::TRAY_LABEL + bump, theme::DISABLED, "·")
}

fn strip_button(id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(6.0))
        .h(px(22.0))
        .px(px(6.0))
        .rounded(px(radius::CHIP))
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
}

pub(super) fn render_status(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    crate::views::scale_counters::rendered(crate::views::scale_counters::Region::Status);
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let host = snapshot.environments.get(&snapshot.environment_id);
    let (label, dot) = if host.is_some_and(|e| e.stale_since.is_some()) {
        ("Unreachable", theme::RECONNECT)
    } else {
        ("Connected", AgentState::Running.color())
    };
    let mut connection = strip_button("status-env")
        .child(div().flex_none().size(px(7.0)).rounded_full().bg(dot))
        .child(word(label, bump));
    if let Some(name) = host.map(|e| e.name.trim()).filter(|name| !name.is_empty()) {
        connection = connection
            .child(separator(bump))
            .child(word(name.to_owned(), bump));
    }
    if let Some(ms) = host.and_then(|e| e.latency_ms).filter(|ms| *ms > 0) {
        connection = connection
            .child(separator(bump))
            .child(number(format!("{ms}ms"), bump));
    }

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .gap(px(8.0))
        .child(
            connection
                .tooltip(components::text_tooltip("Open environments"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Environments(EnvTab::Machines)), cx);
                })),
        )
        .child(
            strip_button("status-resources")
                .child(word("Resources", bump))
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
                .child(
                    components::text(
                        theme::size::TRAY_LABEL + bump,
                        theme::ACCENT,
                        notice.clone(),
                    )
                    .truncate(),
                ),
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
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    pill.color,
                    pill.label,
                ))
                .tooltip(components::text_tooltip("Open Settings → Updates"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    open_update_settings(s, cx);
                })),
        );
    }

    let mut usage = strip_button("status-usage");
    usage = match status_usage(snapshot) {
        Some(u) => usage
            .child(number(u.tokens, bump))
            .child(word("tokens", bump))
            .child(separator(bump))
            .child(number(format!("{}%", u.cached_pct), bump))
            .child(word("cached", bump))
            .child(separator(bump))
            .child(number(u.cost, bump)),
        None => usage.child(word("Usage", bump)),
    };
    right = right.child(
        usage
            .tooltip(components::text_tooltip("Open usage"))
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
                .rounded(px(radius::CHIP))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::HAIRLINE)
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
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
