use akort_client::v1;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::import_wizard::{
    WorkspacePickerSummary, drive_discovery, history_failure_messages, history_import_status_copy,
    opening_workspaces_copy, workspace_picker_summary,
};
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::{
    DIRECT_LABEL, DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingStep,
    WORKFLOW_FIRST_LABEL,
};

use super::accounts::StepView;
use super::chrome::{
    BG_ELEVATED, BG_SIDEBAR, BG_TONAL, BORDER_CARD, BORDER_HAIRLINE, STATE_RUNNING,
    STATUS_ERROR_BG, STATUS_ERROR_FG, TEXT_BODY, TEXT_INK, TEXT_MUTED, TEXT_TERTIARY, footer_bar,
};
use super::shell::{StepContent, step_head};

pub const PICK_WORKSPACE_NOTICE: &str =
    "Pick or add a workspace before starting your first thread.";

pub(super) const START_AS_LABEL: &str = "Start as";
pub(super) const WORKFLOW_FIRST_DESCRIPTION: &str =
    "Plans the work and runs it through your workflow stages.";
pub(super) const DIRECT_DESCRIPTION: &str = "One agent works on it straight away, without stages.";

fn summary_line(
    icon_name: &'static str,
    label: &'static str,
    value: String,
    trailing: impl IntoElement,
    bump: f32,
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
        .child(trailing)
}

fn summary_row(
    icon_name: &'static str,
    label: &'static str,
    value: String,
    action_id: &'static str,
    target: OnboardingStep,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let edit = div()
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
        }));
    summary_line(icon_name, label, value, edit, bump)
}

fn start_as_row(chosen: v1::InteractionMode, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let choices = [
        (
            "onboard-start-workflow-first",
            WORKFLOW_FIRST_LABEL,
            v1::InteractionMode::Plan,
        ),
        (
            "onboard-start-direct",
            DIRECT_LABEL,
            v1::InteractionMode::Default,
        ),
    ];
    let segments = choices.map(|(id, label, mode)| {
        components::segment(id, label, mode == chosen)
            .debug_selector(move || id.to_owned())
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.onboarding_start_mode = mode;
                cx.notify();
            }))
    });
    let description = match chosen {
        v1::InteractionMode::Plan => WORKFLOW_FIRST_DESCRIPTION,
        _ => DIRECT_DESCRIPTION,
    };
    summary_line(
        "workflow",
        START_AS_LABEL,
        description.to_owned(),
        components::segmented(segments),
        bump,
    )
    .debug_selector(move || format!("onboard-start-as:{description}"))
}

