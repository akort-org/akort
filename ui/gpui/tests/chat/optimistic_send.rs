//! A sent message is on screen from the key press on, exactly once, and is never lost.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::ScenarioInput;
use akort_client::shadow::atlas::{
    AGENT_EVENTS, AGENT_MAP_VIEW, AGENT_PR_WATCH, THREAD_COORDINATOR,
};
use akort_gpui::session::{DesktopSession, OutgoingPhase};
use akort_gpui::v1;
use akort_gpui::views::agent_chat::{citations, stage_pasted_image, staged_attachments};
use gpui::{Image, ImageFormat, Modifiers, TestAppContext};
use tokio::sync::oneshot;

use crate::harness::*;
use crate::refusing_client::{Fault, Faults, RefusingClient};

const TEXT: &str = "Look at the map";

struct Chat {
    h: Harness,
    faults: Arc<Faults>,
    tid: String,
}

fn selector(name: String) -> &'static str {
    Box::leak(name.into_boxed_str())
}

fn is_text(item: &v1::TranscriptItem, text: &str) -> bool {
    matches!(&item.body, Some(v1::transcript_item::Body::Text(seg)) if seg.text == text)
}

impl Chat {
    fn open(cx: &mut TestAppContext, agent_id: &str) -> Self {
        let faults = Arc::new(Faults::default());
        let shared = faults.clone();
        let mut h = open_harness_with(cx, |inner| {
            Arc::new(RefusingClient {
                inner,
                faults: shared,
            })
        });
        let tid = open_inline(&mut h, agent_id).thread_id;
        pump_until(&mut h, |s| s.is_active_transcript_ready());
        focus_inline(&mut h, &tid);
        Self { h, faults, tid }
    }

    fn plan(&self, fault: Fault) {
        self.faults.next.lock().unwrap().push_back(fault);
    }

    fn send(&mut self, text: &str) {
        self.h.vcx.simulate_input(text);
        self.h.vcx.simulate_keystrokes("enter");
    }

    fn stage(&mut self) {
        let tid = self.tid.clone();
        self.h.vcx.update(|_, cx| {
            let png = Image::from_bytes(ImageFormat::Png, PNG_1X1.to_vec());
            stage_pasted_image(&tid, &png, cx).expect("stage png");
        });
    }

    fn staged(&mut self) -> usize {
        let tid = self.tid.clone();
        self.h
            .vcx
            .update(|_, cx| staged_attachments(&tid, cx).len())
    }

    /// Rows of this thread drawn in the current frame that show `text`, wherever they come from.
    fn drawn(&mut self, text: &str) -> usize {
        let (tid, session) = (self.tid.clone(), self.h.session.clone());
        let rows = session.read_with(&self.h.vcx, |s, _| {
            let sent = s.outgoing_in(&tid).filter(|m| m.body == text);
            let sent = sent.map(|m| format!("outgoing-{}", m.request_id));
            let items = s.snapshot.transcript.values();
            let hosted = items.filter(|item| item.thread_id == tid && is_text(item, text));
            let prefix = if tid == THREAD_COORDINATOR {
                "conversation-row"
            } else {
                "agent-chat-row"
            };
            let hosted = hosted.map(|item| format!("{prefix}-{}", item.r#ref.as_ref().unwrap().id));
            sent.chain(hosted).collect::<Vec<_>>()
        });
        let in_conversation = rows
            .into_iter()
            .filter(|row| self.h.vcx.debug_bounds(selector(row.clone())).is_some())
            .count();
        let queued = queued(&self.h, &self.tid);
        in_conversation + queued.iter().filter(|q| *q == text).count()
    }

    /// Runs until `pred`, checking after every step that `text` is on screen exactly once.
    fn pump_shown_once(&mut self, text: &str, pred: impl Fn(&DesktopSession) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut pass = 0u32;
        loop {
            self.h.vcx.run_until_parked();
            assert_eq!(self.drawn(text), 1);
            if self.h.session.read_with(&self.h.vcx, |s, _| pred(s)) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "condition not met");
            pump_once(&self.h);
            pass = pass.saturating_add(1);
            if pass >= 32 {
                self.h.rt.block_on(async {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await
                });
            }
        }
    }

    fn phases(&self) -> Vec<String> {
        self.h.session.read_with(&self.h.vcx, |s, cx| {
            s.outgoing_in(&self.tid)
                .map(|m| match s.outgoing_phase(m, cx) {
                    OutgoingPhase::Failed(_) => "failed".to_owned(),
                    phase => format!("{phase:?}"),
                })
                .collect()
        })
    }

    fn draft(&self) -> String {
        draft(&self.h, &self.tid)
    }

    fn click(&mut self, name: &'static str) {
        let bounds = self.h.vcx.debug_bounds(name).expect("button is drawn");
        self.h
            .vcx
            .simulate_click(bounds.center(), Modifiers::none());
        self.h.vcx.run_until_parked();
    }

    fn fail_after_typing(&mut self, typed: &str) {
        focus_inline(&mut self.h, &self.tid);
        self.plan(Fault::Refuse);
        self.send(TEXT);
        self.h.vcx.simulate_input(typed);
        self.pump_shown_once(TEXT, |s| s.last_error.is_some());
        assert_eq!(self.phases(), ["failed"]);
        assert_eq!(self.draft(), typed, "new text is left alone");
    }
}

fn is_settled(tid: &str) -> impl Fn(&DesktopSession) -> bool {
    move |s| s.outgoing_in(tid).next().is_none()
}

#[gpui::test]
fn the_first_frame_shows_the_message_and_an_empty_composer(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_PR_WATCH);
    let tid = chat.tid.clone();
    // Nothing reaches the client before the runtime is driven again.
    chat.send(TEXT);
    assert_eq!(chat.faults.sent.lock().unwrap().len(), 0);
    assert_eq!(chat.drawn(TEXT), 1);
    assert_eq!(chat.phases(), ["Sending"]);
    assert_eq!(chat.draft(), "");
    chat.h.vcx.simulate_input("n");
    assert_eq!(chat.draft(), "n", "the input itself is empty too");

