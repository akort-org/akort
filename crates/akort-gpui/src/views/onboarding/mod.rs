//! First-run welcome onboarding surface.

mod catalog;
mod catalog_ops;
mod catalog_probe;
mod chrome;
mod custom_v1_form;
mod probe;
mod projects_cache;
mod provider_row;
mod state;
mod step_providers;
mod step_start;
mod step_workflow;
mod step_workspaces;

#[cfg(test)]
mod tests;

use gpui::{AnyElement, Context};

use crate::layout::LayoutRects;
use crate::session::{DesktopSession, ManagementView, OnboardingStep};

pub use catalog::{
    NamedSubscription, OnboardingProviderSummary, ProviderEntry, is_supported_account_provider,
    onboarding_provider_summary, supports_local_credential_import,
};
pub use catalog_ops::{
    add_custom_v1_provider, add_named_sub_for_provider, filtered_provider_ids,
    import_selected_onboarding_accounts, import_selected_onboarding_accounts_with_advance,
    set_named_sub_slug, set_provider_filter, set_provider_search_query, toggle_provider_checked,
    validate_custom_v1_url, validate_selected_onboarding_accounts,
};
pub use catalog_probe::probe_local_providers_in;
pub use projects_cache::{
    DetectedImportSource, DetectedLocalRepo, RESERVED_WORKSPACE_KIND, apply_create_project_receipt,
    build_create_project_command, cached_projects_for_env, cached_projects_snapshot,
    discover_local_git_repos_in, discover_local_import_sources_in, fresh_state_onboarding_step,
    last_created_project_id, last_created_project_id_for_env, merge_projects_page_for_tests,
    open_create_project_flow, should_offer_create_project, submit_create_project,
    workspace_kind_label,
};
#[cfg(any(test, debug_assertions))]
pub use state::reset_onboarding_state_for_tests;
pub use state::{
    ProviderFilter, WorkflowMode, enabled_workflow_stage_names, enabled_workflow_stages,
    reset_onboarding_ui_state, set_workflow_mode, sync_workflow_to_session, toggle_workflow_stage,
    workflow_mode,
};
pub use step_start::{PICK_WORKSPACE_NOTICE, launch_first_thread_from_onboarding};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnboardingStageGeometry {
    pub container_w: f32,
    pub top_pad: f32,
    pub compact: bool,
}

pub fn onboarding_stage_geometry(layout: &LayoutRects) -> OnboardingStageGeometry {
    let avail_w = (layout.window.w - layout.rail.map_or(0.0, |r| r.w)).max(320.0);
    let avail_h = (layout.window.h - layout.chrome.h - layout.status.h).max(320.0);
    let container_w = (avail_w - 56.0).clamp(320.0, 780.0);
    let compact = avail_w < 680.0 || avail_h < 780.0;
    let top_pad = if avail_h >= 860.0 {
        ((avail_h - 600.0) * 0.36).clamp(32.0, 180.0)
    } else if avail_h < 780.0 {
        ((avail_h - 680.0) * 0.25).clamp(12.0, 20.0)
    } else {
        ((avail_h - 560.0) * 0.24).clamp(18.0, 44.0)
    };
    OnboardingStageGeometry {
        container_w,
        top_pad,
        compact,
    }
}

pub fn all_onboarding_user_facing_copy() -> Vec<&'static str> {
    let mut copy = vec![
        "Akort",
        "Skip setup",
        "SETUP",
        "Set up Akort",
        "Isolated in ~/.akort/",
        "Each sub lives at ~/.akort/accounts/<provider>/<name>.",
        "Non-destructive discovery",
        "Originals stay untouched on disk.",
        "Local-first execution",
        "Code and keys stay on your machine.",
        "Connect your AI harnesses",
        "Import detected logins or add multiple named subscriptions — each lives in ~/.akort/accounts/<provider>/<name>.",
        "+ Custom /v1",
        "+ Add named sub",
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
    state::bind_session_scope(cx.entity_id());
    let step = match session.active_management {
        Some(ManagementView::Onboarding(step)) => step,
        _ => OnboardingStep::Connect,
    };
    let bump = layout.type_bump;
    let geo = onboarding_stage_geometry(layout);
    let narrow = layout.window.w < 760.0;
    probe::ensure_catalog_probe(session, cx);
    let provider_summary = catalog::onboarding_provider_summary(session);

    let content = match step {
        OnboardingStep::Connect => {
            step_providers::render_step_providers(session, &provider_summary, bump, cx)
        }
        OnboardingStep::Project => {
            step_workspaces::render_step_workspaces(session, layout, geo.compact, bump, cx)
        }
        OnboardingStep::Stages => step_workflow::render_step_workflow(narrow, bump, cx),
        OnboardingStep::Launch => {
            step_start::render_step_start(session, &provider_summary, bump, cx)
        }
    };

    chrome::render_onboarding_shell(
        step,
        provider_summary.named_accounts,
        narrow,
        bump,
        content,
        cx,
    )
}