/// Setup stays on screen until the thread exists, so a failed launch can simply be retried.
pub fn launch_first_thread_from_onboarding(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> bool {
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
    let target_project_id = session
        .all_projects()
        .first()
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty());
    if let Some(project_id) = target_project_id {
        session.status_notice = None;
        session.create_thread(
            project_id,
            v1::WorktreePolicy::SharedCheckout,
            session.onboarding_start_mode,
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

fn workspaces_summary_value(session: &DesktopSession, picker: &WorkspacePickerSummary) -> String {
    let selected_count = picker.selected_count;
    let all_projects = session.all_projects();
    let batch = &session.onboarding_workspaces_batch;
    let history_status = history_import_status_copy(&session.history_import);
    let deferred_note = (history_status.is_some() && !batch.deferred.is_empty()).then(|| {
        format!(
            "{} will open when their history is imported",
            batch.deferred.len()
        )
    });
    if batch.phase == OnboardingBatchPhase::Running {
        return opening_workspaces_copy(batch.completed, batch.total);
    }
    if batch.phase == OnboardingBatchPhase::Failed {
        let mut parts = vec![format!(
            "Open incomplete ({}/{} succeeded, {} failed) · {} workspace{} ready",
            batch.succeeded,
            batch.total,
            batch.failed,
            all_projects.len(),
            if all_projects.len() == 1 { "" } else { "s" }
        )];
        parts.extend(history_status);
        parts.extend(deferred_note);
        return parts.join(" · ");
    }
    if !all_projects.is_empty() {
        let names: Vec<String> = all_projects
            .iter()
            .take(3)
            .map(|p| p.name.clone())
            .collect();
        let mut parts = vec![format!(
            "{} workspace{} ready · {}",
            all_projects.len(),
            if all_projects.len() == 1 { "" } else { "s" },
            names.join(", ")
        )];
        parts.extend(history_status);
        parts.extend(deferred_note);
        return parts.join(" · ");
    }
    if history_status.is_some() || deferred_note.is_some() {
        return history_status
            .into_iter()
            .chain(deferred_note)
            .collect::<Vec<_>>()
            .join(" · ");
    }
    if picker.scanning {
        return "Scanning for local repos…".to_owned();
    }
    if selected_count > 0 {
        format!(
            "{selected_count} repo{} selected in step 2, not imported yet",
            if selected_count == 1 { "" } else { "s" }
        )
    } else {
        "No workspace ready yet — pick one in Workspaces".to_owned()
    }
}

pub(super) fn render_step_start(
    session: &DesktopSession,
    accounts: &StepView,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> StepContent {
    drive_discovery(session, cx);
    let ws_summary = workspace_picker_summary(session, cx);
    let workspaces_value = workspaces_summary_value(session, &ws_summary);
    let history_failures = history_failure_messages(&session.history_import);
    let history_failed_ids: Vec<String> =
        history_failures.iter().map(|(id, _)| id.clone()).collect();
    let history_active = session.history_import.is_active();

    let any_failed = accounts.has_failed()
        || session.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed
        || !history_failures.is_empty();
    let subtitle = if any_failed && history_active {
        "Some imports failed while others are still running — review the details below or retry."
    } else if any_failed {
        "Some imports did not finish cleanly — review the rows below or retry before starting."
    } else if history_active {
        "Your accounts and workspaces are ready while conversation history imports in the background."
    } else {
        "Your isolated accounts and workspaces are configured."
    };

    let mut failed_msgs = accounts.failures();
    if session.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed {
        failed_msgs.extend(session.onboarding_workspaces_batch.errors.iter().cloned());
    }
    failed_msgs.extend(history_failures.into_iter().map(|(_, msg)| msg));
    let failure_banner = any_failed.then(|| {
        if failed_msgs.is_empty() {
            "One or more onboarding imports failed.".to_owned()
        } else {
            failed_msgs.join(" · ")
        }
    });

    let header = step_head("Ready to start", subtitle, bump);

    let accounts_summary = accounts.summary();
    let accounts_selector = format!("onboard-summary-accounts:{accounts_summary}");
    let workspaces_selector = format!("onboard-summary-workspaces:{workspaces_value}");
    let summary_card = div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .bg(BG_SIDEBAR)
        .border_1()
        .border_color(BORDER_CARD)
        .overflow_hidden()
        .child(
            summary_row(
                "sliders-horizontal",
                "Accounts",
                accounts_summary,
                "onboard-summary-edit-accounts",
                OnboardingStep::Connect,
                bump,
                cx,
            )
            .debug_selector(move || accounts_selector),
        )
        .child(div().w_full().h(px(1.0)).bg(BORDER_HAIRLINE))
        .child(
            summary_row(
                "folder-git-2",
                "Workspaces",
                workspaces_value,
                "onboard-summary-edit-project",
                OnboardingStep::Project,
                bump,
                cx,
            )
            .debug_selector(move || workspaces_selector),
        )
        .child(div().w_full().h(px(1.0)).bg(BORDER_HAIRLINE))
        .child(start_as_row(session.onboarding_start_mode, bump, cx));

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

    let footer_left = components::large_secondary_button("launch-back", "← Back", bump)
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.open_management(
                Some(ManagementView::Onboarding(OnboardingStep::Project)),
                cx,
            );
        }))
        .debug_selector(|| "launch-back".to_owned())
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
            components::large_secondary_button("onboard-new-thread-popover", "New thread…", bump)
                .debug_selector(|| "onboard-new-thread-popover".to_owned())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_management(None, cx);
                    s.open_new_thread_popover_with_mode(s.onboarding_start_mode, cx);
                })),
        )
        .child(
            components::large_primary_button(
                "onboard-launch-thread",
                launch_label,
                !launching,
                bump,
            )
            .debug_selector(|| "onboard-launch-thread".to_owned())
            .when(!launching, |button| {
                button.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    launch_first_thread_from_onboarding(s, cx);
                }))
            }),
        )
        .into_any_element();

    let body = div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(16.0))
        .when_some(failure_banner, |el, msg| {
            let selector = format!("onboard-start-failures:{msg}");
            el.child(
                div()
                    .debug_selector(move || selector)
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
                    )
                    .when(!history_failed_ids.is_empty(), |el| {
                        let retry_ids = history_failed_ids.clone();
                        el.child(
                            div()
                                .id("onboard-start-history-retry")
                                .debug_selector(|| "onboard-start-history-retry".to_owned())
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
                                    components::text(
                                        theme::size::CHROME_SMALL + bump,
                                        TEXT_INK,
                                        "Retry",
                                    )
                                    .font_weight(FontWeight::MEDIUM),
                                ),
                        )
                    }),
            )
        })
        .child(summary_card)
        .child(reassurance);
    StepContent {
        head: header,
        body,
        foot: footer_bar(footer_left, footer_right),
        scroll_id: Some("onboarding-scroll"),
    }
}
