mod detect;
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
mod tests;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, OnboardingBatchPhase};
use crate::theme::{self, AgentState, Token};
use crate::v1;

pub use detect::{
    DetectedImportSource, DetectedLocalRepo, detect_local_git_repos, detect_local_sources,
    shorten_home_path,
};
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
    step_pill_active,
};
pub(crate) use scan::ensure_discovery_scan;
pub use state::{
    reset_import_wizard_ui_state, set_keep_older_history_background, set_selected_workspace_paths,
};
pub use workspace_data::{
    WorkspacePickerOptions, WorkspacePickerSummary, add_manual_folder_path,
    discover_workspaces_from_session, workspace_picker_summary,
};
pub use workspace_grid::render_workspace_picker;
pub use workspace_ops::{
    build_workspace_import_ops, trigger_workspace_import, trigger_workspace_import_with_advance,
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
pub(super) const BRAND_INDIGO: Token = Token(0x6366F1);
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

pub(super) fn checkbox_box(checked: bool) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(15.0))
        .rounded(px(4.0))
        .bg(if checked { BRAND_INDIGO } else { BG_SIDEBAR })
        .border_1()
        .border_color(if checked { BRAND_INDIGO } else { BORDER_CARD })
        .text_size(px(10.0))
        .font_weight(FontWeight::BOLD)
        .text_color(theme::ON_PRIMARY)
        .when(checked, |box_el| box_el.child("✓"))
}

pub fn render_import_wizard(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let (picker, _summary) = render_workspace_picker(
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
    let session_id = cx.entity_id();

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
                .hover(|s| s.bg(BG_TONAL))
                .cursor_pointer()
                .child(components::icon("rotate-cw", 12.0, TEXT_MUTED))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_BODY,
                    "Refresh",
                ))
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    state::invalidate_discovery_caches(session_id);
                    session.refresh_imports(cx);
                    let refs: Vec<v1::Ref> = session
                        .import_manifests()
                        .into_iter()
                        .filter_map(|m| m.r#ref.clone())
                        .collect();
                    for m_ref in refs {
                        session.refresh_import_items(m_ref, cx);
                    }
                    cx.notify();
                })),
        );

    let batch = &session.onboarding_workspaces_batch;
    let error_banner: Option<AnyElement> = if batch.phase == OnboardingBatchPhase::Failed {
        let msg = if batch.errors.is_empty() {
            "Workspace import failed.".to_owned()
        } else {
            batch.errors.join(" · ")
        };
        Some(action_banner(msg, false, bump).into_any_element())
    } else {
        session
            .last_error
            .as_ref()
            .map(|msg| action_banner(msg.clone(), false, bump).into_any_element())
    };
    let status_banner: Option<AnyElement> = match batch.phase {
        OnboardingBatchPhase::Running => Some(
            notice_banner(
                format!(
                    "Importing workspaces ({}/{})…",
                    batch.completed, batch.total
                ),
                false,
                bump,
            )
            .into_any_element(),
        ),
        OnboardingBatchPhase::Succeeded if batch.succeeded > 0 => Some(
            action_banner(
                format!(
                    "Imported {} workspace operation{} cleanly.",
                    batch.succeeded,
                    if batch.succeeded == 1 { "" } else { "s" }
                ),
                true,
                bump,
            )
            .into_any_element(),
        ),
        _ => None,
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
