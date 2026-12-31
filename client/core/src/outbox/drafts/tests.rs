use super::*;
use crate::outbox::{DeviceScope, PendingIntent};

const THREAD: &str = "thread-1";

fn text(text: &str, edited_at_ms: i64) -> DraftContent {
    DraftContent {
        text: text.into(),
        edited_at_ms,
        ..Default::default()
    }
}

fn message(id: &str) -> HeldMessage {
    HeldMessage {
        request_id: id.into(),
        thread_id: THREAD.into(),
        content: text("sent", 1),
    }
}

fn save(thread_id: &str, seq: u64, content: Option<DraftContent>) -> DraftOp {
    DraftOp::Save {
        thread_id: thread_id.into(),
        seq,
        content,
    }
}

fn end(seq: u64, id: &str, draft: Option<DraftContent>) -> DraftOp {
    DraftOp::EndSend {
        seq,
        thread_id: THREAD.into(),
        request_id: id.into(),
        draft,
    }
}

fn batch(fill: impl FnOnce(&mut LocalBatch)) -> LocalBatch {
    let mut batch = LocalBatch::new(DeviceScope {
        environment_id: "env".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    });
    fill(&mut batch);
    batch
}

fn put(id: &str) -> LocalBatch {
    batch(|b| {
        b.put_intents.push(PendingIntent {
            client_request_id: id.into(),
            method: "send".into(),
            payload: Vec::new(),
        });
    })
}

fn remove(id: &str, phase: Option<v1::ReceiptPhase>) -> LocalBatch {
    batch(|b| {
        b.remove_intents.push(id.into());
        b.settled.extend(phase.map(|phase| v1::Receipt {
            client_request_id: id.into(),
            phase: Some(phase as i32),
            ..Default::default()
        }));
    })
}

#[derive(Default)]
struct Device {
    state: LocalState,
    fence: DraftFence,
}

impl Device {
    fn apply(&mut self, batch: &LocalBatch) -> Result<bool, ClientError> {
        self.state.move_messages(&mut self.fence, batch)
    }

    fn write(&mut self, op: DraftOp) -> Result<bool, ClientError> {
        self.apply(&batch(|b| b.draft_ops.push(op)))
    }

    /// Where request `id` is: in `sending`, in `handed_over`.
    fn places(&self, id: &str) -> (bool, bool) {
        let (sending, handed_over) = (&self.state.sending, &self.state.handed_over);
        (sending.contains_key(id), handed_over.contains_key(id))
    }
}

#[test]
fn a_message_moves_with_the_outbox_and_ends_only_when_the_host_took_it() {
    use v1::ReceiptPhase::{Accepted, Completed, Failed, Rejected};
    for (outcome, is_unsent) in [
        (Some(Accepted), false),
        (Some(Completed), false),
        (Some(Rejected), true),
        (Some(Failed), true),
        (None, true),
    ] {
        let mut device = Device::default();
        device
            .write(save(THREAD, 1, Some(text("sent", 1))))
            .unwrap();
        let begin = DraftOp::BeginSend {
            seq: 2,
            message: message("r"),
        };
        assert!(device.write(begin).unwrap());
        assert!(device.state.drafts.is_empty());
        assert_eq!(device.places("r"), (true, false));
        assert!(device.apply(&put("r")).unwrap());
        assert_eq!(device.places("r"), (false, true));
        assert!(device.apply(&remove("r", outcome)).unwrap());
        assert_eq!(device.places("r"), (is_unsent, false), "{outcome:?}");
    }
}

#[test]
fn a_late_save_changes_neither_the_draft_nor_the_message() {
    let mut device = Device::default();
    let begin = DraftOp::BeginSend {
        seq: 5,
        message: message("r"),
    };
    device.write(begin).unwrap();
    for seq in [4, 5] {
        let late = save(THREAD, seq, Some(text("sent", 1)));
        assert!(!device.write(late).unwrap());
    }
    assert!(device.state.drafts.is_empty());
    assert_eq!(device.places("r"), (true, false));
    device
        .write(save(THREAD, 6, Some(text("next", 2))))
        .unwrap();
    assert_eq!(device.state.drafts[THREAD].text, "next");
}

#[test]
fn an_old_send_still_holds_its_message_but_leaves_a_newer_draft() {
    let mut device = Device::default();
    device
        .write(save(THREAD, 9, Some(text("newer", 2))))
        .unwrap();
    let begin = DraftOp::BeginSend {
        seq: 8,
        message: message("r"),
    };
    device.write(begin).unwrap();
    assert_eq!(device.places("r"), (true, false));
    assert_eq!(device.state.drafts[THREAD].text, "newer");
}

#[test]
fn dismissing_a_message_does_not_shut_out_typing_that_waits() {
    let mut device = Device::default();
    device.state.sending.insert("r".into(), message("r"));
    device.write(end(7, "r", None)).unwrap();
    assert_eq!(device.places("r"), (false, false));
    device
        .write(save(THREAD, 6, Some(text("typed", 1))))
        .unwrap();
    assert_eq!(device.state.drafts[THREAD].text, "typed");
}

#[test]
fn a_refused_put_back_leaves_the_message_where_it_was() {
    let mut device = Device::default();
    device.state.sending.insert("r".into(), message("r"));
    let too_long = text(&"x".repeat(MAX_DRAFT_BYTES + 1), 1);
    assert!(device.write(end(2, "r", Some(too_long))).is_err());
    assert_eq!(device.places("r"), (true, false));

    device.apply(&put("r")).unwrap();
    let early = device.write(end(3, "r", Some(text("sent", 1))));
    assert!(matches!(early, Err(ClientError::Conflict(_))));
    assert_eq!(device.places("r"), (false, true));
    assert!(device.state.drafts.is_empty());
}

#[test]
fn the_oldest_drafts_go_first_and_messages_never_go() {
    let mut device = Device::default();
    device.state.sending.insert("r".into(), message("r"));
    for at in 0..=MAX_DRAFTS {
        let draft = Some(text("short", at as i64 + 1));
        device
            .write(save(&format!("t-{at:03}"), at as u64 + 1, draft))
            .unwrap();
    }
    assert_eq!(device.state.drafts.len(), MAX_DRAFTS);
    assert!(!device.state.drafts.contains_key("t-000"));

    // Put back with an old time: it is the newest write all the same.
    let back = text(&"x".repeat(MAX_DRAFT_BYTES), 0);
    device.write(end(1000, "r", Some(back))).unwrap();
    assert_eq!(device.state.drafts.len(), MAX_DRAFTS);
    assert!(device.state.drafts.contains_key(THREAD));

    device.state.sending.insert("r2".into(), message("r2"));
    for at in 0..12 {
        let draft = Some(text(&"x".repeat(MAX_DRAFT_BYTES), 10_000 + at as i64));
        device
            .write(save(&format!("big-{at:02}"), at + 1, draft))
            .unwrap();
    }
    let sizes = device.state.drafts.values().map(DraftContent::byte_size);
    assert!(sizes.sum::<usize>() <= MAX_DRAFTS_BYTES);
    assert!(device.state.drafts.contains_key("big-11"));
    assert!(!device.state.drafts.contains_key("big-00"));
    assert_eq!(device.places("r2"), (true, false));
}
