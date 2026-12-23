use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::{DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingStep};
use crate::theme;

use super::catalog::OnboardingProviderSummary;
use super::catalog_ops::{
    filtered_provider_indices, import_selected_onboarding_accounts_with_advance,
    validate_selected_accounts,
};
use super::chrome::{
    BG_ELEVATED, BG_SELECTED_TINT, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_HAIRLINE,
    BORDER_PRIMARY, STATE_RUNNING, STATUS_ERROR_BG, STATUS_ERROR_FG, STATUS_POSITIVE,
    STATUS_POSITIVE_BORDER, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY, footer_bar, ghost_link_btn,
    primary_cta_btn,
};
use super::custom_v1_form::render_custom_v1_form;
use super::probe::CHECKING_PROVIDERS_COPY;
use super::provider_row::render_provider_row;
use super::state::{ProviderFilter, provider_search_input, ui_state};

fn filter_pill(
    id: &'static str,
    label: String,
    active: bool,
    filter: ProviderFilter,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    div().child(
        div()
            .id(id)
            .flex()
            .items_center()
            .h(px(26.0))
            .px(px(11.0))
            .rounded_full()
            .bg(if active {
                BG_SELECTED_TINT
            } else {
                BG_ELEVATED
            })
            .border_1()
            .border_color(if active { BORDER_PRIMARY } else { BORDER_CARD })
            .hover(|s| s.bg(if active { BG_SELECTED_TINT } else { BG_TONAL }))
            .cursor_pointer()
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    if active { TEXT_INK } else { TEXT_MUTED },
                    label,
                )
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                }),
            )
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                ui_state().lock().provider_filter = filter;
                cx.notify();
            })),
    )
}

