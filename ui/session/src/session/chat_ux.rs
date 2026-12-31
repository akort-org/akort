mod follow;
pub(in crate::session) mod grid_turns;
pub(in crate::session) mod outgoing;
mod request;
mod saving;
mod settlement;
mod submission;
#[cfg(test)]
mod submission_tests;
pub(crate) mod turns;
mod unsent;

use std::sync::Arc;

use akort_client::{ClientError, QueueEdit, StoreSnapshot};
use gpui::{App, Context};

#[cfg(any(test, feature = "test-support"))]
use super::interests::COORDINATOR_QUEUE;
use super::{DesktopSession, failures::Failure};
use crate::composer::delivery::{self, ActiveTurn, TurnState};
use crate::v1;
use akort_ui_kit::theme::AgentState;
#[doc(hidden)]
pub use follow::{Followed, Retry};
pub use outgoing::{OutgoingMessage, OutgoingPhase};
use request::Delivery;
pub(crate) use submission::ComposerSubmission;
use submission::Outgoing;
#[doc(hidden)]
pub use submission::SubmissionStatus;

enum ReplaceOutcome {
    Superseded,
    Sent(Box<Result<v1::Receipt, ClientError>>),
}

/// The version of a queued prompt that an editor was opened on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct QueueItemBase {
    #[doc(hidden)]
    pub item_id: String,
    #[doc(hidden)]
    pub revision: u64,
    #[doc(hidden)]
    pub preview: String,
}

impl QueueItemBase {
    #[doc(hidden)]
    pub fn of(snapshot: &StoreSnapshot, item_id: &str) -> Option<Self> {
        let item = snapshot.queue.get(item_id)?;
        Some(Self {
            item_id: item_id.to_owned(),
            revision: item.r#ref.as_ref().map_or(0, |r| r.revision),
            preview: item.text_preview.clone(),
        })
    }

