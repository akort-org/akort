//! The one send path of every composer: one submission per thread at a time, one receipt handler.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use akort_client::{AkortStore, ClientError, Rpc, SendOptions};
use gpui::{App, Context, Global};

use super::super::{
    AgentTarget, DesktopSession, ReceiptOutcome, classify_receipt, to_proto_context_policy,
};
use crate::v1;
use crate::views::agent_chat::{self, delivery};
use crate::views::coordinator;

/// A send without a receipt by then is reported as failed, so the composer never stays locked.
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct ThreadsInFlight(Rc<RefCell<HashSet<String>>>);

impl Global for ThreadsInFlight {}

/// Held while `thread_id` has a send in flight; dropping it is the only release, whatever the outcome.
#[derive(Debug)]
struct SubmissionGuard {
    thread_id: String,
    in_flight: Rc<RefCell<HashSet<String>>>,
}

impl SubmissionGuard {
    fn acquire(thread_id: &str, cx: &mut App) -> Option<Self> {
        let in_flight = Rc::clone(&cx.default_global::<ThreadsInFlight>().0);
        let acquired = in_flight.borrow_mut().insert(thread_id.to_owned());
        acquired.then(|| Self {
            thread_id: thread_id.to_owned(),
            in_flight,
        })
    }
}

impl Drop for SubmissionGuard {
    fn drop(&mut self) {
        self.in_flight.borrow_mut().remove(&self.thread_id);
    }
}

fn is_submitting(thread_id: &str, cx: &App) -> bool {
    cx.try_global::<ThreadsInFlight>()
        .is_some_and(|threads| threads.0.borrow().contains(thread_id))
}

/// What one send took from the composer; only its accepted receipt clears it.
#[derive(Debug)]
pub(crate) struct ComposerSubmission {
    guard: SubmissionGuard,
    draft: String,
    turn: Option<delivery::ActiveTurn>,
    selection: Option<delivery::DeliverySelection>,
    pub(crate) citations: Vec<v1::MessageCitation>,
    pub(crate) attachment_ids: Vec<String>,
}

impl ComposerSubmission {
    pub(crate) fn thread_id(&self) -> &str {
        &self.guard.thread_id
    }
}

/// `rpc`, or an error once no receipt came within [`RECEIPT_TIMEOUT`].
pub(in crate::session) async fn bounded_receipt(
    rpc: Rpc<v1::Receipt>,
) -> Result<v1::Receipt, ClientError> {
    receipt_within(rpc, RECEIPT_TIMEOUT).await
}

async fn receipt_within(
    rpc: Rpc<v1::Receipt>,
    limit: Duration,
) -> Result<v1::Receipt, ClientError> {
    tokio::time::timeout(limit, rpc).await.unwrap_or_else(|_| {
        Err(ClientError::Transport(format!(
            "no receipt within {}s; check the thread before sending again",
            limit.as_secs()
        )))
    })
}

impl DesktopSession {
    pub fn is_submitting(&self, thread_id: &str, cx: &App) -> bool {
        is_submitting(thread_id, cx)
    }

    /// Claims `thread_id` for one send of `draft`; `None` when an earlier send still has no receipt.
    pub(crate) fn begin_submission(
        &mut self,
        thread_id: &str,
        draft: String,
        cx: &mut Context<Self>,
    ) -> Option<ComposerSubmission> {
        let Some(guard) = SubmissionGuard::acquire(thread_id, cx) else {
            self.push_info_toast("Still sending the previous message…", None, cx);
            return None;
        };
        cx.notify();
        let turn = self.active_turn(thread_id);
        let selection = delivery::current_selection(thread_id, turn.as_ref(), cx);
        Some(ComposerSubmission {
            guard,
            draft,
            turn,
            selection,
            citations: Vec::new(),
            attachment_ids: Vec::new(),
        })
    }

