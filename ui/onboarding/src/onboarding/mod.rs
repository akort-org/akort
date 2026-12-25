//! First-run welcome onboarding surface.

mod accounts;
mod chrome;
mod shell;
mod state;
mod step_start;
mod step_workflow;
mod step_workspaces;

#[cfg(test)]
mod tests;

use gpui::{AnyElement, Context};

use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::{DesktopSession, ManagementView, OnboardingStep};

#[cfg(any(test, debug_assertions))]
pub use accounts::found_row_id_at;
#[doc(hidden)]
pub use accounts::{awaits_account_search, dismiss_inside_step};
pub use akort_ui_session::projects_cache::{
    RESERVED_WORKSPACE_KIND, apply_create_project_receipt, build_create_project_command,
    cached_projects_for_env, cached_projects_snapshot, last_created_project_id,
    last_created_project_id_for_env, merge_projects_page_for_tests, open_create_project_flow,
    should_offer_create_project, submit_create_project,
};
pub use shell::{OnboardingStageGeometry, onboarding_stage_geometry};
pub use state::{
    WorkflowMode, enabled_workflow_stages, reset_onboarding_ui_state, set_workflow_mode,
    sync_workflow_to_session, toggle_workflow_stage, workflow_mode,
};
pub use step_start::{PICK_WORKSPACE_NOTICE, launch_first_thread_from_onboarding};

pub fn all_onboarding_user_facing_copy() -> Vec<&'static str> {
    let mut copy = vec![
        "Akort",
        "Skip setup",
        "Set up Akort",
        "Non-destructive discovery",
        "Originals stay untouched on disk.",
        "Local-first execution",
        "Code and keys stay on your machine.",
        "Skip for now",
        "Choose your workspaces",
        "Akort merged repos found across T3 Code, Claude Code, and Codex — pick what to open now, or add any folder.",
        "Choose your workflow",
        "Pick how Akort starts new threads — you can switch anytime.",
        "Direct",
        "Fast single-agent chat for quick edits, debugging, and focused tasks.",
        "Orchestration-first",
        "Recommended",
        "Lead coordinates parallel workers, verification, and cross-family review.",
        "DEFAULT STAGES",
        "Restore defaults",
        "Continue to start →",
        "Ready to start",
        "Your isolated accounts, workspaces, and workflow defaults are configured.",
        "New thread…",
        "Start first thread →",
        "Repositories, worktrees, and account homes stay local on this machine. Model requests go only to providers you enabled.",
    ];
    for step in &chrome::ONBOARDING_STEPS {
        copy.push(step.label);
        copy.push(step.subtitle);
    }
    for stage in &state::WORKFLOW_STAGES {
        copy.push(stage.name);
        copy.push(stage.description);
    }
    copy
}

pub fn render_onboarding(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let step = match session.active_management {
        Some(ManagementView::Onboarding(step)) => step,
        _ => OnboardingStep::Connect,
    };
    let bump = layout.type_bump;
    let geometry = onboarding_stage_geometry(layout);
    let accounts = accounts::step_view(session, cx);
    let content = match step {
        OnboardingStep::Connect => accounts::render_step_accounts(session, &accounts, bump, cx),
        OnboardingStep::Project => {
            step_workspaces::render_step_workspaces(session, layout, geometry, bump, cx)
        }
        OnboardingStep::Stages => step_workflow::render_step_workflow(geometry.narrow, bump, cx),
        OnboardingStep::Launch => step_start::render_step_start(session, &accounts, bump, cx),
    };
    shell::render_onboarding_shell(step, &accounts, geometry, bump, content, cx)
}