    /// True once `snapshot` holds a later version, or none; an older snapshot proves nothing.
    #[doc(hidden)]
    pub fn is_superseded(&self, snapshot: &StoreSnapshot) -> bool {
        Self::of(snapshot, &self.item_id).is_none_or(|now| {
            now.revision > self.revision
                || now.revision == self.revision && now.preview != self.preview
        })
    }
}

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

    /// Latest turn observed on `thread_id`, used to fence Steer and Stop against stale turns.
    pub fn current_turn(&self, thread_id: &str) -> Option<String> {
        self.turns.latest(&self.snapshot, thread_id)
    }

    fn is_transcript_current(&self, thread_id: &str) -> bool {
        self.turns.is_current(&self.snapshot, thread_id)
    }

    /// Takes `interest_id` and the Coordinator queue for `thread_id` as given, without opening them on the store.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn assume_transcript_interest(&self, interest_id: &str, thread_id: &str) {
        let queue = Some((COORDINATOR_QUEUE.to_owned(), 0));
        self.turns
            .cover_from(&self.store, interest_id, thread_id, 0, queue);
    }

    /// The turn `thread_id` is on, known only while a live interest keeps its transcript current.
    pub fn known_turn(&self, thread_id: &str) -> Option<String> {
        self.is_transcript_current(thread_id)
            .then(|| self.current_turn(thread_id))
            .flatten()
    }

    /// Why the open chats of `thread_id` cannot load its messages.
    #[doc(hidden)]
    pub fn transcript_failure(&self, thread_id: &str) -> Option<Arc<str>> {
        self.turns.load_failure(&self.snapshot, thread_id)
    }

    pub fn turn_state(&self, thread_id: &str) -> TurnState {
        if !self.is_thread_running(thread_id) {
            return TurnState::Idle;
        }
        self.identified_turn(thread_id)
            .map_or(TurnState::Loading, TurnState::Running)
    }

    fn identified_turn(&self, thread_id: &str) -> Option<ActiveTurn> {
        Some(ActiveTurn {
            agent_id: self.agent_id_for_thread(thread_id)?,
            turn_id: self.known_turn(thread_id)?,
        })
    }

    /// The turn a restart would replace: the running one, or the last one of an agent that waits.
    fn restart_turn(&self, thread_id: &str) -> TurnState {
        match self.agent_for_thread(thread_id).and_then(Self::agent_state) {
            Some(AgentState::Waiting | AgentState::NeedsYou) => {
                match self.identified_turn(thread_id) {
                    Some(turn) => TurnState::Running(turn),
                    None if self.is_transcript_current(thread_id) => TurnState::Idle,
                    None => TurnState::Loading,
                }
            }
            _ => self.turn_state(thread_id),
        }
    }

    /// The mode Send and Enter perform: the selection for the running turn, else Queue, or Auto when idle.
    pub fn delivery_mode(&self, thread_id: &str, cx: &App) -> v1::SendDeliveryMode {
        delivery::effective_delivery_mode(thread_id, &self.turn_state(thread_id), cx)
    }

    /// Picks `mode` for the running turn only; returns false when there is no turn it could name.
    pub fn select_delivery_mode(
        &mut self,
        thread_id: &str,
        mode: v1::SendDeliveryMode,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.turn_state(thread_id) {
            TurnState::Running(turn) => delivery::select_delivery_mode(thread_id, turn, mode, cx),
            TurnState::Loading if !delivery::acts_on_turn(mode) => {
                delivery::clear_selection(thread_id, cx);
            }
            TurnState::Loading | TurnState::Idle => return false,
        }
        cx.notify();
        true
    }

    /// "Steer now" from an agent menu: the same turn-bound selection the mode control makes.
    pub(super) fn select_steer_for_thread(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        if self.select_delivery_mode(thread_id, self.steer_delivery_mode(), cx) {
            return;
        }
        let (title, detail) = if self.is_thread_running(thread_id) {
            (delivery::TURN_LOADING, "Choose Steer once it has loaded")
        } else {
            (delivery::NO_TURN, "Send starts a new one")
        };
        self.push_info_toast(title, Some(detail.into()), cx);
    }

    /// Runs for every new snapshot; it notifies itself, because observers of the store see neither change.
    pub(super) fn reconcile_delivery_selections(&mut self, cx: &mut Context<Self>) {
        if delivery::reconcile_selections(cx, |thread_id| self.turn_state(thread_id)) {
            cx.notify();
        }
        self.reconcile_outgoing(cx);
    }

    pub fn clear_context_for_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let rpc = self.store.clear_context(&thread_id);
        self.run_receipt_with_toast(
            "clear context",
            rpc,
            Some(akort_chat_ux::CONTEXT_CLEARED_MARKER_LABEL),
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
        let Some(submission) = self.begin_submission(thread_id, cx) else {
            return;
        };
        self.show_as_draft(thread_id, &draft, cx);
        let submission = submission.clearing(self.draft_book.generation(thread_id));
        let outgoing = Outgoing {
            label: "clear context",
            body: String::new(),
            delivery: Delivery::ClearContext,
            handoff: None,
            accepted_notice: Some(akort_chat_ux::CONTEXT_CLEARED_MARKER_LABEL),
        };
        self.launch_submission(submission, outgoing, cx);
    }

    #[doc(hidden)]
    pub fn edit_queue_item(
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

    /// Replaces a queued prompt unless it changed since `base`.
    #[doc(hidden)]
    pub fn replace_queue_item(
        &mut self,
        base: QueueItemBase,
        text: String,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<v1::Receipt>, &mut Context<Self>) + 'static,
    ) {
        let store = self.store.clone();
        let handle = self.rt.spawn(async move {
            if base.is_superseded(&store.snapshot()) {
                return ReplaceOutcome::Superseded;
            }
            ReplaceOutcome::Sent(Box::new(
                store
                    .edit_queue_at(&base.item_id, base.revision, QueueEdit::Replace(text))
                    .await,
            ))
        });
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                let receipt = match outcome {
                    Ok(ReplaceOutcome::Superseded) => {
                        session.report_failure(
                            Failure::input(
                                "edit queue: conflict: this prompt changed; nothing was saved",
                            ),
                            cx,
                        );
                        None
                    }
                    Ok(ReplaceOutcome::Sent(sent)) => session
                        .settle_receipt_outcome(
                            "edit queue",
                            Ok(*sent),
                            |message| Failure::action(message, None),
                            cx,
                        )
                        .ok(),
                    Err(join) => session
                        .settle_receipt_outcome(
                            "edit queue",
                            Err(join),
                            |message| Failure::action(message, None),
                            cx,
                        )
                        .ok(),
                };
                on_done(session, receipt, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Final: the client holds only a preview of the prompt, so views confirm first and offer no Undo.
    #[doc(hidden)]
    pub fn remove_queue_item(&mut self, item_id: &str, cx: &mut Context<Self>) {
        self.edit_queue_item(item_id, QueueEdit::Remove, cx, |session, cx| {
            session.push_info_toast("Removed queued prompt", None, cx);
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
            self.report_failure(
                Failure::input("Thread title cannot be empty").with_toast(),
                cx,
            );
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
