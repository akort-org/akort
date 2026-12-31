//! Schedule actions: the list request, the new-schedule form, and run, pause and delete.

use akort_client::{AkortStore, Rpc};
use gpui::Context;

use super::{
    DesktopSession, ManagementView, ReceiptOutcome, SCHEDULE_CREATE_BUSY_KEY, classify_receipt,
    failures::{ErrorOwner, Failure, client_error_failure},
    settled,
};
use crate::v1;

const RUN_NOW: &str = "run schedule now";

/// Schedules page state that outlives a frame.
#[derive(Debug, Default)]
pub struct SchedulesUi {
    /// Set by a submit attempt, so every field problem stays visible until the form closes.
    pub form_submitted: bool,
    /// The schedule whose deletion is waiting for confirmation.
    pub delete_confirm: Option<String>,
    /// Why the last list request failed.
    pub list_error: Option<String>,
    /// The host has answered a request for every schedule, so no rows means there are none.
    pub is_listed: bool,
    list_seq: u64,
    list_settled_seq: u64,
}

enum RunCheck {
    Started(String),
    HostFailed(String),
    Unconfirmed(String),
}

fn recorded_run(task: Option<&v1::ScheduledTask>) -> RunCheck {
    use v1::ScheduledTaskRunStatus as Run;
    let Some(task) = task else {
        return RunCheck::Unconfirmed(
            "The run was requested, but this schedule no longer exists".to_owned(),
        );
    };
    let status = task.last_run_status.and_then(|raw| Run::try_from(raw).ok());
    match status {
        Some(Run::Succeeded | Run::Running) => RunCheck::Started("Schedule run started".to_owned()),
        Some(Run::Failed) => RunCheck::HostFailed(format!(
            "“{}” did not start: {}",
            task.title,
            task.last_error
                .as_deref()
                .unwrap_or("no reason was recorded")
        )),
        Some(Run::Never) | None => RunCheck::Unconfirmed(format!(
            "“{}” was asked to run, but no run is recorded",
            task.title
        )),
    }
}

impl DesktopSession {
    pub fn scheduled_tasks_live_synced(&self) -> bool {
        settled(&self.snapshot) && !self.snapshot.stale.contains("scheduled_tasks")
    }

    pub(super) fn refresh_scheduled_tasks_if_needed(&mut self, cx: &mut Context<Self>) {
        if !self.scheduled_tasks_live_synced() {
            self.refresh_scheduled_tasks(None, cx);
        }
    }

