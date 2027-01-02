//! The bottom status strip and its update pill.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::session::{
    DesktopSession, DetailsSubView, ManagementView, PanelTab, SettingsPage,
};
use akort_ui_settings::settings::WAITING_FOR_AGENTS;

use super::models::status::{Link, StatusModel};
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
            label: WAITING_FOR_AGENTS.to_owned(),
            icon: "arrow-up",
            fill: theme::STATUS_WARN,
            color: theme::RECONNECT,
        }),
        v1::UpdatePhase::Applying => Some(UpdatePillModel {
            label: "Installing update".to_owned(),
            icon: "rotate-cw",
            fill: theme::STATUS_WARN,
            color: theme::RECONNECT,
        }),
        v1::UpdatePhase::RolledBack => Some(UpdatePillModel {
            label: "Update undone".to_owned(),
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
        .debug_selector(move || id.to_owned())
}

fn strip_notice(id: &'static str, text: &str, bump: f32) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .min_w_0()
        .flex_1()
        .overflow_hidden()
        .cursor_pointer()
        .child(
            components::text(
                theme::size::TRAY_LABEL + bump,
                theme::ACCENT,
                text.to_owned(),
            )
            .truncate(),
        )
}

pub(super) fn render_status(
    model: &StatusModel,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    akort_ui_kit::scale_counters::rendered(akort_ui_kit::scale_counters::Region::Status);
    let bump = layout.type_bump;
    let (label, dot) = match model.link {
        Link::Connecting => ("Connecting…", theme::TERTIARY),
        Link::Connected => ("Connected", AgentState::Running.color()),
        Link::Lost => ("Not connected", theme::RECONNECT),
    };
    let mut connection = strip_button("status-env")
        .child(div().flex_none().size(px(7.0)).rounded_full().bg(dot))
        .child(word(label, bump).debug_selector(move || format!("status-link:{label}")));
    if let Some(name) = &model.host_name {
        connection = connection
            .child(separator(bump))
            .child(word(name.clone(), bump));
    }
    if let Some(ms) = model.latency_ms {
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
                .tooltip(components::text_tooltip("Open machines"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_settings(SettingsPage::Machines, cx);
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

    if let Some(notice) = &model.notice {
        left = left.child(
            strip_notice("status-notice", notice, bump)
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.clear_status_notice(cx))),
        );
    } else if let Some(notice) = &model.version_notice {
        left = left.child(
            strip_notice("status-version-notice", notice, bump)
                .tooltip(components::text_tooltip(notice.clone()))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| open_update_settings(s, cx))),
        );
    }

    let mut right = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(10.0));

    if let Some(pill) = &model.update {
        right = right.child(
            div()
                .id("status-update-pill")
                .debug_selector(|| "status-update-pill".to_owned())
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
                .hover({
                    let color = pill.color;
                    move |s| s.border_color(color)
                })
                .cursor_pointer()
                .child(components::icon(pill.icon, 12.0, pill.color))
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    pill.color,
                    pill.label.clone(),
                ))
                .tooltip(components::text_tooltip("Open Settings → Updates"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    open_update_settings(s, cx);
                })),
        );
    }

    let mut usage = strip_button("status-usage");
    usage = match &model.usage {
        Some(u) => usage
            .child(number(u.tokens.clone(), bump))
            .child(word("tokens", bump))
            .child(separator(bump))
            .child(number(format!("{}%", u.cached_pct), bump))
            .child(word("cached", bump))
            .child(separator(bump))
            .child(number(u.cost.clone(), bump)),
        None => usage.child(word("Usage", bump)),
    };
    right = right.child(
        usage
            .tooltip(components::text_tooltip("Open usage"))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.open_management(Some(ManagementView::Usage), cx);
            })),
    );

    if let Some(backend) = &model.backend {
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
                    backend.clone(),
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