    /// `mode`, unless it acts on a turn that ended after the submission was made.
    pub(crate) fn mode_at_dispatch(
        &mut self,
        submission: &ComposerSubmission,
        mode: v1::SendDeliveryMode,
        cx: &mut Context<Self>,
    ) -> v1::SendDeliveryMode {
        use v1::SendDeliveryMode as Mode;
        let now = self.active_turn(submission.thread_id());
        let same_turn = match (&submission.turn, &now) {
            (Some(then), Some(now)) => then.is_same(now),
            (None, None) => true,
            _ => false,
        };
        if same_turn || !matches!(mode, Mode::Steer | Mode::Restart) {
            return mode;
        }
        let (fallback, notice) = if now.is_some() {
            (Mode::Queue, "The turn changed — message queued instead")
        } else {
            (Mode::Auto, "The turn ended — message sent normally")
        };
        self.push_info_toast(notice, None, cx);
        fallback
    }

    /// Sends `body` with a locally staged route switch applied first, if there is one.
    pub(crate) fn dispatch_submission(
        &mut self,
        submission: ComposerSubmission,
        body: String,
        options: SendOptions,
        cx: &mut Context<Self>,
    ) {
        let label = if options.attachment_refs.is_empty() {
            "send"
        } else {
            "send with attachments"
        };
        let thread_id = submission.thread_id().to_owned();
        self.dispatch_with_staged_handoff(
            label,
            submission,
            move |store| store.send_message_with_options(&thread_id, &body, options),
            cx,
        );
    }

    /// Sends or steers a grid pane's draft; panes show no mode control, so the shortcut alone decides.
    pub(crate) fn submit_pane_draft(
        &mut self,
        target: &AgentTarget,
        text: &str,
        steer: bool,
        cx: &mut Context<Self>,
    ) {
        let body = text.trim().to_owned();
        if body.is_empty() {
            return;
        }
        let draft = self.expected_draft_snapshot(&target.thread_id, text);
        let Some(submission) = self.begin_submission(&target.thread_id, draft, cx) else {
            return;
        };
        if !steer {
            let thread_id = target.thread_id.clone();
            self.dispatch_with_staged_handoff(
                "send",
                submission,
                move |store| store.enter_message(&thread_id, &body),
                cx,
            );
            return;
        }
        let Some(turn) = self.current_turn(&target.thread_id) else {
            return self.fail("steer: no active turn", cx);
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let rpc = self
            .store
            .steer_agent(&target.agent_id, &turn, method, Some(body), None);
        self.run_submission("steer", rpc, submission, cx, |_, _, _| {});
    }

    fn dispatch_with_staged_handoff(
        &mut self,
        label: &'static str,
        submission: ComposerSubmission,
        send: impl FnOnce(AkortStore) -> Rpc<v1::Receipt> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let staged = self
            .agent_id_for_thread(submission.thread_id())
            .and_then(|agent_id| {
                let handoff = self.take_local_staged_handoff(&agent_id)?;
                Some((agent_id, handoff))
            });
        let Some((agent_id, handoff)) = staged else {
            return self.run_submission(label, send(store), submission, cx, |_, _, _| {});
        };
        let route = handoff.target_route.clone();
        let policy = to_proto_context_policy(handoff.context_mode);
        let account = (!handoff.account_key.is_empty()).then(|| handoff.account_key.clone());
        let agent_for_rpc = agent_id.clone();
        let rpc: Rpc<v1::Receipt> = Box::pin(async move {
            let timing = v1::RouteApplyTiming::Immediate;
            let switched = store
                .set_agent_route(&agent_for_rpc, route, policy, timing, account)
                .await?;
            match classify_receipt("switch route", &switched) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => send(store).await,
                ReceiptOutcome::Rejected(_) | ReceiptOutcome::Failed(_) => Ok(switched),
            }
        });
        self.run_submission(label, rpc, submission, cx, move |session, accepted, cx| {
            if accepted {
                let title = format!("Switched to {} and sent", handoff.display_label);
                session.push_info_toast(title, None, cx);
            } else {
                session.staged_handoffs.entry(agent_id).or_insert(handoff);
            }
        });
    }

    /// Every composer receipt ends here; `after` learns whether it was accepted.
    pub(super) fn run_submission(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
        after: impl FnOnce(&mut Self, bool, &mut Context<Self>) + 'static,
    ) {
        let rpc: Rpc<v1::Receipt> = Box::pin(bounded_receipt(rpc));
        self.run_receipt_with_result(label, rpc, cx, move |session, result, cx| {
            let accepted = result.is_ok();
            match result {
                Ok(_) => session.accept_submission(submission, cx),
                Err(message) => {
                    drop(submission);
                    session.push_error_toast(message, None, cx);
                }
            }
            after(session, accepted, cx);
        });
    }

