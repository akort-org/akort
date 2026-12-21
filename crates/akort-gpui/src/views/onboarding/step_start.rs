use akort_client::v1;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::{DesktopSession, ManagementView, OnboardingStep};
use crate::theme;
use crate::views::import_wizard::{discover_workspaces_from_session, workspace_picker_summary};

use super::catalog::OnboardingProviderSummary;
use super::chrome::{
    BG_ELEVATED, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_HAIRLINE, STATE_RUNNING, TEXT_BODY,
    TEXT_INK, TEXT_MUTED, TEXT_TERTIARY, footer_bar, primary_cta_btn, secondary_btn,
};
use super::projects_cache::last_created_project_id_for_env;
use super::state::{WORKFLOW_STAGES, ui_state};

fn summary_row(
    icon_name: &'static str,
    label: &'static str,
    value: String,
    action_id: &'static str,
    target: OnboardingStep,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(14.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .min_w_0()
                .flex_1()
                .child(components::icon(icon_name, 14.0, TEXT_TERTIARY))
                .child(
                    div().w(px(92.0)).flex_none().child(
                        components::text(theme::size::CHROME + bump, TEXT_INK, label)
                            .font_weight(FontWeight::MEDIUM),
                    ),
                )
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, TEXT_BODY, value)
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden(),
                ),
        )
        .child(
            div()
                .id(action_id)
                .flex()
                .items_center()
                .flex_none()
                .h(px(28.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .bg(BG_ELEVATED)
                .border_1()
                .border_color(BORDER_CARD)
                .hover(|s| s.bg(BG_TONAL))
                .cursor_pointer()
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    TEXT_BODY,
                    "Edit",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.open_management(Some(ManagementView::Onboarding(target)), cx);
                })),
        )
}

pub(super) fn render_step_start(
    session: &DesktopSession,
    providers: &OnboardingProviderSummary,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (workflow_mode, enabled_stages) = {
        let st = ui_state().lock();
        (st.workflow_mode, st.enabled_stages)
    };
    let ws_summary = workspace_picker_summary(session);
    let all_projects = session.all_projects();
    let env_id = session.snapshot.environment_id.clone();

    let providers_value = if providers.named_accounts > 0 {
        let preview = if providers.summary_labels.len() > 3 {
            format!(
                "{} +{} more",
                providers.summary_labels[..3].join(", "),
                providers.summary_labels.len() - 3
            )
        } else {
            providers.summary_labels.join(", ")
        };
        format!(
            "{} named across {} provider{} · {preview}",
            providers.named_accounts,
            providers.checked_providers,
            if providers.checked_providers == 1 {
                ""
            } else {
                "s"
            }
        )
    } else {
        "None selected yet — configure anytime in Routing & Accounts".to_owned()
    };

    let workspaces_value = if ws_summary.selected_count > 0 {
        let discovered = discover_workspaces_from_session(session);
        let names: Vec<String> = discovered
            .iter()
            .take(3)
            .map(|w| w.display_name.clone())
            .collect();
        let preview = if names.is_empty() {
            String::new()
        } else {
            format!(" · {}", names.join(", "))
        };
        format!(
            "{} repo{} selected{preview}",
            ws_summary.selected_count,
            if ws_summary.selected_count == 1 {
                ""
            } else {
                "s"
            }
        )
    } else if !all_projects.is_empty() {
        let names: Vec<String> = all_projects
            .iter()
            .take(3)
            .map(|p| p.name.clone())
            .collect();
        format!(
            "{} workspace{} · {}",
            all_projects.len(),
            if all_projects.len() == 1 { "" } else { "s" },
            names.join(", ")
        )
    } else {
        "No workspace chosen yet — pick one in New thread".to_owned()
    };

    let enabled_names: Vec<&'static str> = WORKFLOW_STAGES
        .iter()
        .enumerate()
        .filter_map(|(i, spec)| enabled_stages[i].then_some(spec.name))
        .collect();
    let workflow_value = format!(
        "{} · {} stages ({})",
        workflow_mode.label(),
        enabled_names.len(),
        enabled_names.join(" → ")
    );

    let launch_project_id = last_created_project_id_for_env(&env_id).or_else(|| {
        all_projects
            .first()
            .and_then(|p| p.r#ref.as_ref())
            .map(|r| r.id.clone())
            .filter(|id| !id.is_empty())
    });

    let header = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            components::text(22.0 + bump, TEXT_INK, "Ready to start")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::text(
            theme::size::CHROME + bump,
            TEXT_MUTED,
            "Your isolated accounts, workspaces, and workflow defaults are configured.",
        ));

    let summary_card = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .child(summary_row(
            "sliders-horizontal",
            "Providers",
            providers_value,
            "onboard-summary-edit-providers",
            OnboardingStep::Connect,
            bump,
            cx,
        ))
        .child(div().w_full().h(px(1.0)).bg(BORDER_HAIRLINE))
        .child(summary_row(
            "folder-git-2",
            "Workspaces",
            workspaces_value,
            "onboard-summary-edit-project",
            OnboardingStep::Project,
            bump,
            cx,
        ))
        .child(div().w_full().h(px(1.0)).bg(BORDER_HAIRLINE))
        .child(summary_row(
            "workflow",
            "Workflow",
            workflow_value,
            "onboard-summary-edit-stages",
            OnboardingStep::Stages,
            bump,
            cx,
        ));

    let reassurance = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .px(px(14.0))
        .py(px(12.0))
        .rounded(px(10.0))
        .bg(BG_ELEVATED)
        .border_1()
        .border_color(BORDER_CARD)
        .child(components::icon("shield-check", 14.0, STATE_RUNNING))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            TEXT_MUTED,
            "Repositories, worktrees, and account homes stay local on this machine. Model requests go only to providers you enabled.",
        ));

    let footer_left = secondary_btn("launch-back", "← Back", bump)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.open_management(Some(ManagementView::Onboarding(OnboardingStep::Stages)), cx);
        }))
        .into_any_element();

    let footer_right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(
            secondary_btn("onboard-new-thread-popover", "New thread…", bump).on_click(cx.listener(
                |s, _: &ClickEvent, _, cx| {
                    s.open_management(None, cx);
                    s.open_new_thread_popover(cx);
                },
            )),
        )
        .child(
            primary_cta_btn("onboard-launch-thread", "Start first thread →", true, bump).on_click(
                cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let has_active_thread = !s.active_mission_id.is_empty()
                        && s.snapshot.missions.contains_key(&s.active_mission_id);
                    if has_active_thread {
                        s.open_management(None, cx);
                        return;
                    }
                    if let Some(project_id) = launch_project_id.clone() {
                        let env_id = s.snapshot.environment_id.clone();
                        s.create_thread(
                            project_id,
                            v1::WorktreePolicy::SharedCheckout,
                            env_id,
                            String::new(),
                            None,
                            cx,
                        );
                    }
                    s.open_management(None, cx);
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
        .child(summary_card)
        .child(reassurance)
        .child(div().flex_1())
        .child(footer_bar(footer_left, footer_right))
}
