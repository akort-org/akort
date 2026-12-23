use akort_client::v1;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::session::{DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingStep};
use crate::theme;
use crate::views::import_wizard::{
    WorkspacePickerSummary, ensure_discovery_scan, workspace_picker_summary,
};

use super::catalog::OnboardingProviderSummary;
use super::chrome::{
    BG_ELEVATED, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_HAIRLINE, STATE_RUNNING,
    STATUS_ERROR_BG, STATUS_ERROR_FG, TEXT_BODY, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY, footer_bar,
    primary_cta_btn, secondary_btn,
};
use super::probe::CHECKING_PROVIDERS_COPY;
use super::projects_cache::last_created_project_id_for_env;
use super::state::{WORKFLOW_STAGES, sync_workflow_to_session, ui_state};

pub const PICK_WORKSPACE_NOTICE: &str =
    "Pick or add a workspace before starting your first thread.";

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

/// Setup stays on screen until the thread exists, so a failed launch can simply be retried.
pub fn launch_first_thread_from_onboarding(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> bool {
    sync_workflow_to_session(session, cx);
    let has_active_thread = !session.active_mission_id.is_empty()
        && session
            .snapshot
            .missions
            .contains_key(&session.active_mission_id);
    if has_active_thread {
        session.open_management(None, cx);
        return true;
    }
    let env_id = session.snapshot.environment_id.clone();
    let target_project_id = last_created_project_id_for_env(&env_id).or_else(|| {
        session
            .all_projects()
            .first()
            .and_then(|p| p.r#ref.as_ref())
            .map(|r| r.id.clone())
            .filter(|id| !id.is_empty())
    });
    if let Some(project_id) = target_project_id {
        session.status_notice = None;
        session.create_thread(
            project_id,
            v1::WorktreePolicy::SharedCheckout,
            env_id,
            String::new(),
            None,
            cx,
        );
        true
    } else {
        session.status_notice = Some(PICK_WORKSPACE_NOTICE.to_owned());
        session.open_management(
            Some(ManagementView::Onboarding(OnboardingStep::Project)),
            cx,
        );
        false
    }
}

fn providers_summary_value(
    session: &DesktopSession,
    providers: &OnboardingProviderSummary,
) -> String {
    let saved_count = session.snapshot.account_sources.len();
    let batch = &session.onboarding_accounts_batch;
    if batch.phase == OnboardingBatchPhase::Failed {
        return format!(
            "Import incomplete ({}/{} succeeded, {} failed) · {} saved",
            batch.succeeded, batch.total, batch.failed, saved_count
        );
    }
    if batch.phase == OnboardingBatchPhase::Running {
        return format!("Importing accounts ({}/{})…", batch.completed, batch.total);
    }
    if saved_count > 0 {
        let mut labels: Vec<String> = session
            .snapshot
            .account_sources
            .values()
            .map(|s| format!("{}/{}", s.harness_key, s.label))
            .collect();
        labels.sort();
        let preview = if labels.len() > 3 {
            format!("{} +{} more", labels[..3].join(", "), labels.len() - 3)
        } else {
            labels.join(", ")
        };
        return format!(
            "{saved_count} saved account{} · {preview}",
            if saved_count == 1 { "" } else { "s" }
        );
    }
    if providers.checking {
        return CHECKING_PROVIDERS_COPY.to_owned();
    }
    if providers.named_accounts > 0 {
        format!(
            "{} selected on Step 01 (not imported yet)",
            providers.named_accounts
        )
    } else {
        "None connected yet — configure anytime in Routing & Accounts".to_owned()
    }
}

fn workspaces_summary_value(session: &DesktopSession, picker: &WorkspacePickerSummary) -> String {
    let selected_count = picker.selected_count;
    let all_projects = session.all_projects();
    let batch = &session.onboarding_workspaces_batch;
    if batch.phase == OnboardingBatchPhase::Failed {
        return format!(
            "Import incomplete ({}/{} succeeded, {} failed) · {} workspace{} ready",
            batch.succeeded,
            batch.total,
            batch.failed,
            all_projects.len(),
            if all_projects.len() == 1 { "" } else { "s" }
        );
    }
    if batch.phase == OnboardingBatchPhase::Running {
        return format!(
            "Importing workspaces ({}/{})…",
            batch.completed, batch.total
        );
    }
    if !all_projects.is_empty() {
        let names: Vec<String> = all_projects
            .iter()
            .take(3)
            .map(|p| p.name.clone())
            .collect();
        return format!(
            "{} workspace{} ready · {}",
            all_projects.len(),
            if all_projects.len() == 1 { "" } else { "s" },
            names.join(", ")
        );
    }
    if picker.scanning {
        return "Scanning for local repos…".to_owned();
    }
    if selected_count > 0 {
        format!(
            "{selected_count} repo{} selected on Step 02 (not imported yet)",
            if selected_count == 1 { "" } else { "s" }
        )
    } else {
        "No workspace ready yet — pick one in Workspaces".to_owned()
    }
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
    ensure_discovery_scan(cx);
    let ws_summary = workspace_picker_summary(session, cx);
    let providers_value = providers_summary_value(session, providers);
    let workspaces_value = workspaces_summary_value(session, &ws_summary);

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

    let any_failed = session.onboarding_accounts_batch.phase == OnboardingBatchPhase::Failed
        || session.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed;
    let subtitle = if any_failed {
        "Some imports did not finish cleanly — review the rows below or retry before starting."
    } else {
        "Your isolated accounts, workspaces, and workflow defaults are configured."
    };

    let mut failed_msgs = Vec::new();
    if session.onboarding_accounts_batch.phase == OnboardingBatchPhase::Failed {
        failed_msgs.extend(session.onboarding_accounts_batch.errors.iter().cloned());
    }
    if session.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed {
        failed_msgs.extend(session.onboarding_workspaces_batch.errors.iter().cloned());
    }
    let failure_banner = any_failed.then(|| {
        if failed_msgs.is_empty() {
            "One or more onboarding imports failed.".to_owned()
        } else {
            failed_msgs.join(" · ")
        }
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
            subtitle,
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

    let launching = session.new_thread_submitting;
    let launch_label = if launching {
        "Creating thread…"
    } else {
        "Start first thread →"
    };
    let footer_right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(
            secondary_btn("onboard-new-thread-popover", "New thread…", bump).on_click(cx.listener(
                |s, _: &ClickEvent, _, cx| {
                    sync_workflow_to_session(s, cx);
                    s.open_management(None, cx);
                    s.open_new_thread_popover(cx);
                },
            )),
        )
        .child(
            primary_cta_btn("onboard-launch-thread", launch_label, !launching, bump)
                .debug_selector(|| "onboard-launch-thread".to_owned())
                .when(!launching, |button| {
                    button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        launch_first_thread_from_onboarding(s, cx);
                    }))
                }),
        )
        .into_any_element();

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(px(16.0))
        .child(header)
        .when_some(failure_banner, |el, msg| {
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
        .child(summary_card)
        .child(reassurance)
        .child(div().flex_1())
        .child(footer_bar(footer_left, footer_right))
}