    fn accept_submission(&mut self, submission: ComposerSubmission, cx: &mut Context<Self>) {
        let thread_id = submission.thread_id();
        if let Some(selection) = &submission.selection {
            delivery::consume_selection(thread_id, selection, cx);
        }
        if self.clear_thread_draft_if_unchanged(thread_id, &submission.draft, cx) {
            agent_chat::clear_composer_inputs(thread_id, &submission.draft, cx);
            coordinator::clear_coordinator_inputs(thread_id, &submission.draft, cx);
        }
        agent_chat::citations::remove_matching_citations(thread_id, &submission.citations, cx);
        agent_chat::discard_sent_attachments(thread_id, &submission.attachment_ids, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn guard_is_per_thread_and_released_by_drop(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let first = SubmissionGuard::acquire("a", cx).expect("free thread");
            assert!(SubmissionGuard::acquire("a", cx).is_none());
            assert!(
                is_submitting("a", cx),
                "a refused claim must not release it"
            );
            assert!(SubmissionGuard::acquire("b", cx).is_some());
            assert!(!is_submitting("b", cx));
            drop(first);
            assert!(!is_submitting("a", cx));
        });
    }

    #[gpui::test]
    async fn guard_is_released_when_its_task_is_dropped(cx: &mut gpui::TestAppContext) {
        let guard = cx.update(|cx| SubmissionGuard::acquire("a", cx).expect("free thread"));
        let task = cx.spawn(async move |_| {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        cx.run_until_parked();
        assert!(cx.update(|cx| is_submitting("a", cx)));
        drop(task);
        cx.run_until_parked();
        assert!(!cx.update(|cx| is_submitting("a", cx)));
    }

    #[test]
    fn a_send_without_a_receipt_fails_after_the_limit() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let never: Rpc<v1::Receipt> = Box::pin(std::future::pending());
        let outcome = rt.block_on(receipt_within(never, Duration::from_millis(5)));
        assert!(matches!(outcome, Err(ClientError::Transport(m)) if m.contains("no receipt")));
    }

    #[gpui::test]
    fn restart_submitted_for_a_turn_that_ended_during_uploads_is_queued(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::{ENV_LOCAL, THREAD_COORDINATOR};
        use akort_client::{BackendMode, DeviceScope, connect};
        use gpui::AppContext as _;
        use v1::SendDeliveryMode as Mode;

        let rt = std::sync::Arc::new(tokio::runtime::Runtime::new().unwrap());
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.unwrap();
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = crate::session::bootstrap_store(&store).await.unwrap();
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "shadow",
                mission_id,
                false,
                cx,
            )
        });
        let submission = session.update(cx, |s, cx| {
            let submission = s
                .begin_submission(THREAD_COORDINATOR, "again".to_owned(), cx)
                .expect("free thread");
            for mode in [Mode::Restart, Mode::Queue] {
                assert_eq!(s.mode_at_dispatch(&submission, mode, cx), mode);
            }
            submission
        });
        let old = session.read_with(cx, |s, _| s.current_turn(THREAD_COORDINATOR));
        let options = SendOptions {
            delivery_mode: Some(Mode::Restart),
            ..Default::default()
        };
        rt.block_on(store.send_message_with_options(THREAD_COORDINATOR, "new turn", options))
            .expect("restart accepted");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while session.read_with(cx, |s, _| s.current_turn(THREAD_COORDINATOR)) == old {
            assert!(std::time::Instant::now() < deadline, "no new turn");
            rt.block_on(async { tokio::time::sleep(Duration::from_millis(5)).await });
            cx.run_until_parked();
        }
        session.update(cx, |s, cx| {
            assert_eq!(
                s.mode_at_dispatch(&submission, Mode::Restart, cx),
                Mode::Queue
            );
            assert!(s.toasts.iter().any(|t| t.title.contains("queued instead")));
        });
    }
}
