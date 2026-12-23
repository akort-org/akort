use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::{DesktopSession, ManagementView, OnboardingStep};
use crate::theme;

use super::chrome::{
    BG_ELEVATED, BG_SELECTED_TINT, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_HAIRLINE,
    BORDER_PRIMARY, STATE_RUNNING, STATUS_POSITIVE, STATUS_POSITIVE_BORDER, TEXT_BODY, TEXT_INK,
    TEXT_MUTED, TEXT_TERTIARY, checkbox_box, footer_bar, ghost_link_btn, primary_cta_btn,
    secondary_btn,
};
use super::state::{
    WORKFLOW_STAGES, WorkflowMode, sync_workflow_to_session, toggle_workflow_stage, ui_state,
};

struct WorkflowCardSpec {
    id: &'static str,
    mode: WorkflowMode,
    icon_name: &'static str,
    title: &'static str,
    badge: Option<&'static str>,
    description: &'static str,
}

fn render_workflow_card(
    spec: WorkflowCardSpec,
    selected: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let WorkflowCardSpec {
        id,
        mode,
        icon_name,
        title,
        badge,
        description,
    } = spec;
    div().flex_1().min_w_0().child(
        div()
            .id(id)
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(18.0))
            .h_full()
            .rounded(px(12.0))
            .bg(if selected {
                BG_SELECTED_TINT
            } else {
                BG_ELEVATED
            })
            .border_1()
            .border_color(if selected {
                BORDER_PRIMARY
            } else {
                BORDER_CARD
            })
            .hover(|s| s.bg(if selected { BG_SELECTED_TINT } else { BG_TONAL }))
            .cursor_pointer()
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
                            .gap(px(8.0))
                            .child(components::icon(
                                icon_name,
                                15.0,
                                if selected { TEXT_INK } else { TEXT_MUTED },
                            ))
                            .child(
                                components::text(14.5 + bump, TEXT_INK, title)
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .when_some(badge, |el, text| {
                                el.child(
                                    div()
                                        .px(px(8.0))
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(STATUS_POSITIVE)
                                        .border_1()
                                        .border_color(STATUS_POSITIVE_BORDER)
                                        .child(components::mono(10.5 + bump, STATE_RUNNING, text)),
                                )
                            }),
                    )
                    .child(checkbox_box(selected)),
            )
            .child(components::text(
                theme::size::CHROME + bump,
                TEXT_MUTED,
                description,
            ))
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                ui_state().lock().workflow_mode = mode;
                sync_workflow_to_session(session, cx);
            })),
    )
}

pub(super) fn render_step_workflow(
    narrow: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (mode, enabled) = {
        let st = ui_state().lock();
        (st.workflow_mode, st.enabled_stages)
    };
    let enabled_count = enabled.iter().filter(|&&b| b).count();
    let active_sequence = WORKFLOW_STAGES
        .iter()
        .enumerate()
        .filter_map(|(idx, spec)| enabled[idx].then_some(spec.name))
        .collect::<Vec<_>>()
        .join(" → ");

    let header = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            components::text(22.0 + bump, TEXT_INK, "Choose your workflow")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::text(
            theme::size::CHROME + bump,
            TEXT_MUTED,
            "Pick how Akort starts new threads — you can switch anytime.",
        ));

    let mode_cards = div()
        .flex()
        .when(narrow, |el| el.flex_col())
        .when(!narrow, |el| el.flex_row())
        .gap(px(12.0))
        .w_full()
        .child(render_workflow_card(
            WorkflowCardSpec {
                id: "onboard-workflow-direct",
                mode: WorkflowMode::Direct,
                icon_name: "zap",
                title: "Direct",
                badge: None,
                description: "Fast single-agent chat for quick edits, debugging, and focused tasks.",
            },
            mode == WorkflowMode::Direct,
            bump,
            cx,
        ))
        .child(render_workflow_card(
            WorkflowCardSpec {
                id: "onboard-workflow-orchestration",
                mode: WorkflowMode::OrchestrationFirst,
                icon_name: "workflow",
                title: "Orchestration-first",
                badge: Some("Recommended"),
                description: "Lead coordinates parallel workers, verification, and cross-family review.",
            },
            mode == WorkflowMode::OrchestrationFirst,
            bump,
            cx,
        ));

    let mut pills = div().flex().flex_row().flex_wrap().gap(px(8.0));
    for (idx, spec) in WORKFLOW_STAGES.iter().enumerate() {
        let is_on = enabled[idx];
        pills = pills.child(
            div()
                .id(SharedString::from(format!("stage-pill-{}", spec.name)))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .h(px(34.0))
                .px(px(12.0))
                .rounded_full()
                .bg(if is_on { BG_SELECTED_TINT } else { BG_ELEVATED })
                .border_1()
                .border_color(if is_on { BORDER_PRIMARY } else { BORDER_CARD })
                .hover(|s| s.bg(if is_on { BG_SELECTED_TINT } else { BG_TONAL }))
                .cursor_pointer()
                .child(components::icon(
                    spec.icon,
                    12.0,
                    if is_on { TEXT_INK } else { TEXT_TERTIARY },
                ))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        if is_on { TEXT_INK } else { TEXT_MUTED },
                        spec.name,
                    )
                    .font_weight(if is_on {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    }),
                )
                .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                    toggle_workflow_stage(idx);
                    sync_workflow_to_session(session, cx);
                })),
        );
    }

    let stages_panel = div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(16.0))
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    components::text(11.0 + bump, TEXT_TERTIARY, "DEFAULT STAGES")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    div()
                        .id("stages-restore")
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .hover(|s| s.bg(BG_ELEVATED))
                        .cursor_pointer()
                        .child(components::text(
                            11.5 + bump,
                            TEXT_MUTED,
                            "Restore defaults",
                        ))
                        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
                            ui_state().lock().enabled_stages = [true; 6];
                            sync_workflow_to_session(session, cx);
                        })),
                ),
        )
        .child(pills)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pt(px(10.0))
                .border_t_1()
                .border_color(BORDER_HAIRLINE)
                .child(components::mono(11.5 + bump, TEXT_BODY, active_sequence))
                .child(components::mono(
                    11.0 + bump,
                    TEXT_TERTIARY,
                    if enabled_count == 1 {
                        "1 / 6 · min 1".to_owned()
                    } else {
                        format!("{enabled_count} / 6 enabled")
                    },
                )),
        );

    let footer_left = secondary_btn("stages-back", "← Back", bump)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.open_management(
                Some(ManagementView::Onboarding(OnboardingStep::Project)),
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
            ghost_link_btn("onboard-workflow-skip", "Skip for now", bump).on_click(cx.listener(
                |s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Launch)), cx);
                },
            )),
        )
        .child(
            primary_cta_btn("stages-next", "Continue to start →", true, bump).on_click(
                cx.listener(|s, _: &ClickEvent, _, cx| {
                    sync_workflow_to_session(s, cx);
                    s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Launch)), cx);
                }),
            ),
        )
        .into_any_element();

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(16.0))
        .child(header)
        .child(mode_cards)
        .child(stages_panel)
        .child(div().flex_1())
        .child(footer_bar(footer_left, footer_right))
}
