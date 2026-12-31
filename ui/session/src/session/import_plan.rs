//! Opening the workspaces picked in setup, then handing their history to the background.

use gpui::Context;

use super::history_import::AcceptedHistory;
use super::history_reconcile::refresh_imported;
use super::import_ops::ImportProgress;
use super::import_outcome::ImportHost;
use super::{
    DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingBatchState, OnboardingStep,
    WorkspaceImportOp, WorkspaceImportPlan, execute_workspace_import_op,
};

/// How one op of the open phase ended when it did not fail.
enum Opened {
    Done,
    /// Its history import will create the project instead.
    Deferred(String),
}

async fn open_workspace(
    host: &ImportHost,
    env_id: &str,
    op: WorkspaceImportOp,
    progress: &mut ImportProgress,
) -> Result<Opened, String> {
    let covered = match &op {
        WorkspaceImportOp::ImportLocalRepo {
            label,
            has_history: true,
            ..
        } => Some(label.clone()),
        _ => None,
    };
    match (
        execute_workspace_import_op(host, env_id, op, progress).await,
        covered,
    ) {
        (Ok(()), _) => Ok(Opened::Done),
        (Err(reason), Some(label)) => {
            tracing::warn!(%label, %reason, "workspace not opened; left to its history import");
            Ok(Opened::Deferred(label))
        }
        (Err(reason), None) => Err(reason),
    }
}

impl DesktopSession {
    /// Opens the plan's workspaces, moves setup on, then imports the history in the background.
    pub fn run_workspace_import_plan(
        &mut self,
        plan: WorkspaceImportPlan,
        advance_on_success: Option<OnboardingStep>,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Running {
            tracing::warn!("ignored a workspace import plan while another one opens workspaces");
            return;
        }
        let WorkspaceImportPlan { mut open, history } = plan;
        let (history, folders): (Vec<_>, Vec<_>) = history
            .into_iter()
            .partition(|op| op.manifest_ref().is_some());
        if !folders.is_empty() {
            tracing::warn!(
                count = folders.len(),
                "folders listed as history are opened instead"
            );
            open.extend(folders);
        }
        let history = self.accept_history(history);
        let origin_step = match self.active_management {
            Some(ManagementView::Onboarding(step)) => Some(step),
            _ => None,
        };
        let steps = origin_step.zip(advance_on_success);
        self.onboarding_workspaces_batch_seq = self.onboarding_workspaces_batch_seq.wrapping_add(1);
        let batch_seq = self.onboarding_workspaces_batch_seq;
        self.onboarding_workspaces_batch = OnboardingBatchState {
            phase: OnboardingBatchPhase::Running,
            total: open.len(),
            ..OnboardingBatchState::default()
        };
        if open.is_empty() {
            self.finish_open_phase(steps, history, cx);
            return;
        }
        cx.notify();

        let host = self.import_host(cx);
        let rt = self.rt.clone();
        let env_id = self.snapshot.environment_id.clone();
        cx.spawn(async move |this, cx| {
            let mut touched = Vec::new();
            for op in open {
                let (op_host, op_env) = (host.clone(), env_id.clone());
                let ended = rt.spawn(async move {
                    let mut progress = ImportProgress::default();
                    let opened = open_workspace(&op_host, &op_env, op, &mut progress).await;
                    (opened, progress.touched)
                });
                let opened = match ended.await {
                    Ok((opened, op_touched)) => {
                        touched.extend(op_touched);
                        opened
                    }
                    Err(join) => Err(format!("workspace import task failed: {join}")),
                };
                let is_current = this.update(cx, |session, cx| {
                    session.onboarding_workspaces_batch_seq == batch_seq && {
                        session.record_opened(opened);
                        cx.notify();
                        true
                    }
                });
                if !matches!(is_current, Ok(true)) {
                    return;
                }
            }

            let refreshed = rt.spawn(refresh_imported(host, touched));
            let projects = match refreshed.await {
                Ok(projects) => projects,
                Err(join) => Err(join.to_string()),
            };
            this.update(cx, |session, cx| {
                if session.onboarding_workspaces_batch_seq != batch_seq {
                    return;
                }
                session.receive_store_snapshot(session.store.snapshot(), cx);
                crate::mcp_servers::invalidate_mcp_cache(cx.entity_id());
                session.note_projects_read_back(&projects);
                if let Err(error) = projects {
                    let error = format!("The project list could not be read: {error}");
                    session.onboarding_workspaces_batch.errors.push(error);
                }
                session.finish_open_phase(steps, history, cx);
            })
            .ok();
        })
        .detach();
    }

    fn record_opened(&mut self, opened: Result<Opened, String>) {
        let batch = &mut self.onboarding_workspaces_batch;
        batch.completed += 1;
        match opened {
            Ok(Opened::Done) => batch.succeeded += 1,
            Ok(Opened::Deferred(label)) => batch.deferred.push(label),
            Err(reason) => {
                tracing::warn!(%reason, "a workspace could not be opened");
                batch.failed += 1;
                batch.errors.push(reason);
            }
        }
    }

    /// Without errors: moves on from the step the plan started on, if it still shows, and starts `history`.
    fn finish_open_phase(
        &mut self,
        steps: Option<(OnboardingStep, OnboardingStep)>,
        history: AcceptedHistory,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
        let batch = &mut self.onboarding_workspaces_batch;
        if !batch.errors.is_empty() {
            batch.phase = OnboardingBatchPhase::Failed;
            return;
        }
        batch.phase = OnboardingBatchPhase::Succeeded;
        if let Some((origin, next)) = steps
            && self.active_management == Some(ManagementView::Onboarding(origin))
        {
            self.active_management = Some(ManagementView::Onboarding(next));
        }
        self.queue_history_imports(history, cx);
    }
}