    pub fn refresh_scheduled_tasks(&mut self, project_id: Option<String>, cx: &mut Context<Self>) {
        const LABEL: &str = "refresh scheduled tasks";
        self.schedules_ui.list_seq += 1;
        let seq = self.schedules_ui.list_seq;
        self.schedules_ui.list_error = None;
        cx.notify();
        let is_full_list = project_id.is_none();
        let handle = self
            .rt
            .spawn(self.store.refresh_scheduled_tasks(project_id.as_deref()));
        cx.spawn(async move |this, cx| {
            let failure = match handle.await {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(join) => Some(join.to_string()),
            };
            this.update(cx, |session, cx| {
                // The store has the rows of an overtaken answer too; only its failure is out of date.
                session.schedules_ui.is_listed |= is_full_list && failure.is_none();
                if seq < session.schedules_ui.list_settled_seq {
                    cx.notify();
                    return;
                }
                session.schedules_ui.list_settled_seq = seq;
                match &failure {
                    None => session.clear_error_of(&ErrorOwner::ScheduledTaskList),
                    Some(reason) => {
                        tracing::warn!(%reason, action = LABEL, "schedule list request failed");
                        session.report_failure(
                            Failure::shown(format!("{LABEL}: {reason}"))
                                .with_owner(ErrorOwner::ScheduledTaskList),
                            cx,
                        );
                    }
                }
                session.schedules_ui.list_error = failure;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn mutate_schedule_draft(
        &mut self,
        f: impl FnOnce(&mut crate::schedule_form::ScheduleFormDraft),
        cx: &mut Context<Self>,
    ) {
        f(&mut self.schedule_form_draft);
        self.schedule_form_draft_gen = self.schedule_form_draft_gen.wrapping_add(1);
        cx.notify();
    }

    pub fn reset_schedule_form_draft(&mut self, cx: &mut Context<Self>) {
        self.schedule_form_draft = crate::schedule_form::ScheduleFormDraft::default();
        self.schedule_form_draft_gen = self.schedule_form_draft_gen.wrapping_add(1);
        self.clear_schedule_form_errors();
        crate::schedule_form::sync_schedule_form_inputs(&self.schedule_form_draft, cx);
        cx.notify();
    }

    pub fn open_schedules(&mut self, cx: &mut Context<Self>) {
        self.schedule_form_open = false;
        self.open_management(Some(ManagementView::Schedules), cx);
        self.refresh_scheduled_tasks_if_needed(cx);
        if !self.projects_loaded {
            self.refresh_projects(cx);
        }
    }

    fn clear_schedule_form_errors(&mut self) {
        self.schedule_form_error = None;
        self.schedules_ui.form_submitted = false;
    }

    pub fn open_new_schedule_form(&mut self, cx: &mut Context<Self>) {
        if !self.schedule_form_open {
            self.clear_schedule_form_errors();
        }
        self.schedule_form_open = true;
        self.open_management(Some(ManagementView::Schedules), cx);
        self.refresh_scheduled_tasks_if_needed(cx);
        if !self.projects_loaded {
            self.refresh_projects(cx);
        }
    }

    pub fn select_schedule(&mut self, task_id: String, cx: &mut Context<Self>) {
        self.selected_schedule_id = Some(task_id);
        self.schedules_ui.delete_confirm = None;
        self.schedule_form_open = false;
        if self.active_management != Some(ManagementView::Schedules) {
            self.open_management(Some(ManagementView::Schedules), cx);
            self.refresh_scheduled_tasks_if_needed(cx);
            if !self.projects_loaded {
                self.refresh_projects(cx);
            }
        } else {
            self.note_navigation();
            cx.notify();
        }
    }

    pub fn set_schedule_form_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.schedule_form_open != open {
            self.schedule_form_open = open;
            self.clear_schedule_form_errors();
            cx.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_schedule_receipt(
        &mut self,
        label: &'static str,
        busy_key: String,
        surface_form_error: bool,
        build_rpc: impl FnOnce(&AkortStore) -> Rpc<v1::Receipt>,
        success_toast: String,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, v1::Receipt, &mut Context<Self>) + 'static,
    ) {
        if !self.schedule_busy_ids.insert(busy_key.clone()) {
            return;
        }
        if surface_form_error {
            self.schedule_form_error = None;
        }
        cx.notify();
        let handle = self.rt.spawn(build_rpc(&self.store));
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.schedule_busy_ids.remove(&busy_key);
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.clear_last_error();
                            if surface_form_error {
                                session.clear_schedule_form_errors();
                            }
                            on_ok(session, receipt, cx);
                            if !success_toast.is_empty() {
                                session.push_info_toast(success_toast, None, cx);
                            }
                            session.refresh_scheduled_tasks_if_needed(cx);
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = label, "receipt rejected");
                            if surface_form_error {
                                session.schedule_form_error = Some(message.clone());
                            }
                            session.report_failure(Failure::action(message, None), cx);
                        }
                    },
                    Ok(Err(error)) => {
                        tracing::warn!(%error, action = label, "mutation failed");
                        let failure =
                            client_error_failure(label, &error, |m| Failure::action(m, None));
                        if surface_form_error {
                            session.schedule_form_error = Some(failure.inline_text());
                        }
                        session.report_failure(failure, cx);
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        tracing::warn!(%join, action = label, "mutation task failed");
                        if surface_form_error {
                            session.schedule_form_error = Some(message.clone());
                        }
                        session.report_failure(Failure::action(message, None), cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn upsert_scheduled_task(
        &mut self,
        req: v1::UpsertScheduledTaskRequest,
        success_toast: impl Into<String>,
        on_success_close_form: bool,
        cx: &mut Context<Self>,
    ) {
        let busy_key = req
            .scheduled_task_id
            .clone()
            .unwrap_or_else(|| SCHEDULE_CREATE_BUSY_KEY.to_owned());
        let submit_draft_gen = self.schedule_form_draft_gen;
        self.run_schedule_receipt(
            "save schedule",
            busy_key,
            on_success_close_form,
            move |store| store.upsert_scheduled_task(req),
            success_toast.into(),
            cx,
            move |session, receipt, cx| {
                if let Some(id) = receipt
                    .result
                    .as_ref()
                    .map(|r| r.id.clone())
                    .filter(|id| !id.is_empty())
                {
                    session.selected_schedule_id = Some(id);
                }
                if on_success_close_form && session.schedule_form_draft_gen == submit_draft_gen {
                    session.reset_schedule_form_draft(cx);
                    session.schedule_form_open = false;
                }
            },
        );
    }

    pub fn toggle_scheduled_task_enabled(
        &mut self,
        task: &v1::ScheduledTask,
        cx: &mut Context<Self>,
    ) {
        let next_enabled = !task.enabled;
        let toast = if next_enabled {
            "Schedule resumed"
        } else {
            "Schedule paused"
        };
        let req = v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(task.id.clone()),
            enabled: Some(next_enabled),
            ..Default::default()
        };
        self.upsert_scheduled_task(req, toast, false, cx);
    }

    pub fn run_scheduled_task_now(&mut self, task_id: String, cx: &mut Context<Self>) {
        let (rpc_id, outcome_id) = (task_id.clone(), task_id.clone());
        self.run_schedule_receipt(
            RUN_NOW,
            task_id,
            false,
            move |store| store.run_scheduled_task_now(rpc_id),
            String::new(),
            cx,
            move |session, _, cx| session.report_run_outcome(outcome_id, cx),
        );
    }

    /// An accepted run-now receipt also covers failed dispatches, so the recorded status decides.
    fn report_run_outcome(&mut self, task_id: String, cx: &mut Context<Self>) {
        self.schedule_busy_ids.insert(task_id.clone());
        let handle = self.rt.spawn(self.store.list_scheduled_tasks(
            v1::ListScheduledTasksRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        environment_id: self.snapshot.environment_id.clone(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                scheduled_task_id: Some(task_id.clone()),
                ..Default::default()
            },
        ));
        cx.spawn(async move |this, cx| {
            let outcome = match handle.await {
                Ok(Ok(listed)) => recorded_run(listed.rows.iter().find(|t| t.id == task_id)),
                Ok(Err(error)) => RunCheck::Unconfirmed(format!(
                    "Could not confirm that the run started: {error}"
                )),
                Err(join) => {
                    RunCheck::Unconfirmed(format!("Could not confirm that the run started: {join}"))
                }
            };
            this.update(cx, |session, cx| {
                session.schedule_busy_ids.remove(&task_id);
                session.apply_run_check(outcome, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn apply_run_check(&mut self, outcome: RunCheck, cx: &mut Context<Self>) {
        match outcome {
            RunCheck::Started(message) => {
                self.push_info_toast(message, None, cx);
            }
            RunCheck::HostFailed(message) => {
                tracing::warn!(reason = %message, action = RUN_NOW, "run not started");
                // The host already wrote a ScheduledRunFailed journal row.
                let mut failure = Failure::action(message, None);
                failure.log = false;
                self.report_failure(failure, cx);
            }
            RunCheck::Unconfirmed(message) => {
                tracing::warn!(reason = %message, action = RUN_NOW, "run not started");
                self.report_failure(Failure::action(message, None), cx);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn report_recorded_run(
        &mut self,
        task: Option<&v1::ScheduledTask>,
        cx: &mut Context<Self>,
    ) {
        self.apply_run_check(recorded_run(task), cx);
    }

    pub fn delete_scheduled_task(&mut self, task_id: String, cx: &mut Context<Self>) {
        self.schedules_ui.delete_confirm = None;
        let target_id = task_id.clone();
        let rpc_id = task_id.clone();
        self.run_schedule_receipt(
            "delete schedule",
            task_id,
            false,
            move |store| store.delete_scheduled_task(rpc_id),
            "Schedule deleted".to_owned(),
            cx,
            move |session, _, _cx| {
                if session.selected_schedule_id.as_deref() == Some(target_id.as_str()) {
                    session.selected_schedule_id = None;
                }
            },
        );
    }
}
