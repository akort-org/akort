//! A send whose reply is late, lost or refused: settled once, by its own request, and never sent twice.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_client::shadow::atlas::{
    ACCOUNT_CLAUDE_MAX, AGENT_MAP_VIEW, ENV_LOCAL, HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE,
    THREAD_COORDINATOR,
};
use akort_client::{
    ClientError, DeviceScope, DeviceStorage, LocalBatch, LocalState, MemoryDeviceStorage,
    QueueEdit, Rpc, ScenarioInput, SendOptions,
};
use akort_gpui::session::{
    AgentTarget, HandoffContextMode, HandoffTiming, OutgoingPhase, StagedHandoff,
};
use akort_gpui::v1::{self, SendDeliveryMode as Mode};
use akort_gpui::views::agent_chat::{
    citations, clear_staged_attachments, stage_pasted_image, staged_attachments,
};
use gpui::{Image, ImageFormat, Modifiers, TestAppContext};
use tokio::sync::oneshot;

use crate::harness::*;
use crate::refusing_client::{Fault, Faults, RefusingClient};

const WAITING: &str = "composer-awaiting-reply";

const UPLOAD: &str = "stage_batch";
const SEND: &str = "send";

struct Hold {
    method: &'static str,
    started: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// Device storage that can be slow or fail; the store records every command here before sending it.
#[derive(Default)]
struct FaultyStorage {
    inner: MemoryDeviceStorage,
    hold: Mutex<Option<Hold>>,
    /// Forgetting an answered send fails while set; its IDs are kept in `sends`.
    fail_cleanup: AtomicBool,
    sends: Mutex<Vec<String>>,
}

impl FaultyStorage {
    /// Returns when the next `method` is recorded, and what lets it go on.
    fn hold_next(&self, method: &'static str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let ((started, on_start), (go, release)) = (oneshot::channel(), oneshot::channel());
        *self.hold.lock().unwrap() = Some(Hold {
            method,
            started,
            release,
        });
        (on_start, go)
    }
}

impl DeviceStorage for FaultyStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.inner.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        let records = |method: &str| batch.put_intents.iter().any(|i| i.method == method);
        let held = self.hold.lock().unwrap().take_if(|h| records(h.method));
        let mut sends = self.sends.lock().unwrap();
        let recorded = batch.put_intents.iter().filter(|i| i.method == SEND);
        sends.extend(recorded.map(|i| i.client_request_id.clone()));
        let forgets_send = batch.remove_intents.iter().any(|id| sends.contains(id));
        if forgets_send && self.fail_cleanup.load(Ordering::SeqCst) {
            return Box::pin(async { Err(ClientError::DeviceStorage("disk full".into())) });
        }
        let commit = self.inner.commit(batch);
        Box::pin(async move {
            if let Some(hold) = held {
                hold.started.send(()).ok();
                hold.release.await.ok();
            }
            commit.await
        })
    }
}

struct Chat {
    h: Harness,
    faults: Arc<Faults>,
    storage: Arc<FaultyStorage>,
    target: AgentTarget,
}

impl Chat {
    fn open(cx: &mut TestAppContext) -> Self {
        let faults = Arc::new(Faults::default());
        let shared = faults.clone();
        let storage = Arc::new(FaultyStorage::default());
        let wrap = |inner| {
            Arc::new(RefusingClient {
                inner,
                faults: shared,
            }) as Arc<dyn akort_client::AkortClient>
        };
        let mut h = open_harness_on(cx, wrap, storage.clone());
        let target = open_inline(&mut h, AGENT_MAP_VIEW);
        let mut chat = Self {
            h,
            faults,
            storage,
            target,
        };
        chat.wait_for_turn();
        focus_inline(&mut chat.h, &chat.target.thread_id);
        chat
    }

    fn tid(&self) -> String {
        self.target.thread_id.clone()
    }

    fn wait_for_turn(&mut self) {
        let tid = self.tid();
        pump_until(&mut self.h, |s| s.known_turn(&tid).is_some());
    }

