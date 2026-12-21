use gpui::{
    ClickEvent, Context, Div, FontWeight, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{DesktopSession, ManagementView, OnboardingStep};
use crate::theme;
use crate::views::import_wizard::{
    WorkspacePickerOptions, render_workspace_picker, trigger_workspace_import,
};

use super::chrome::{
    TEXT_INK, TEXT_MUTED, footer_bar, ghost_link_btn, primary_cta_btn, secondary_btn,
};

pub(super) fn render_step_workspaces(
    session: &DesktopSession,
    layout: &LayoutRects,
    compact: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (picker, summary) = render_workspace_picker(
        session,
        layout,
        WorkspacePickerOptions {
            show_primary_action: false,
            max_grid_height_px: 332.0,
            compact,
        },
        cx,
    );

    let header = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            components::text(22.0 + bump, TEXT_INK, "Choose your workspaces")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::text(
            theme::size::CHROME + bump,
            TEXT_MUTED,
            "Akort merged repos found across T3 Code, Claude Code, and Codex — pick what to open now, or add any folder.",
        ));

    let count = summary.selected_count;
    let cta_label = if count > 0 {
        format!(
            "Continue with {count} repo{} →",
            if count == 1 { "" } else { "s" }
        )
    } else {
        "Continue →".to_owned()
    };

    let footer_left = secondary_btn("import-back", "← Back", bump)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.open_management(
                Some(ManagementView::Onboarding(OnboardingStep::Connect)),
                cx,
            );
        }))
        .into_any_element();

    let footer_right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(
            ghost_link_btn("onboard-workspaces-skip", "Skip for now", bump).on_click(cx.listener(
                |s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Stages)), cx);
                },
            )),
        )
        .child(
            primary_cta_btn("import-next", cta_label, true, bump).on_click(cx.listener(
                move |s, _: &ClickEvent, _, cx| {
                    if count > 0 {
                        trigger_workspace_import(s, cx);
                    }
                    s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Stages)), cx);
                },
            )),
        )
        .into_any_element();

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(14.0))
        .child(header)
        .child(picker)
        .child(div().flex_1())
        .child(footer_bar(footer_left, footer_right))
}
