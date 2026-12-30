use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::import_wizard::{
    WorkspacePickerOptions, history_import_status_copy, opening_workspaces_copy,
    render_workspace_picker, trigger_workspace_import_with_advance,
};
use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::{
    DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingStep,
};

use super::chrome::{
    BG_SELECTED_TINT, BORDER_PRIMARY, STATUS_ERROR_BG, STATUS_ERROR_FG, TEXT_INK, footer_bar,
    ghost_link_btn,
};
use super::shell::{OnboardingStageGeometry, StepContent, step_head};

pub(super) fn render_step_workspaces(
    session: &DesktopSession,
    layout: &LayoutRects,
    geometry: OnboardingStageGeometry,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> StepContent {
    let (picker, summary) = render_workspace_picker(
        session,
        layout,
        WorkspacePickerOptions {
            show_primary_action: false,
            max_grid_height_px: geometry.workspace_grid_h(),
            compact: geometry.compact,
        },
        cx,
    );

    let batch = &session.onboarding_workspaces_batch;
    let running = batch.phase == OnboardingBatchPhase::Running;
    let batch_error = (batch.phase == OnboardingBatchPhase::Failed).then(|| {
        if batch.errors.is_empty() {
            "Workspace import failed. Review selection and retry.".to_owned()
        } else {
            batch.errors.join(" · ")
        }
    });
    let notice = session
        .status_notice
        .clone()
        .or_else(|| history_import_status_copy(&session.history_import));

    let header = step_head(
        "Choose your workspaces",
        "Akort merged repos found across T3 Code, Claude Code, and Codex — pick what to open now, or add any folder.",
        bump,
    );

    let count = summary.selected_count;
    let can_skip = !summary.scanning;
    let ready = !running && can_skip;
    let cta_label = if running {
        opening_workspaces_copy(batch.completed, batch.total)
    } else if summary.scanning {
        "Scanning…".to_owned()
    } else if count > 0 {
        format!(
            "Continue with {count} repo{} →",
            if count == 1 { "" } else { "s" }
        )
    } else {
        "Continue →".to_owned()
    };

    let footer_left = components::large_secondary_button("import-back", "← Back", bump)
        .debug_selector(|| "import-back".to_owned())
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
            ghost_link_btn("onboard-workspaces-skip", "Skip for now", can_skip, bump)
                .debug_selector(|| "onboard-workspaces-skip".to_owned())
                .when(can_skip, |el| {
                    el.on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.status_notice = None;
                        s.open_management(
                            Some(ManagementView::Onboarding(OnboardingStep::Launch)),
                            cx,
                        );
                    }))
                }),
        )
        .child(
            components::large_primary_button("import-next", cta_label, ready, bump)
                .debug_selector(|| "import-next".to_owned())
                .when(ready, |el| {
                    el.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.status_notice = None;
                        trigger_workspace_import_with_advance(s, Some(OnboardingStep::Launch), cx);
                    }))
                }),
        )
        .into_any_element();

    let body = div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(14.0))
        .when_some(notice, |el, msg| {
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(BG_SELECTED_TINT)
                    .border_1()
                    .border_color(BORDER_PRIMARY)
                    .child(components::icon("info", 13.0, TEXT_INK))
                    .child(
                        components::text(11.5 + bump, TEXT_INK, msg)
                            .flex_1()
                            .min_w_0(),
                    ),
            )
        })
        .when_some(batch_error, |el, msg| {
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(STATUS_ERROR_BG)
                    .border_1()
                    .border_color(STATUS_ERROR_FG)
                    .child(components::icon("circle-x", 13.0, STATUS_ERROR_FG))
                    .child(
                        components::text(11.5 + bump, STATUS_ERROR_FG, msg)
                            .flex_1()
                            .min_w_0(),
                    ),
            )
        })
        .child(picker);
    StepContent {
        head: header,
        body,
        foot: footer_bar(footer_left, footer_right),
        scroll_id: Some("onboarding-scroll"),
    }
}