pub(super) fn render_step_providers(
    session: &DesktopSession,
    summary: &OnboardingProviderSummary,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let batch = &session.onboarding_accounts_batch;
    let running = batch.phase == OnboardingBatchPhase::Running;
    let batch_error = (batch.phase == OnboardingBatchPhase::Failed).then(|| {
        if batch.errors.is_empty() {
            "Account import failed. Fix the selection and retry.".to_owned()
        } else {
            batch.errors.join(" · ")
        }
    });
    let (providers, filter, query, editing_sub, custom_open, custom_err) = {
        let st = ui_state().lock();
        (
            st.providers.clone(),
            st.provider_filter,
            st.provider_search_query.clone(),
            st.editing_sub.clone(),
            st.custom_v1_open,
            st.custom_v1_error.clone(),
        )
    };
    let search_in = provider_search_input(summary.total_providers, cx);
    let indices = filtered_provider_indices(&providers, filter, &query);
    let validation = validate_selected_accounts(&providers);

    let header = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(px(10.0))
                .child(
                    components::text(22.0 + bump, TEXT_INK, "Connect your AI harnesses")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(26.0))
                        .px(px(10.0))
                        .rounded_full()
                        .bg(STATUS_POSITIVE)
                        .border_1()
                        .border_color(STATUS_POSITIVE_BORDER)
                        .child(div().size(px(6.0)).rounded_full().bg(STATE_RUNNING))
                        .child(components::mono(
                            11.5 + bump,
                            STATE_RUNNING,
                            if summary.checking {
                                "Checking…".to_owned()
                            } else {
                                format!(
                                    "{} named · {} providers",
                                    summary.named_accounts, summary.checked_providers
                                )
                            },
                        )),
                ),
        )
        .child(components::text(
            theme::size::CHROME + bump,
            TEXT_MUTED,
            "Import detected logins or add multiple named subscriptions — each lives in ~/.akort/accounts/<provider>/<name>.",
        ));

    let counted = |label: &str, count: usize| {
        if summary.checking {
            label.to_owned()
        } else {
            format!("{label} ({count})")
        }
    };
    let toolbar = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(10.0))
        .bg(BG_ELEVATED)
        .border_b_1()
        .border_color(BORDER_HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_1()
                        .min_w_0()
                        .h(px(34.0))
                        .px(px(10.0))
                        .gap(px(8.0))
                        .rounded(px(8.0))
                        .bg(BG_SIDEBAR)
                        .border_1()
                        .border_color(BORDER_CARD)
                        .child(components::icon("search", 13.0, TEXT_TERTIARY))
                        .child(div().flex_1().min_w_0().child(search_in)),
                )
                .child(
                    div()
                        .id("onboard-custom-v1-toggle")
                        .flex()
                        .items_center()
                        .flex_none()
                        .h(px(34.0))
                        .px(px(12.0))
                        .rounded(px(8.0))
                        .bg(if custom_open {
                            BG_SELECTED_TINT
                        } else {
                            BG_SIDEBAR
                        })
                        .border_1()
                        .border_color(if custom_open {
                            BORDER_PRIMARY
                        } else {
                            BORDER_CARD
                        })
                        .hover(|s| s.bg(BG_TONAL))
                        .cursor_pointer()
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                TEXT_INK,
                                "+ Custom /v1",
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            st.custom_v1_open = !st.custom_v1_open;
                            st.custom_v1_error = None;
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(filter_pill(
                            "onboard-filter-all",
                            format!("All ({})", summary.total_providers),
                            filter == ProviderFilter::All,
                            ProviderFilter::All,
                            bump,
                            cx,
                        ))
                        .child(filter_pill(
                            "onboard-filter-detected",
                            counted("Detected", summary.detected_providers),
                            filter == ProviderFilter::Detected,
                            ProviderFilter::Detected,
                            bump,
                            cx,
                        ))
                        .child(filter_pill(
                            "onboard-filter-other",
                            counted("Other", summary.other_providers),
                            filter == ProviderFilter::Other,
                            ProviderFilter::Other,
                            bump,
                            cx,
                        )),
                )
                .child(components::mono(
                    11.0 + bump,
                    TEXT_TERTIARY,
                    if summary.checking {
                        "Checking…".to_owned()
                    } else {
                        format!("Showing {} of {}", indices.len(), summary.total_providers)
                    },
                )),
        );

    let mut list = div()
        .id("onboarding-providers-list")
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(7.0))
        .px(px(10.0))
        .py(px(8.0))
        .max_h(px(452.0))
        .overflow_y_scroll();

    if indices.is_empty() {
        list = list.child(
            div()
                .py(px(28.0))
                .flex()
                .justify_center()
                .when(summary.checking, |el| {
                    el.debug_selector(|| "onboarding-providers-checking".to_owned())
                })
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_MUTED,
                    if summary.checking {
                        CHECKING_PROVIDERS_COPY
                    } else {
                        "No providers match your filter."
                    },
                )),
        );
    } else {
        for idx in &indices {
            list = list.child(render_provider_row(
                &providers[*idx],
                editing_sub.as_ref(),
                bump,
                cx,
            ));
        }
    }

    let overflow_hint = if summary.checking {
        CHECKING_PROVIDERS_COPY.to_owned()
    } else if summary.other_providers > 0 {
        format!(
            "+ {} more providers (Kiro, OpenRouter, LM Studio, Bedrock...) — scroll or filter",
            summary.other_providers
        )
    } else {
        "All configured providers shown above".to_owned()
    };

    let panel = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .child(toolbar)
        .when(custom_open, |el| {
            el.child(render_custom_v1_form(custom_err, bump, cx))
        })
        .child(list)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(36.0))
                .px(px(14.0))
                .border_t_1()
                .border_color(BORDER_HAIRLINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(components::icon("arrow-down", 12.0, TEXT_TERTIARY))
                        .child(
                            components::text(11.5 + bump, TEXT_TERTIARY, overflow_hint)
                                .overflow_hidden(),
                        ),
                )
                .child(
                    components::mono(
                        11.0 + bump,
                        TEXT_TERTIARY,
                        format!("{} total", summary.total_providers),
                    )
                    .flex_shrink_0(),
                ),
        );

    let (footer_left, can_submit, cta_label) = if running {
        let progress = format!("Importing accounts ({}/{})…", batch.completed, batch.total);
        (
            components::mono(11.5 + bump, TEXT_MUTED, progress.clone()).into_any_element(),
            false,
            progress,
        )
    } else if summary.checking {
        (
            components::mono(11.5 + bump, TEXT_TERTIARY, CHECKING_PROVIDERS_COPY)
                .into_any_element(),
            false,
            "Checking providers…".to_owned(),
        )
    } else {
        match &validation {
            Ok(valid_count) => {
                let status = components::mono(
                    11.5 + bump,
                    TEXT_TERTIARY,
                    format!("{valid_count} named accounts ready for ~/.akort/accounts/"),
                )
                .into_any_element();
                let label = if *valid_count > 0 {
                    format!(
                        "Import & Continue ({valid_count} named account{}) →",
                        if *valid_count == 1 { "" } else { "s" }
                    )
                } else {
                    "Continue →".to_owned()
                };
                (status, true, label)
            }
            Err(err) => (
                components::text(11.5 + bump, STATUS_ERROR_FG, err.clone()).into_any_element(),
                false,
                "Fix invalid account name".to_owned(),
            ),
        }
    };

    let footer_right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(
            ghost_link_btn("onboard-providers-skip", "Skip for now", bump).on_click(cx.listener(
                |s, _: &ClickEvent, _, cx| {
                    s.open_management(
                        Some(ManagementView::Onboarding(OnboardingStep::Project)),
                        cx,
                    );
                },
            )),
        )
        .child(
            primary_cta_btn("onboard-next-import", cta_label, can_submit, bump).when(
                can_submit,
                |el| {
                    el.on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        if let Err(err) = import_selected_onboarding_accounts_with_advance(
                            s,
                            Some(OnboardingStep::Project),
                            cx,
                        ) {
                            s.last_error = Some(err.clone());
                            s.push_error_toast(err, None, cx);
                            cx.notify();
                        }
                    }))
                },
            ),
        )
        .into_any_element();

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(14.0))
        .child(header)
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
        .child(panel)
        .child(div().flex_1())
        .child(footer_bar(footer_left, footer_right))
}
