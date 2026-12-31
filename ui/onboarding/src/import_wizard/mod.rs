mod detect;
mod discovery;
mod discovery_card;
mod history_detail;
mod history_drawer;
mod items;
mod model;
mod scan;
mod state;
mod workspace_card;
mod workspace_data;
mod workspace_grid;
mod workspace_ops;

#[cfg(test)]
mod scratch_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod worktree_tests;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::theme::{self, AgentState, Token};
use akort_ui_session::session::{DesktopSession, OnboardingBatchPhase};

pub use detect::{DetectedImportSource, DetectedLocalRepo, shorten_home_path};
pub(crate) use discovery::drive_discovery;
pub use discovery::{DiscoveryProgress, DiscoverySource, DiscoveryStatus};
pub(crate) use discovery_card::DISCOVERY_COPY;
pub use items::{
    ImportCapReason, ImportItemGroup, ImportPreviewCounts, SkippedCapSummary,
    classify_import_item_group, compute_selected_item_ids, is_mcp_definition_item,
    item_skip_reason_label, parse_skipped_cap_summary, should_show_disabled_mcp_notice,
    summarize_import_preview,
};
pub use model::{
    DISABLED_MCP_INERT_COPY_NOTICE, ImportSourceKind, ImportWizardActions,
    available_import_actions, build_import_source_ref, import_item_disposition_label,
    import_status_presentation, openable_mission_id, resolve_selected_manifest_id,
};
pub use state::{set_keep_older_history_background, set_selected_workspace_paths};
pub use workspace_data::{
    WorkspacePickerOptions, WorkspacePickerSummary, add_manual_folder_path,
    discover_workspaces_from_session, workspace_picker_summary,
};
pub use workspace_grid::render_workspace_picker;
pub use workspace_ops::{
    build_workspace_import_plan, history_failure_messages, history_import_status_copy,
    opening_workspaces_copy, trigger_workspace_import, trigger_workspace_import_with_advance,
};

pub(super) const BG_SIDEBAR: Token = Token(0x0D0E12);
pub(super) const BG_CARD: Token = Token(0x13151B);
pub(super) const BG_ELEVATED: Token = Token(0x181B23);
pub(super) const BG_TONAL: Token = Token(0x1E222D);
pub(super) const BG_SELECTED_TINT: Token = Token(0x17233D);
pub(super) const BORDER_HAIRLINE: Token = Token(0x1B1E28);
pub(super) const BORDER_CARD: Token = Token(0x282E3D);
pub(super) const BORDER_PRIMARY: Token = Token(0x4B7BF5);
pub(super) const TEXT_INK: Token = Token(0xF4F5F8);
pub(super) const TEXT_BODY: Token = Token(0xD5D9E4);
pub(super) const TEXT_MUTED: Token = Token(0x9FA7B8);
pub(super) const TEXT_TERTIARY: Token = Token(0x8D96AA);
pub(super) const BRAND_PRIMARY: Token = Token(0x3064E8);
pub(super) const STATE_RUNNING: Token = Token(0x6EE7B7);
pub(super) const STATUS_POSITIVE: Token = Token(0x11342C);
pub(super) const STATUS_BLUE: Token = Token(0x162B4D);
pub(super) const STATUS_WARN: Token = Token(0x2E2311);

pub(super) fn badge_chip(label: impl Into<SharedString>, bg: Token, fg: Token, bump: f32) -> Div {
    div()
        .flex_none()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(bg)
        .font_family(theme::FONT_MONO)
        .text_size(theme::type_px(theme::size::MONO_COUNTER, bump))
        .text_color(fg)
        .child(label.into())
}

pub(super) fn notice_banner(text: impl Into<SharedString>, warn: bool, bump: f32) -> Div {
    let (bg, fg, icon) = if warn {
        (STATUS_WARN, AgentState::NeedsYou.color(), "triangle")
    } else {
        (STATUS_BLUE, theme::ACCENT, "info")
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .min_w_0()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(fg)
        .child(
            div()
                .flex_shrink_0()
                .child(components::icon(icon, 12.0, fg)),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, fg, text.into())
                .flex_1()
                .min_w_0(),
        )
}

pub(super) fn action_banner(text: String, ok: bool, bump: f32) -> Div {
    let (bg, fg, icon) = if ok {
        (STATUS_POSITIVE, STATE_RUNNING, "circle-check")
    } else {
        (theme::STATUS_RED, AgentState::Failed.color(), "circle-x")
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(6.0))
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(fg)
        .child(
            div()
                .flex_shrink_0()
                .child(components::icon(icon, 12.0, fg)),
        )
        .child(
            components::text(theme::size::CHROME_SMALL + bump, fg, text)
                .flex_1()
                .min_w_0(),
        )
}