    fn plan(&self, faults: impl IntoIterator<Item = Fault>) {
        self.faults.next.lock().unwrap().extend(faults);
    }

    fn sent(&self) -> Vec<String> {
        self.faults.sent.lock().unwrap().clone()
    }

    fn select(&mut self, mode: Mode) -> bool {
        let tid = self.tid();
        let picked = self.h.session.update(&mut self.h.vcx, |s, cx| {
            s.select_delivery_mode(&tid, mode, cx)
        });
        self.h.vcx.run_until_parked();
        picked
    }

    fn mode(&self) -> Mode {
        self.h.session.read_with(&self.h.vcx, |s, cx| {
            s.delivery_mode(&self.target.thread_id, cx)
        })
    }

    fn is_submitting(&self) -> bool {
        self.h.session.read_with(&self.h.vcx, |s, cx| {
            s.is_submitting(&self.target.thread_id, cx)
        })
    }

    fn submit(&mut self, text: &str) {
        self.h.vcx.simulate_input(text);
        self.h.vcx.simulate_keystrokes("enter");
    }

    fn pump(&mut self) {
        for _ in 0..5 {
            pump_once(&self.h);
            self.h.vcx.run_until_parked();
        }
    }

    fn wait_until_sent(&mut self, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut pass = 0u32;
        self.h.vcx.run_until_parked();
        loop {
            if self.sent().len() >= count {
                return self.h.vcx.run_until_parked();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "only {} requests were sent",
                self.sent().len()
            );
            self.pump();
            pass = pass.saturating_add(1);
            if pass >= 32 {
                self.h
                    .rt
                    .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
            }
        }
    }

    fn wait_until_settled(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut pass = 0u32;
        self.h.vcx.run_until_parked();
        loop {
            if !self.is_submitting() {
                return self.h.vcx.run_until_parked();
            }
            assert!(std::time::Instant::now() < deadline, "never settled");
            self.pump();
            pass = pass.saturating_add(1);
            if pass >= 32 {
                self.h
                    .rt
                    .block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
            }
        }
    }

    fn pass_a_minute(&mut self) {
        self.h.vcx.executor().advance_clock(Duration::from_secs(61));
        self.h.vcx.run_until_parked();
    }

    fn shows_waiting(&mut self) -> bool {
        self.h.vcx.debug_bounds(WAITING).is_some()
    }

    fn draft(&self) -> String {
        draft(&self.h, &self.target.thread_id)
    }

