//! What the workspace picker shows while discovery runs, and what it says when a source failed.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState, Token};
use akort_ui_session::session::DesktopSession;

use super::discovery::{DiscoveryProgress, DiscoverySource, DiscoveryStatus, restart_discovery};
use super::workspace_data::WorkspacePickerSummary;
use super::{
    BG_SIDEBAR, BG_TONAL, BORDER_CARD, STATE_RUNNING, TEXT_BODY, TEXT_INK, TEXT_MUTED,
    TEXT_TERTIARY, notice_banner,
};

/// Height of the container's header and of its footer.
pub(super) const CONTAINER_BAR_H: f32 = 36.0;
const HEADING: &str = "Scanning your workspaces…";
const MAY_BE_MISSING: &str = "Some workspaces may be missing from this list.";
const TRY_AGAIN: &str = "Try again";

pub(crate) const DISCOVERY_COPY: [&str; 8] = [
    HEADING,
    status_word(DiscoveryStatus::Pending),
    status_word(DiscoveryStatus::Scanning),
    status_word(DiscoveryStatus::Done),
    status_word(DiscoveryStatus::NotFound),
    status_word(DiscoveryStatus::Failed),
    MAY_BE_MISSING,
    TRY_AGAIN,
];

const fn status_word(status: DiscoveryStatus) -> &'static str {
    match status {
        DiscoveryStatus::Pending => "Waiting",
        DiscoveryStatus::Scanning => "Scanning",
        DiscoveryStatus::Done => "Checked",
        DiscoveryStatus::NotFound => "Not found",
        DiscoveryStatus::Failed => "Couldn't check",
    }
}

pub(super) fn status_icon(status: DiscoveryStatus) -> (&'static str, Token) {
    match status {
        DiscoveryStatus::Pending => ("clock", TEXT_TERTIARY),
        DiscoveryStatus::Scanning => ("loader", theme::ACCENT),
        DiscoveryStatus::Done => ("circle-check", STATE_RUNNING),
        DiscoveryStatus::NotFound => ("minus", TEXT_MUTED),
        DiscoveryStatus::Failed => ("triangle", AgentState::NeedsYou.color()),
    }
}

/// The box around the grid, and around the scanning view that stands in for it.
pub(super) fn picker_container() -> Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .debug_selector(|| "workspace-picker-container".to_owned())
}

/// Height of the container around a grid that fills `max_grid_h`, borders included.
pub(super) fn full_container_h(max_grid_h: f32) -> f32 {
    max_grid_h + 2.0 * CONTAINER_BAR_H + 2.0
}

fn source_row(source: &DiscoverySource, bump: f32) -> Div {
    let DiscoverySource { label, status } = *source;
    let (icon, color) = status_icon(status);
    let word = status_word(status);
    let icon = match status {
        DiscoveryStatus::Scanning => {
            components::running_icon(label, 13.0, color).into_any_element()
        }
        _ => components::icon(icon, 13.0, color).into_any_element(),
    };
    div()
        .debug_selector(move || format!("workspace-scan-source:{label}"))
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .min_w_0()
        .h(px(22.0 + bump))
        .gap(px(8.0))
        .child(icon)
        .child(
            components::text(theme::size::CHROME + bump, TEXT_BODY, label)
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, color, word)
                .debug_selector(move || format!("workspace-scan-status:{label}:{word}"))
                .flex_none(),
        )
}

pub(super) fn render_discovery_card(
    discovery: &DiscoveryProgress,
    max_grid_h: f32,
    bump: f32,
) -> Div {
    let checked = format!(
        "{} of {} sources checked",
        discovery.checked_sources(),
        discovery.sources.len()
    );
    let selector = format!("workspace-scan-checked:{checked}");
    let body = div()
        .debug_selector(|| "workspace-picker-scanning".to_owned())
        .flex()
        .flex_col()
        .w_full()
        .max_w(px(420.0))
        .px(px(16.0))
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::NODE_TITLE + bump, TEXT_INK, HEADING)
                        .line_height(px(20.0 + bump))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, TEXT_MUTED, checked)
                        .debug_selector(move || selector)
                        .line_height(px(16.0 + bump)),
                ),
        )
        .child(
            div()
                .debug_selector(|| "workspace-picker-scan-bar".to_owned())
                .flex_none()
                .child(components::progress_bar(
                    discovery.fraction(),
                    theme::ACCENT,
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(discovery.sources.iter().map(|s| source_row(s, bump))),
        );
    picker_container()
        .items_center()
        .justify_center()
        .h(px(full_container_h(max_grid_h)))
        .child(body)
}

/// "A", "A and B" or "A, B and C".
pub(super) fn join_labels(labels: &[&str]) -> String {
    match labels {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// Makes `control` run discovery again, except while an import batch works on what discovery found.
pub(super) fn restart_control(
    control: Stateful<Div>,
    hover_bg: Token,
    import_in_progress: bool,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    control.map(|el| match import_in_progress {
        true => el.opacity(0.5),
        false => el
            .hover(move |s| s.bg(hover_bg))
            .cursor_pointer()
            .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                restart_discovery(session, cx);
            })),
    })
}

/// Names what could not be checked, with a way to run discovery again.
pub(super) fn render_failure_notice(
    summary: &WorkspacePickerSummary,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let failed = summary.discovery.failed_labels();
    if failed.is_empty() {
        return None;
    }
    let text = format!("Couldn't check {}. {MAY_BE_MISSING}", join_labels(&failed));
    let selector = format!("workspace-picker-failed:{}", failed.join(","));
    let retry = div()
        .id("workspace-picker-retry")
        .debug_selector(|| "workspace-picker-retry".to_owned())
        .flex_none()
        .px(px(6.0))
        .rounded(px(4.0))
        .map(|el| restart_control(el, BG_TONAL, summary.import_in_progress, cx))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, TEXT_INK, TRY_AGAIN)
                .font_weight(FontWeight::MEDIUM),
        );
    let notice = div()
        .debug_selector(move || selector)
        .flex_none()
        .px(px(12.0))
        .pt(px(12.0))
        .child(notice_banner(text, true, bump).child(retry));
    Some(notice.into_any_element())
}

#[cfg(test)]
#[path = "discovery_card_tests.rs"]
mod tests;