pub fn render_import_wizard(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let (picker, summary) = render_workspace_picker(
        session,
        layout,
        WorkspacePickerOptions {
            show_primary_action: true,
            max_grid_height_px: 300.0,
            compact: false,
        },
        cx,
    );
    let drawer = history_drawer::render_history_drawer(session, bump, cx);

    let header = div()
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .min_w_0()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(4.0))
                .child(
                    components::text(18.0 + bump, TEXT_INK, "Choose your workspaces")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::text(
                    theme::size::CHROME + bump,
                    TEXT_MUTED,
                    "Akort merged repos found across T3 Code, Claude Code, and Codex — pick what to open now, or add any folder.",
                )),
        )
        .child(
            div()
                .id("import-wizard-refresh")
                .debug_selector(|| "import-wizard-refresh".to_owned())
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .h(px(30.0))
                .px(px(10.0))
                .gap(px(6.0))
                .rounded(px(8.0))
                .bg(BG_ELEVATED)
                .border_1()
                .border_color(BORDER_CARD)
                .map(|el| {
                    discovery_card::restart_control(el, BG_TONAL, summary.import_in_progress, cx)
                })
                .child(components::icon("rotate-cw", 12.0, TEXT_MUTED))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_BODY,
                    "Refresh",
                )),
        );

    let batch = &session.onboarding_workspaces_batch;
    let history_failures = history_failure_messages(&session.history_import);
    let history_failed_ids: Vec<String> =
        history_failures.iter().map(|(id, _)| id.clone()).collect();
    let mut error_parts = Vec::new();
    if batch.phase == OnboardingBatchPhase::Failed {
        if batch.errors.is_empty() {
            error_parts.push("Workspace open failed.".to_owned());
        } else {
            error_parts.extend(batch.errors.iter().cloned());
        }
    }
    error_parts.extend(history_failures.into_iter().map(|(_, msg)| msg));
    let error_msg = if !error_parts.is_empty() {
        Some(error_parts.join(" · "))
    } else {
        session.last_error.clone()
    };
    let error_banner: Option<AnyElement> = error_msg.map(|msg| {
        let selector = format!("import-wizard-errors:{msg}");
        action_banner(msg, false, bump)
            .debug_selector(move || selector)
            .when(!history_failed_ids.is_empty(), |el| {
                let retry_ids = history_failed_ids.clone();
                el.child(
                    div()
                        .id("import-wizard-history-retry")
                        .debug_selector(|| "import-wizard-history-retry".to_owned())
                        .flex_none()
                        .px(px(6.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(BG_TONAL))
                        .cursor_pointer()
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            for id in &retry_ids {
                                s.retry_history_import(id, cx);
                            }
                        }))
                        .child(
                            components::text(theme::size::CHROME_SMALL + bump, TEXT_INK, "Retry")
                                .font_weight(FontWeight::MEDIUM),
                        ),
                )
            })
            .into_any_element()
    });
    let status_banner: Option<AnyElement> = if batch.phase == OnboardingBatchPhase::Running {
        Some(
            notice_banner(
                opening_workspaces_copy(batch.completed, batch.total),
                false,
                bump,
            )
            .into_any_element(),
        )
    } else if let Some(history_status) = history_import_status_copy(&session.history_import) {
        let selector = format!("import-wizard-history-status:{history_status}");
        Some(
            notice_banner(history_status, false, bump)
                .debug_selector(move || selector)
                .into_any_element(),
        )
    } else {
        let opened = if batch.phase == OnboardingBatchPhase::Succeeded {
            batch.succeeded
        } else {
            0
        };
        let history_summary = session.history_import.summary();
        let history_ok = if history_summary.failed == 0 {
            history_summary.succeeded
        } else {
            0
        };
        let msg = match (opened, history_ok) {
            (o, h) if o > 0 && h > 0 => Some(format!(
                "Opened {o} workspace{} and imported {h} history source{}.",
                if o == 1 { "" } else { "s" },
                if h == 1 { "" } else { "s" }
            )),
            (o, _) if o > 0 => Some(format!(
                "Opened {o} workspace{}.",
                if o == 1 { "" } else { "s" }
            )),
            (_, h) if h > 0 => Some(format!(
                "Imported {h} history source{}.",
                if h == 1 { "" } else { "s" }
            )),
            _ => None,
        };
        msg.map(|text| action_banner(text, true, bump).into_any_element())
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .min_w_0()
        .bg(BG_CARD)
        .font_family(theme::FONT_SANS)
        .child(
            div()
                .id("import-wizard-scroll")
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(14.0))
                .p(px(18.0))
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .child(header)
                .children(error_banner)
                .children(status_banner)
                .child(picker)
                .child(drawer),
        )
        .into_any_element()
}