    /// Whether `text` waits in the conversation, and only there, for the reply to its request.
    fn assert_waits_as_a_row(&self, text: &str) {
        self.h.session.read_with(&self.h.vcx, |s, cx| {
            let rows: Vec<_> = s.outgoing_in(&self.target.thread_id).collect();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].body, text);
            assert_eq!(s.outgoing_phase(rows[0], cx), OutgoingPhase::AwaitingReply);
        });
        assert_eq!(self.draft(), "");
    }

    fn count(&self, method: &str) -> u64 {
        self.h.session.read_with(&self.h.vcx, |s, _| {
            s.shadow.as_ref().unwrap().dispatch_count(method)
        })
    }

    fn texts(&self, text: &str) -> usize {
        self.h.session.read_with(&self.h.vcx, |s, _| {
            s.snapshot
                .transcript
                .values()
                .filter(|item| {
                    matches!(&item.body, Some(v1::transcript_item::Body::Text(seg)) if seg.text == text)
                })
                .count()
        })
    }

    /// A new turn started by another client, past this window's composers.
    fn restart_elsewhere(&mut self, text: &str) {
        let shadow_send = self.h.session.read_with(&self.h.vcx, |s, _| {
            let options = SendOptions {
                delivery_mode: Some(Mode::Restart),
                ..Default::default()
            };
            s.store
                .send_message_with_options(&self.target.thread_id, text, options)
        });
        self.h.rt.block_on(shadow_send).expect("restart accepted");
    }

    fn known_turn(&self) -> Option<String> {
        self.h
            .session
            .read_with(&self.h.vcx, |s, _| s.known_turn(&self.target.thread_id))
    }

    /// Another client starts a new turn, and this window has seen it.
    fn change_turn(&mut self, text: &str) -> Option<String> {
        let (tid, before) = (self.tid(), self.known_turn());
        self.restart_elsewhere(text);
        pump_until(&mut self.h, |s| {
            s.known_turn(&tid).is_some_and(|now| Some(now) != before)
        });
        self.known_turn()
    }

    fn toasts(&self, needle: &str) -> usize {
        self.h.session.read_with(&self.h.vcx, |s, _| {
            s.toasts.iter().filter(|t| t.title.contains(needle)).count()
        })
    }

    /// `text` waits in the queue exactly once and never reached a turn.
    fn assert_only_queued(&self, text: &str) {
        let tid = self.tid();
        let waiting = queued(&self.h, &tid);
        assert_eq!(waiting.iter().filter(|q| *q == text).count(), 1);
        assert_eq!(self.texts(text), 0);
        assert_eq!(self.toasts("message queued instead"), 1);
        assert_eq!(self.draft(), "");
    }

    fn quote(&mut self) {
        let tid = self.tid();
        let citation = v1::MessageCitation {
            source_item_id: "m-1".into(),
            quoted_text: "quoted".into(),
            end_offset: 6,
            ..Default::default()
        };
        self.h.vcx.update(|_, cx| {
            cx.default_global::<citations::ComposerCitationsState>()
                .attach_citation(&tid, citation)
                .expect("citation attached");
        });
    }

    fn stage_png(&mut self) {
        let tid = self.tid();
        self.h.vcx.update(|_, cx| {
            let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
            stage_pasted_image(&tid, &png, cx).expect("stage png");
        });
    }

    fn quotes(&mut self) -> usize {
        let tid = self.tid();
        self.h.vcx.update(|_, cx| {
            cx.global::<citations::ComposerCitationsState>()
                .citations_for_thread(&tid)
                .len()
        })
    }

    fn click(&mut self, selector: &'static str) {
        self.h
            .session
            .update(&mut self.h.vcx, |s, _| s.clear_toasts_for_test());
        self.h.vcx.update(|window, _| window.refresh());
        self.h.vcx.run_until_parked();
        let bounds = self
            .h
            .vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("no {selector}"));
        self.h
            .vcx
            .simulate_click(bounds.center(), Modifiers::none());
        self.h.vcx.run_until_parked();
    }
}

#[gpui::test]
fn a_restart_accepted_after_the_notice_and_a_retry_runs_once(cx: &mut TestAppContext) {
    for quoted in [false, true] {
        let mut chat = Chat::open(cx);
        assert!(chat.select(Mode::Restart));
        if quoted {
            chat.quote();
        }
        let (release, held) = oneshot::channel();
        chat.plan([Fault::HoldRequest(held)]);
        chat.submit("Only one restart");
        chat.wait_until_sent(1);
        assert!(!chat.shows_waiting());

        chat.pass_a_minute();
        assert!(chat.is_submitting(), "the first request is still open");
        assert!(chat.shows_waiting());
        chat.assert_waits_as_a_row("Only one restart");

        chat.h.vcx.simulate_keystrokes("enter");
        chat.wait_until_sent(2);
        chat.wait_until_settled();
        assert!(!chat.shows_waiting());
        release.send(()).expect("the first request still waits");
        chat.pump();

        let sent = chat.sent();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1], "a retry repeats the same request");
        assert_eq!(chat.count("send") + chat.count("steer"), 1, "{quoted}");
        assert_eq!(chat.texts("Only one restart"), 1);
        assert_eq!(chat.draft(), "");
        assert_eq!(chat.mode(), Mode::Queue);
        if quoted {
            assert_eq!(chat.quotes(), 0);
        }
    }
}