    chat.pump_shown_once(TEXT, is_settled(&tid));
    assert!(chat.h.session.read_with(&chat.h.vcx, |s, _| {
        find_text_item(s, &tid, TEXT).is_some()
    }));
}

#[gpui::test]
fn the_seeded_coordinator_thread_shows_a_sent_message_too(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    focus_coordinator(&mut h);
    let before = queued(&h, THREAD_COORDINATOR).len();
    h.vcx.simulate_input(TEXT);
    h.vcx.simulate_keystrokes("enter");
    let row = h.session.read_with(&h.vcx, |s, _| {
        let message = s.outgoing_in(THREAD_COORDINATOR).next().expect("shown");
        selector(format!("outgoing-{}", message.request_id))
    });
    assert!(h.vcx.debug_bounds(row).is_some());
    assert_eq!(draft(&h, THREAD_COORDINATOR), "");
    pump_until(&mut h, is_settled(THREAD_COORDINATOR));
    assert_eq!(queued(&h, THREAD_COORDINATOR).len(), before + 1);
    assert!(h.vcx.debug_bounds(row).is_none());
}

#[gpui::test]
fn a_queued_message_moves_from_the_conversation_to_the_queue(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_MAP_VIEW);
    let tid = chat.tid.clone();
    chat.send(TEXT);
    chat.pump_shown_once(TEXT, is_settled(&tid));
    assert_eq!(queued(&chat.h, &tid), [TEXT]);
}

#[gpui::test]
fn a_failed_send_returns_to_an_empty_composer(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_PR_WATCH);
    let tid = chat.tid.clone();
    chat.h.vcx.update(|_, cx| {
        let quote = v1::MessageCitation {
            source_item_id: "m-1".into(),
            quoted_text: "quoted".into(),
            end_offset: 6,
            ..Default::default()
        };
        cx.default_global::<citations::ComposerCitationsState>()
            .attach_citation(&tid, quote);
    });
    chat.stage();
    chat.plan(Fault::Refuse);
    chat.send(TEXT);
    assert_eq!((chat.staged(), chat.draft().as_str()), (0, ""));
    pump_until(&mut chat.h, |s| s.last_error.is_some());
    assert_eq!(chat.drawn(TEXT), 0);
    assert_eq!((chat.staged(), chat.draft().as_str()), (1, TEXT));
    let quotes = citations::snapshot_proto_citations_for_thread;
    let ids = chat.h.vcx.update(|_, cx| quotes(&tid, cx));
    assert_eq!(ids.len(), 1);
    assert_eq!(ids[0].id, "assistant-quote-1");
}

