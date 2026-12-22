mod submission;

use akort_client::{QueueEdit, SendOptions};
use gpui::{App, Context};

use super::{DesktopSession, ToastUndoAction, interest_live};
use crate::theme::AgentState;
use crate::v1;
use crate::views::agent_chat::delivery::{self, ActiveTurn};

impl DesktopSession {
    pub fn agent_for_thread(&self, thread_id: &str) -> Option<&v1::Agent> {
        self.agent_id_for_thread(thread_id)
            .and_then(|id| self.agent(&id))
    }

    pub fn is_thread_running(&self, thread_id: &str) -> bool {
        self.agent_for_thread(thread_id).and_then(Self::agent_state) == Some(AgentState::Running)
    }

    pub fn steer_delivery_mode(&self) -> v1::SendDeliveryMode {
        if self.composer_steer_native {
            v1::SendDeliveryMode::Steer
        } else {
            v1::SendDeliveryMode::Restart
        }
    }

    /// The turn `thread_id`'s agent is running, or `None` when it is not running.
    pub fn active_turn(&self, thread_id: &str) -> Option<ActiveTurn> {
        if !self.is_thread_running(thread_id) {
            return None;
        }
        let turn_id = self
            .is_transcript_caught_up(thread_id)
            .then(|| self.current_turn(thread_id))
            .flatten()
            .filter(|turn_id| !turn_id.is_empty());
        Some(ActiveTurn {
            agent_id: self.agent_id_for_thread(thread_id)?,
            turn_id,
        })
    }

    /// A reopened chat keeps its old transcript until its interest is live; that turn may be long over.
    fn is_transcript_caught_up(&self, thread_id: &str) -> bool {
        let inline = self
            .inline_agent
            .as_ref()
            .filter(|target| target.thread_id == thread_id)
            .and(self.inline_transcript_interest.as_deref());
        let coordinator = (self.coordinator_thread_id().as_deref() == Some(thread_id))
            .then_some("coordinator-transcript");
        let mut covering = [inline, coordinator].into_iter().flatten().peekable();
        covering.peek().is_none() || covering.any(|id| interest_live(&self.snapshot, id))
    }

    /// The mode Send and Enter perform: the selection for the running turn, else Queue, or Auto when idle.
    pub fn delivery_mode(&self, thread_id: &str, cx: &App) -> v1::SendDeliveryMode {
        let turn = self.active_turn(thread_id);
        delivery::effective_delivery_mode(thread_id, turn.as_ref(), cx)
    }

    /// Picks `mode` for the running turn only; returns false when no turn is running.
    pub fn select_delivery_mode(
        &mut self,
        thread_id: &str,
        mode: v1::SendDeliveryMode,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(turn) = self.active_turn(thread_id) else {
            return false;
        };
        delivery::select_delivery_mode(thread_id, turn, mode, cx);
        cx.notify();
        true
    }

    /// "Steer now" from an agent menu: the same turn-bound selection the mode control makes.
    pub(super) fn select_steer_for_thread(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        if !self.select_delivery_mode(thread_id, self.steer_delivery_mode(), cx) {
            self.push_info_toast("No turn is running — Send starts a new one", None, cx);
        }
    }

    pub(super) fn reconcile_delivery_selections(&self, cx: &mut Context<Self>) {
        delivery::reconcile_selections(cx, |thread_id| self.active_turn(thread_id));
    }

    pub fn send_message_with_ux(
        &mut self,
        thread_id: String,
        body: String,
        options: SendOptions,
        cx: &mut Context<Self>,
    ) {
        let trimmed = body.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let draft = self.expected_draft_snapshot(&thread_id, &body);
        if let Some(submission) = self.begin_submission(&thread_id, draft, cx) {
            self.dispatch_submission(submission, trimmed, options, cx);
        }
    }

    pub fn clear_context_for_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let rpc = self.store.clear_context(&thread_id);
        self.run_receipt_with_toast(
            "clear context",
            rpc,
            Some(akort_proto::CONTEXT_CLEARED_MARKER_LABEL),
            cx,
            |_, _, _| {},
        );
    }

    /// `/clear` typed or picked in a composer whose complete draft is `draft`.
    pub fn clear_context_from_composer(
        &mut self,
        thread_id: &str,
        draft: String,
        cx: &mut Context<Self>,
    ) {
        let Some(submission) = self.begin_submission(thread_id, draft, cx) else {
            return;
        };
        let rpc = self.store.clear_context(thread_id);
        self.run_submission(
            "clear context",
            rpc,
            submission,
            cx,
            |session, accepted, cx| {
                if accepted {
                    session.push_info_toast(akort_proto::CONTEXT_CLEARED_MARKER_LABEL, None, cx);
                }
            },
        );
    }

    pub(crate) fn edit_queue_item(
        &mut self,
        item_id: &str,
        edit: QueueEdit,
        cx: &mut Context<Self>,
        on_accepted: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let rpc = self.store.edit_queue(item_id, edit);
        self.run_receipt_with_toast("edit queue", rpc, None, cx, move |session, _, cx| {
            on_accepted(session, cx);
        });
    }

    /// Undo re-sends the prompt, so it is offered only once the removal is accepted.
    pub(crate) fn remove_queue_item(
        &mut self,
        thread_id: String,
        item_id: &str,
        text: String,
        cx: &mut Context<Self>,
    ) {
        self.edit_queue_item(item_id, QueueEdit::Remove, cx, move |session, cx| {
            session.push_undo_toast(
                "Removed queued prompt",
                "Undo",
                ToastUndoAction::RestoreQueueItem { thread_id, text },
                cx,
            );
        });
    }

    pub fn regenerate_mission_title(&mut self, mission_id: String, cx: &mut Context<Self>) {
        let rpc = self.store.regenerate_mission_title(&mission_id);
        self.run_receipt_with_toast(
            "regenerate title",
            rpc,
            Some("Title regenerated"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn rename_mission(&mut self, mission_id: String, title: String, cx: &mut Context<Self>) {
        let trimmed = title.trim().to_owned();
        if trimmed.is_empty() {
            self.fail("rename thread: title cannot be empty", cx);
            self.push_error_toast("Thread title cannot be empty", None, cx);
            return;
        }
        let expected_rev = self
            .snapshot
            .missions
            .get(&mission_id)
            .and_then(|m| m.r#ref.as_ref())
            .map(|r| r.revision);
        let rpc = self
            .store
            .rename_mission(&mission_id, &trimmed, expected_rev);
        self.run_receipt_with_toast(
            "rename thread",
            rpc,
            Some("Title updated"),
            cx,
            |_, _, _| {},
        );
    }
}
