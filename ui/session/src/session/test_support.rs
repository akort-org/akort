//! What tests outside the session need of its private state.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{Context, SharedString};

use super::request_answers::SentAnswer;
use super::{DesktopSession, ToastKind, ToastUndoAction, interests};
use crate::v1;

#[doc(hidden)]
pub const COORDINATOR_QUEUE: &str = interests::COORDINATOR_QUEUE;
#[doc(hidden)]
pub const COORDINATOR_TRANSCRIPT: &str = interests::COORDINATOR_TRANSCRIPT;

impl DesktopSession {
    /// Takes `next` in as the store listener does.
    #[doc(hidden)]
    pub fn publish_for_test(&mut self, next: Arc<StoreSnapshot>, cx: &mut Context<Self>) {
        self.receive_store_snapshot(next, cx);
    }

    /// Publishes the revision after the one shown, changed by `edit`.
    #[doc(hidden)]
    pub fn publish_edit_for_test(
        &mut self,
        edit: impl FnOnce(&mut StoreSnapshot),
        cx: &mut Context<Self>,
    ) {
        let mut next = (*self.snapshot).clone();
        next.revision += 1;
        edit(&mut next);
        self.publish_for_test(Arc::new(next), cx);
    }

    /// Interests that follow the transcript of `thread_id`.
    #[doc(hidden)]
    pub fn covering_for_test(&self, thread_id: &str) -> Vec<String> {
        self.turns.covering(thread_id)
    }

    #[doc(hidden)]
    pub fn fail_outgoing_for_test(
        &mut self,
        request_id: &str,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        self.fail_outgoing(request_id, reason, cx);
    }

    /// The host accepts that `request_id`, a model approval, was denied.
    #[doc(hidden)]
    pub fn accept_model_denial_for_test(&mut self, request_id: &str) {
        let receipt = v1::Receipt::default();
        self.record_accepted(request_id, &SentAnswer::DenyModel, &receipt);
    }

    /// The host answers a check with this newer version of a request, as it does before the snapshot catches up.
    #[doc(hidden)]
    pub fn keep_host_row_for_test(
        &mut self,
        request_id: &str,
        row: v1::OwnerRequest,
        cx: &mut Context<Self>,
    ) {
        self.keep_host_row(request_id, row);
        cx.notify();
    }

    #[doc(hidden)]
    pub fn set_last_error_for_test(&mut self, error: Option<String>) {
        self.last_error.set_for_test(error);
    }

    #[doc(hidden)]
    pub fn push_toast_for_test(
        &mut self,
        kind: ToastKind,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        action_label: Option<SharedString>,
        undo: Option<ToastUndoAction>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(kind, title, detail, action_label, undo, cx)
    }

    #[doc(hidden)]
    pub fn clear_toasts_for_test(&mut self) {
        self.toasts.clear_for_test();
        self.toast_timers.clear_for_test();
    }
}