#[gpui::test]
fn a_retry_after_the_restart_took_effect_does_not_queue_a_second_message(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    assert!(chat.select(Mode::Restart));
    chat.quote();
    let before = chat
        .h
        .session
        .read_with(&chat.h.vcx, |s, _| s.known_turn(&chat.target.thread_id));
    chat.faults.hide_receipts.store(true, Ordering::SeqCst);
    let (_release, held) = oneshot::channel();
    chat.plan([Fault::HoldReply(held)]);
    chat.submit("Restart with quote");
    let tid = chat.tid();
    pump_until(&mut chat.h, |s| {
        s.known_turn(&tid).is_some_and(|now| Some(now) != before)
    });
    chat.pass_a_minute();
    assert!(chat.is_submitting() && chat.shows_waiting());

    chat.faults.hide_receipts.store(false, Ordering::SeqCst);
    chat.h.vcx.simulate_keystrokes("enter");
    chat.wait_until_settled();
    assert_eq!(chat.count("send"), 1);
    assert_eq!(chat.texts("Restart with quote"), 1);
    assert!(!queued(&chat.h, &tid).contains(&"Restart with quote".to_owned()));
    assert_eq!(chat.toasts("had already restarted the turn"), 1);
    assert_eq!(chat.toasts("queued instead"), 0);
    assert_eq!(chat.draft(), "");
    assert_eq!(chat.quotes(), 0);
}

#[gpui::test]
fn a_late_rejection_keeps_the_draft(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    assert!(chat.select(Mode::Restart));
    let (release, held) = oneshot::channel();
    chat.plan([Fault::HoldRequest(held)]);
    chat.submit("For the old turn");
    chat.wait_until_sent(1);
    chat.restart_elsewhere("A newer turn");
    chat.pass_a_minute();
    assert!(chat.is_submitting());

    release.send(()).expect("request still waits");
    chat.wait_until_settled();
    assert_eq!(chat.count("steer"), 0, "the host refused the old turn");
    assert_eq!(chat.draft(), "For the old turn");
    assert_eq!(chat.texts("For the old turn"), 0);
    assert!(
        chat.h
            .session
            .read_with(&chat.h.vcx, |s, _| s.last_error.is_some())
    );
    chat.h.vcx.simulate_keystrokes("enter");
    chat.wait_until_settled();
    assert_eq!(chat.draft(), "", "free to send again");
}

#[gpui::test]
fn an_unanswered_send_survives_a_closed_chat_and_is_found_after_reconnecting(
    cx: &mut TestAppContext,
) {
    let mut chat = Chat::open(cx);
    chat.faults.hide_receipts.store(true, Ordering::SeqCst);
    let (_release, held) = oneshot::channel();
    chat.plan([Fault::HoldReply(held)]);
    chat.submit("Is this there?");
    chat.wait_until_sent(1);
    chat.h
        .session
        .update(&mut chat.h.vcx, |s, cx| s.back_to_tree(cx));
    chat.pass_a_minute();

    open_inline(&mut chat.h, AGENT_MAP_VIEW);
    chat.wait_for_turn();
    assert!(chat.is_submitting() && chat.shows_waiting());
    chat.assert_waits_as_a_row("Is this there?");

    chat.faults.hide_receipts.store(false, Ordering::SeqCst);
    let shadow = chat
        .h
        .session
        .read_with(&chat.h.vcx, |s, _| s.shadow.clone().unwrap());
    chat.h
        .rt
        .block_on(shadow.inject(ScenarioInput::DisconnectClients))
        .unwrap();
    chat.wait_until_settled();
    assert_eq!(chat.sent().len(), 1, "looked up, not sent again");
    assert_eq!(chat.draft(), "");
}

