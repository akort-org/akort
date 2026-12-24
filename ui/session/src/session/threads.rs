//! Creating threads.

use gpui::Context;

use super::{DesktopSession, ReceiptOutcome, ThreadLaunch, classify_receipt};
use crate::v1;

impl DesktopSession {
    #[allow(clippy::too_many_arguments)]
    pub fn create_thread(
        &mut self,
        project_id: String,
        worktree_policy: v1::WorktreePolicy,
        env_id: String,
        prompt: String,
        starting_route: Option<v1::RouteTarget>,
        cx: &mut Context<Self>,
    ) {
        self.create_thread_with_callback(
            project_id,
            worktree_policy,
            env_id,
            prompt,
            starting_route,
            cx,
            |launch, _| launch == ThreadLaunch::Accepted,
        );
    }

    #[allow(clippy::too_many_arguments)]
    #[doc(hidden)]
    pub fn create_thread_with_callback(
        &mut self,
        project_id: String,
        worktree_policy: v1::WorktreePolicy,
        env_id: String,
        prompt: String,
        starting_route: Option<v1::RouteTarget>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(ThreadLaunch, &mut Context<Self>) -> bool + 'static,
    ) {
        self.create_thread_with_folders_and_callback(
            project_id,
            worktree_policy,
            env_id,
            prompt,
            starting_route,
            Vec::new(),
            cx,
            on_done,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread_with_folders_and_callback(
        &mut self,
        project_id: String,
        worktree_policy: v1::WorktreePolicy,
        env_id: String,
        prompt: String,
        mut starting_route: Option<v1::RouteTarget>,
        target_folders: Vec<String>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(ThreadLaunch, &mut Context<Self>) -> bool + 'static,
    ) {
        if self.new_thread_submitting {
            let _ = on_done(ThreadLaunch::Detached, cx);
            return;
        }
        if let Some(route) = starting_route.as_mut() {
            if route.environment_id.is_empty() && !env_id.is_empty() {
                route.environment_id = env_id;
            }
            if route.execution_mode.is_none() {
                let local_env = self.snapshot.environment_id.as_str();
                let mode = if !route.environment_id.is_empty() && route.environment_id != local_env
                {
                    v1::RouteExecutionMode::RemoteInferenceLocalExecution
                } else {
                    v1::RouteExecutionMode::LocalExecution
                };
                route.execution_mode = Some(mode as i32);
            }
        }
        let trimmed = prompt.trim();
        let (goal, title) = if trimmed.is_empty() {
            ("", Some("Untitled thread".to_owned()))
        } else {
            (trimmed, Some(trimmed.chars().take(60).collect::<String>()))
        };
        let stages_ref = (!self.default_workflow_stages.is_empty()).then(|| {
            let joined = self
                .default_workflow_stages
                .iter()
                .map(|stage| stage.to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(",");
            v1::Ref {
                kind: "stages".to_owned(),
                id: format!("workflow:{joined}"),
                revision: 1,
                environment_id: self.snapshot.environment_id.clone(),
            }
        });
        let rpc = self.store.create_mission_with_stages_and_folders(
            &project_id,
            goal,
            stages_ref,
            title,
            v1::RuntimeMode::ApprovalRequired,
            self.default_interaction_mode,
            worktree_policy,
            starting_route,
            target_folders,
        );
        self.new_thread_submit_seq = self.new_thread_submit_seq.wrapping_add(1);
        let submit_seq = self.new_thread_submit_seq;
        let submit_open_seq = self.new_thread_open_seq;
        let submitted_while_open = self.new_thread_popover_open;
        self.new_thread_submitting = true;
        let origin = self.launch_origin();
        cx.notify();
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                let is_current_submit = session.new_thread_submit_seq == submit_seq;
                if is_current_submit {
                    session.new_thread_submitting = false;
                }
                let form_open = is_current_submit
                    && (!submitted_while_open
                        || session.new_thread_popover_open
                            && session.new_thread_open_seq == submit_open_seq);
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt("create thread", &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            let stayed = session.launch_origin() == origin;
                            let launch = if form_open {
                                ThreadLaunch::Accepted
                            } else {
                                ThreadLaunch::Detached
                            };
                            let should_close = on_done(launch, cx);
                            if submitted_while_open && form_open && should_close {
                                session.set_new_thread_popover_open(false);
                            }
                            session.apply_store_snapshot(session.store.snapshot(), cx);
                            let created = receipt.result.map(|r| r.id).filter(|id| !id.is_empty());
                            session.finish_thread_launch(stayed, created, cx);
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = "create thread", "receipt rejected");
                            let _ = on_done(ThreadLaunch::failed(&message, form_open), cx);
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            session.push_error_toast(message, None, cx);
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("create thread: {error}");
                        tracing::warn!(%error, action = "create thread", "mutation failed");
                        let _ = on_done(ThreadLaunch::failed(&message, form_open), cx);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("create thread: {join}");
                        let _ = on_done(ThreadLaunch::failed(&message, form_open), cx);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