#[gpui::test]
fn a_failed_send_waits_in_its_row_while_newer_text_is_in_the_composer(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_PR_WATCH);
    chat.fail_after_typing("Newer");
    chat.click("outgoing-put-back");
    assert_eq!(chat.draft(), format!("Newer\n\n{TEXT}"));
    assert_eq!(chat.drawn(TEXT), 0);

    set_draft(&mut chat.h, &chat.tid.clone(), "");
    chat.h.vcx.run_until_parked();
    chat.h.session.update(&mut chat.h.vcx, |s, _| {
        s.clear_last_error();
        s.clear_toasts_for_test();
    });
    chat.fail_after_typing("Other");
    chat.click("outgoing-dismiss");
    assert_eq!(chat.draft(), "Other");
    assert_eq!(chat.phases().len(), 0);
}

#[gpui::test]
fn a_send_that_fails_while_its_thread_is_not_on_screen_is_kept(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_PR_WATCH);
    let tid = chat.tid.clone();
    let (release, held) = oneshot::channel();
    chat.plan(Fault::HoldRequest(held));
    chat.stage();
    chat.send(TEXT);
    open_inline(&mut chat.h, AGENT_EVENTS);
    let faults = chat.faults.clone();
    pump_until(&mut chat.h, |_| !faults.sent.lock().unwrap().is_empty());
    assert_eq!(chat.phases(), ["Sending"], "leaving does not stop the send");
    release.send(()).expect("the request still waits");
    open_inline(&mut chat.h, AGENT_PR_WATCH);
    pump_until(&mut chat.h, is_settled(&tid));
    assert_eq!(chat.drawn(TEXT), 1, "the host has it");

    focus_inline(&mut chat.h, &tid);
    chat.plan(Fault::Refuse);
    chat.send("Second");
    open_inline(&mut chat.h, AGENT_EVENTS);
    pump_until(&mut chat.h, |s| s.last_error.is_some());
    assert_eq!(chat.draft(), "Second", "back in the composer it came from");
}

#[gpui::test]
fn a_message_stays_once_through_a_reconnect(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_PR_WATCH);
    let tid = chat.tid.clone();
    chat.faults.hide_receipts.store(true, Ordering::SeqCst);
    let (_reply, held) = oneshot::channel();
    chat.plan(Fault::HoldReply(held));
    chat.send(TEXT);
    let shadow = chat
        .h
        .session
        .read_with(&chat.h.vcx, |s, _| s.shadow.clone().unwrap());
    let drop_link = shadow.inject(ScenarioInput::DisconnectClients);
    chat.h.rt.block_on(drop_link).unwrap();
    chat.faults.hide_receipts.store(false, Ordering::SeqCst);
    chat.pump_shown_once(TEXT, is_settled(&tid));
    assert_eq!(chat.faults.sent.lock().unwrap().len(), 1);
}

#[gpui::test]
fn a_send_whose_task_dies_keeps_its_message_and_says_so(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_PR_WATCH);
    chat.faults
        .panic_on_next_stage
        .store(true, Ordering::SeqCst);
    chat.send(TEXT);
    pump_until(&mut chat.h, |s| s.last_error.is_some());
    let text = chat.h.session.read_with(&chat.h.vcx, |s, _| {
        let message = s.outgoing_in(&chat.tid).next().expect("the text is kept");
        message.body.clone()
    });
    assert_eq!(text, TEXT);
    assert_eq!(chat.phases(), ["AwaitingReply"]);
    assert_eq!(chat.draft(), "");

    // Nobody can say how far it got, so another Enter must not send a second message.
    chat.send("Newer");
    chat.h.vcx.run_until_parked();
    assert_eq!(chat.draft(), "Newer");
    assert_eq!(chat.phases(), ["AwaitingReply"]);
    assert_eq!(chat.drawn(TEXT), 1);
    assert_eq!(chat.faults.sent.lock().unwrap().len(), 0);
}

#[gpui::test]
fn attachments_upload_after_the_message_is_shown(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx, AGENT_PR_WATCH);
    let tid = chat.tid.clone();
    chat.stage();
    chat.send(TEXT);
    assert_eq!(chat.drawn(TEXT), 1);
    assert_eq!((chat.staged(), chat.draft().as_str()), (0, ""));
    chat.stage();
    chat.pump_shown_once(TEXT, is_settled(&tid));
    assert_eq!(chat.staged(), 1, "only the message's own attachment left");
    chat.h.session.read_with(&chat.h.vcx, |s, _| {
        assert_eq!(find_text_item(s, &tid, TEXT).unwrap().attachments.len(), 1);
    });
}