#[gpui::test]
fn a_request_that_never_arrived_is_retried_under_its_own_id(cx: &mut TestAppContext) {
    // The store itself repeats a lost queued message once the host says that it never got it.
    for (mode, store_repeats) in [(Mode::Restart, 0), (Mode::Queue, 1)] {
        for with_attachment in [false, true] {
            let case = format!("{mode:?}, attachment: {with_attachment}");
            let mut chat = Chat::open(cx);
            let tid = chat.tid();
            assert!(chat.select(mode));
            if with_attachment {
                chat.stage_png();
            }
            chat.plan([Fault::LoseRequest]);
            chat.plan((0..=store_repeats).map(|_| Fault::Refuse));
            chat.submit("Lost on the way");
            let unattended = 1 + store_repeats;
            chat.wait_until_sent(unattended);
            for _ in 0..50 {
                if chat.shows_waiting() {
                    break;
                }
                chat.pump();
            }
            assert!(chat.shows_waiting(), "no minute needed: {case}");
            assert!(
                chat.is_submitting(),
                "a refused repeat settles nothing: {case}"
            );
            assert_eq!(chat.sent().len(), unattended, "{case}");
            chat.assert_waits_as_a_row("Lost on the way");

            chat.click("agent-chat-queue");
            chat.wait_until_sent(unattended + 1);
            chat.pump();
            assert!(
                chat.is_submitting(),
                "a refused retry says nothing about the first request: {case}"
            );
            chat.click("agent-chat-queue");
            chat.wait_until_settled();
            let sent = chat.sent();
            assert_eq!(sent.len(), unattended + 2, "{case}");
            assert!(sent.iter().all(|id| *id == sent[0]), "{case}");
            assert_eq!(chat.count("send") + chat.count("steer"), 1, "{case}");
            let with_files = chat.faults.attachment_sends.load(Ordering::SeqCst);
            assert_eq!(with_files, if with_attachment { sent.len() } else { 0 });
            assert_eq!(chat.draft(), "");
            if mode == Mode::Queue {
                pump_until(&mut chat.h, |s| !s.snapshot.queue_view(&tid).is_empty());
                assert_eq!(queued(&chat.h, &tid), ["Lost on the way"], "{case}");
            }
            // Staged chips are kept per thread for the whole app, so the next case would see this one's.
            chat.h
                .vcx
                .update(|_, cx| clear_staged_attachments(&tid, cx));
        }
    }
}

#[gpui::test]
fn a_first_try_that_arrives_after_its_queued_retry_does_nothing(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    assert!(chat.select(Mode::Restart));
    chat.quote();
    let (release, held) = oneshot::channel();
    chat.plan([Fault::HoldRequest(held)]);
    chat.submit("Meant for turn one");
    chat.wait_until_sent(1);
    let newer = chat.change_turn("Turn two");
    chat.pass_a_minute();

    chat.h.vcx.simulate_keystrokes("enter");
    chat.wait_until_settled();
    release.send(()).expect("the first try still waits");
    chat.pump();
    let sent = chat.sent();
    assert_eq!(sent.len(), 3, "one of them is the other client's");
    assert_eq!(sent[0], sent[2], "the retry keeps the request id");
    assert_eq!(chat.count("send"), 2);
    assert_eq!(chat.known_turn(), newer, "turn two keeps running");
    chat.assert_only_queued("Meant for turn one");
}

#[gpui::test]
fn a_turn_that_changes_while_the_body_uploads_is_left_alone(cx: &mut TestAppContext) {
    for (mode, clear) in [
        (Mode::Restart, false),
        (Mode::Restart, true),
        (Mode::Steer, false),
    ] {
        let mut chat = Chat::open(cx);
        assert!(chat.select(mode));
        let (started, release) = chat.storage.hold_next(UPLOAD);
        if clear {
            chat.submit("/clear For turn one");
        } else {
            chat.quote();
            chat.submit("For turn one");
        }
        chat.h.rt.block_on(started).expect("the upload started");
        assert_eq!(chat.sent().len(), 0);
        let newer = chat.change_turn("Turn two");
        release.send(()).expect("the upload still waits");
        chat.wait_until_settled();
        chat.pump();

        assert_eq!(chat.sent().len(), 2, "one of them is the other client's");
        assert_eq!(chat.count("send"), 2);
        assert_eq!(chat.known_turn(), newer, "turn two keeps running");
        chat.assert_only_queued("For turn one");
    }
}

#[gpui::test]
fn a_turn_that_changes_during_the_route_switch_is_left_alone(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    chat.h.session.update(&mut chat.h.vcx, |s, _| {
        s.staged_handoffs
            .insert(AGENT_MAP_VIEW.to_owned(), opus_handoff());
    });
    assert!(chat.select(Mode::Restart));
    chat.quote();
    let (release, held) = oneshot::channel();
    chat.plan([Fault::HoldRequest(held)]);
    chat.submit("After the switch");
    chat.wait_until_sent(1);
    let newer = chat.change_turn("Turn two");
    release.send(()).expect("the switch still waits");
    chat.wait_until_settled();
    chat.pump();

    assert_eq!(chat.count("set_agent_route"), 1);
    assert_eq!(chat.toasts("Switched to Claude Opus"), 1);
    assert_eq!(chat.count("send"), 2, "one of them is the other client's");
    assert_eq!(chat.known_turn(), newer, "turn two keeps running");
    chat.assert_only_queued("After the switch");
}

fn opus_handoff() -> StagedHandoff {
    StagedHandoff {
        target_route: v1::RouteTarget {
            environment_id: ENV_LOCAL.to_owned(),
            harness_key: HARNESS_CLAUDE.to_owned(),
            model_key: MODEL_CLAUDE_OPUS.to_owned(),
            pool_key: POOL_CLAUDE.to_owned(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        },
        account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
        display_label: "Claude Opus · Max".to_owned(),
        context_mode: HandoffContextMode::FullContext,
        timing: HandoffTiming::Immediate,
    }
}

#[gpui::test]
fn a_committed_route_switch_is_never_staged_again(cx: &mut TestAppContext) {
    for with_attachment in [false, true] {
        for (faults, switches) in [
            (vec![Fault::None, Fault::Refuse], 1),
            (vec![Fault::Refuse], 0),
        ] {
            let mut chat = Chat::open(cx);
            let tid = chat.tid();
            chat.h.session.update(&mut chat.h.vcx, |s, _| {
                s.staged_handoffs
                    .insert(AGENT_MAP_VIEW.to_owned(), opus_handoff());
            });
            chat.plan(faults);
            if with_attachment {
                chat.stage_png();
            }
            chat.submit("On the new route");
            chat.wait_until_settled();
            assert_eq!(chat.count("set_agent_route"), switches);
            let staged = chat.h.session.read_with(&chat.h.vcx, |s, _| {
                s.staged_handoffs.contains_key(AGENT_MAP_VIEW)
            });
            assert_eq!(staged, switches == 0);
            assert_eq!(chat.draft(), "On the new route");
            let chips = chat
                .h
                .vcx
                .update(|_, cx| staged_attachments(&tid, cx).len());
            assert_eq!(chips, usize::from(with_attachment));
            assert_eq!(chat.count(SEND), 0);
            assert_eq!(chat.sent().len() as u64, switches + 1);
            let with_files = chat.faults.attachment_sends.load(Ordering::SeqCst);
            assert_eq!(with_files, usize::from(with_attachment && switches == 1));
            // Staged chips are kept per thread for the whole app, so the next case would see this one's.
            chat.h
                .vcx
                .update(|_, cx| clear_staged_attachments(&tid, cx));
        }
    }
}

#[gpui::test]
fn no_mode_is_bound_while_the_turn_is_unknown(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    let tid = chat.tid();
    assert!(chat.select(Mode::Restart));
    chat.h
        .session
        .update(&mut chat.h.vcx, |s, cx| s.back_to_tree(cx));
    chat.restart_elsewhere("Turn two");
    open_inline(&mut chat.h, AGENT_MAP_VIEW);
    let known = chat
        .h
        .session
        .read_with(&chat.h.vcx, |s, _| s.known_turn(&tid));
    assert_eq!(known, None, "the reopened transcript is still loading");
    assert_eq!(chat.mode(), Mode::Queue);
    for mode in [Mode::Restart, Mode::Steer] {
        assert!(!chat.select(mode), "{mode:?} has no turn to name");
    }
    chat.click("delivery-mode-Restart");
    assert_eq!(chat.mode(), Mode::Queue);

    focus_inline(&mut chat.h, &tid);
    chat.h.vcx.simulate_input("Which turn?");
    chat.h.vcx.simulate_keystrokes(STEER_KEY);
    assert!(!chat.is_submitting());
    assert_eq!(chat.draft(), "Which turn?");
    let refused = chat.h.session.read_with(&chat.h.vcx, |s, _| {
        s.toasts
            .iter()
            .any(|toast| toast.title.contains("Loading this turn"))
    });
    assert!(refused);

    chat.wait_for_turn();
    assert_eq!(chat.mode(), Mode::Queue, "the old pick ended with its turn");
    chat.click("delivery-mode-Restart");
    assert_eq!(chat.mode(), Mode::Restart);
    chat.restart_elsewhere("Turn three");
    pump_until(&mut chat.h, |s| {
        find_text_item(s, &tid, "Turn three").is_some()
    });
    assert_eq!(chat.mode(), Mode::Queue);
}

#[gpui::test]
fn an_accepted_send_counts_even_if_its_local_record_cannot_be_cleared(cx: &mut TestAppContext) {
    // Whether the stored receipt or the storage error is seen first is up to the runtime.
    for _ in 0..8 {
        let mut chat = Chat::open(cx);
        chat.storage.fail_cleanup.store(true, Ordering::SeqCst);
        chat.quote();
        chat.submit("Accepted, then a full disk");
        chat.wait_until_sent(1);
        chat.wait_until_settled();
        assert_eq!(chat.count("send"), 1);
        assert_eq!(chat.draft(), "", "nothing invites a second send");
        assert_eq!(chat.quotes(), 0);
        chat.h.vcx.update(|window, _| window.remove_window());
    }
}

#[gpui::test]
fn saving_a_queued_prompt_never_overwrites_a_newer_one(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    chat.h.session.update(&mut chat.h.vcx, |s, cx| {
        s.back_to_tree(cx);
        s.queue_editor_open = true;
    });
    chat.h.vcx.run_until_parked();
    let (id, original) = chat.h.session.read_with(&chat.h.vcx, |s, _| {
        let first = s.snapshot.queue_view(THREAD_COORDINATOR)[0].clone();
        (first.item_id, first.text.unwrap())
    });
    chat.click("q-edit-0");
    chat.click("q-input-0");
    chat.h.vcx.simulate_keystrokes("end");
    chat.h.vcx.simulate_input(" mine");
    let (started, release) = chat.storage.hold_next(UPLOAD);
    chat.h.vcx.simulate_keystrokes("enter");
    chat.h.rt.block_on(started).expect("the save started");

    let theirs = format!("{original} theirs");
    let competing = chat.h.session.read_with(&chat.h.vcx, |s, _| {
        s.store.edit_queue(&id, QueueEdit::Replace(theirs.clone()))
    });
    chat.h.rt.block_on(competing).expect("the other edit lands");
    release.send(()).expect("the save still waits");
    pump_until(&mut chat.h, |s| s.last_error.is_some());
    chat.pump();
    assert_eq!(queued(&chat.h, THREAD_COORDINATOR)[0], theirs);
    assert_eq!(chat.count("edit_queue"), 1);
}

#[gpui::test]
fn a_mode_refused_by_the_host_keeps_everything_and_can_be_sent_anew(cx: &mut TestAppContext) {
    for mode in [Mode::Restart, Mode::Steer] {
        let mut chat = Chat::open(cx);
        assert!(chat.select(mode));
        chat.quote();
        let (started, release) = chat.storage.hold_next(SEND);
        chat.submit("Only for turn one");
        chat.h.rt.block_on(started).expect("the send is recorded");
        let newer = chat.change_turn("Turn two");
        release.send(()).expect("the send still waits");
        chat.wait_until_settled();
        chat.pump();

        assert_eq!(chat.count("send"), 1, "only the other client's");
        assert_eq!(chat.known_turn(), newer, "turn two keeps running");
        assert_eq!(chat.texts("Only for turn one"), 0);
        assert_eq!(chat.draft(), "Only for turn one");
        assert_eq!(chat.quotes(), 1);
        assert_eq!(
            chat.toasts("The turn changed, so your message was not sent"),
            1
        );

        chat.h.vcx.simulate_keystrokes("enter");
        chat.wait_until_settled();
        chat.pump();
        let sent = chat.sent();
        assert_eq!(sent.len(), 3);
        assert!(sent[2] != sent[0] && sent[2] != sent[1], "a new request");
        assert_eq!(queued(&chat.h, &chat.tid()), ["Only for turn one"]);
        assert_eq!(chat.draft(), "");
    }
}

#[gpui::test]
fn a_retry_after_the_host_refused_the_turn_reports_that_refusal(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    assert!(chat.select(Mode::Restart));
    chat.quote();
    let (started, release) = chat.storage.hold_next(SEND);
    let (_reply, held) = oneshot::channel();
    chat.plan([Fault::None, Fault::HoldReply(held)]);
    chat.faults.hide_receipts.store(true, Ordering::SeqCst);
    chat.submit("Only for turn one");
    chat.h.rt.block_on(started).expect("the send is recorded");
    chat.change_turn("Turn two");
    release.send(()).expect("the send still waits");
    chat.wait_until_sent(2);
    chat.pump();
    chat.pass_a_minute();
    assert!(
        chat.is_submitting(),
        "refused, but the reply is not here yet"
    );

    chat.faults.hide_receipts.store(false, Ordering::SeqCst);
    chat.h.vcx.simulate_keystrokes("enter");
    chat.wait_until_settled();
    chat.pump();
    let sent = chat.sent();
    assert_eq!(
        sent.len(),
        2,
        "the retry finds the answer and sends nothing"
    );
    assert_eq!(chat.count("send"), 1, "only the other client's");
    assert_eq!(queued(&chat.h, &chat.tid()).len(), 0);
    assert_eq!(chat.draft(), "Only for turn one");
    assert_eq!(
        chat.toasts("The turn changed, so your message was not sent"),
        1
    );
}

#[gpui::test]
fn a_restart_refused_by_the_host_keeps_its_attachments(cx: &mut TestAppContext) {
    let storage = Arc::new(FaultyStorage::default());
    let mut h = open_harness_on(cx, |client| client, storage.clone());
    let tid = open_inline(&mut h, AGENT_MAP_VIEW).thread_id;
    pump_until(&mut h, |s| s.known_turn(&tid).is_some());
    focus_inline(&mut h, &tid);
    h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.select_delivery_mode(&tid, Mode::Restart, cx));
    });
    h.vcx.update(|_, cx| {
        let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
        stage_pasted_image(&tid, &png, cx).expect("stage png");
    });
    let staged = |h: &mut Harness| h.vcx.update(|_, cx| staged_attachments(&tid, cx).len());
    let (started, release) = storage.hold_next(SEND);
    h.vcx.simulate_input("With a picture");
    h.vcx.simulate_keystrokes("enter");
    let mut started = Some(started);
    pump_until(&mut h, |_| {
        let done = started.as_mut().is_some_and(|s| s.try_recv().is_ok());
        done.then(|| started.take()).is_some()
    });
    let other = h.session.read_with(&h.vcx, |s, _| {
        let options = SendOptions {
            delivery_mode: Some(Mode::Restart),
            ..Default::default()
        };
        s.store.send_message_with_options(&tid, "Turn two", options)
    });
    h.rt.block_on(other).expect("the other client restarts");
    release.send(()).expect("the send still waits");
    pump_until(&mut h, |s| s.last_error.is_some());
    assert_eq!(staged(&mut h), 1);
    assert_eq!(draft(&h, &tid), "With a picture");

    pump_until(&mut h, |s| s.known_turn(&tid).is_some());
    h.vcx.simulate_keystrokes("enter");
    assert_eq!(draft(&h, &tid), "", "the draft leaves with the key press");
    assert_eq!(staged(&mut h), 0);
    pump_until(&mut h, |s| !s.snapshot.queue_view(&tid).is_empty());
    assert_eq!(queued(&h, &tid), ["With a picture"]);
}
