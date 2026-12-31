//! The hand-over from a sent message to its host row, one published snapshot at a time.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{Modifiers, ScrollDelta, ScrollEvent, TestAppContext, point, px};

use crate::v1;
use crate::window_tests::scale::ScaleApp;
use akort_ui_chat::coordinator::coordinator_composer_focus_handle;
use akort_ui_kit::scale_counters::Surface;
use akort_ui_session::session::OutgoingPhase;
use akort_ui_session::session::test_support::{COORDINATOR_QUEUE, COORDINATOR_TRANSCRIPT};
use akort_ui_session::test_support::scale::{Scale, mission_id, put_row, row_id, thread_id};

const TEXT: &str = "Look at the map";
const ROWS: usize = 40;
/// Cursor of the transaction that took the message.
const COMMITTED: u64 = 10;

fn selector(name: String) -> &'static str {
    Box::leak(name.into_boxed_str())
}

struct Sent {
    app: ScaleApp,
    request_id: String,
}

fn receipt(request_id: &str, kind: &str, id: &str) -> v1::Receipt {
    v1::Receipt {
        client_request_id: request_id.to_owned(),
        phase: Some(v1::ReceiptPhase::Accepted as i32),
        committed_at: Some(v1::Cursor {
            cursor: COMMITTED,
            ..Default::default()
        }),
        result: (!kind.is_empty()).then(|| v1::Ref {
            kind: kind.to_owned(),
            id: id.to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn add_receipt(snapshot: &mut StoreSnapshot, receipt: v1::Receipt) {
    Arc::make_mut(&mut snapshot.receipts).insert(receipt.client_request_id.clone(), receipt);
}

/// Scrolls the conversation up by about a page.
fn scroll_up(app: &mut ScaleApp) {
    let bounds = app
        .vcx
        .debug_bounds("coordinator-thread")
        .expect("conversation is drawn");
    app.vcx.simulate_event(ScrollEvent {
        position: bounds.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(700.0))),
        modifiers: Modifiers::none(),
        ..Default::default()
    });
    app.vcx.run_until_parked();
}

impl Sent {
    /// A live Coordinator whose message was sent by key and whose client never runs.
    fn open(rows: usize, cx: &mut TestAppContext) -> Self {
        Self::open_after(rows, |_| {}, cx)
    }

    fn open_after(
        rows: usize,
        before_sending: impl FnOnce(&mut ScaleApp),
        cx: &mut TestAppContext,
    ) -> Self {
        let scale = Scale {
            visible_rows: rows,
            other_rows: 0,
            agents: 2,
            threads: 2,
            projects: 1,
        };
        let mut app = ScaleApp::open(scale, cx);
        app.vcx
            .update(|window, cx| coordinator_composer_focus_handle(cx).focus(window, cx));
        before_sending(&mut app);
        app.vcx.simulate_input(TEXT);
        app.take_counts();
        app.vcx.simulate_keystrokes("enter");
        let request_id = app.session.read_with(&app.vcx, |s, _| {
            let mut sent = s.outgoing_in("thread-0000");
            sent.next().expect("shown at once").request_id.clone()
        });
        let mut sent = Self { app, request_id };
        assert_eq!(sent.drawn(), 1);
        assert_eq!(sent.phase(), Some("Sending".to_owned()));
        sent
    }

    fn phase(&self) -> Option<String> {
        self.app.session.read_with(&self.app.vcx, |s, cx| {
            let message = s.outgoing(&self.request_id)?;
            Some(match s.outgoing_phase(message, cx) {
                OutgoingPhase::Failed(reason) => reason.to_owned(),
                phase => format!("{phase:?}"),
            })
        })
    }

    fn y_of(&mut self, row: String) -> Option<f32> {
        let bounds = self.app.vcx.debug_bounds(selector(row))?;
        Some(f32::from(bounds.top()))
    }

    /// Conversation rows with the text in the current frame.
    fn drawn(&mut self) -> usize {
        let host = format!(
            "conversation-row-{}",
            row_id(0, self.app.scale.visible_rows)
        );
        let rows = [format!("outgoing-{}", self.request_id), host];
        rows.map(|row| usize::from(self.y_of(row).is_some()))
            .iter()
            .sum()
    }

    fn host_id(&self) -> String {
        row_id(0, self.app.scale.visible_rows)
    }

    fn publish_row(&mut self) {
        let ordinal = self.app.scale.visible_rows;
        self.app
            .publish(|next| put_row(next, 0, ordinal, TEXT.to_owned()));
    }

    fn publish_receipt(&mut self, kind: &str, id: &str) {
        let receipt = receipt(&self.request_id, kind, id);
        self.app.publish(|next| add_receipt(next, receipt));
    }

    /// The host's row for the message, linked to its request as the live event does.
    fn publish_linked_row(&mut self) {
        let (request_id, id) = (self.request_id.clone(), self.host_id());
        let ordinal = self.app.scale.visible_rows;
        self.app.publish(|next| {
            put_row(next, 0, ordinal, TEXT.to_owned());
            next.request_rows = Arc::new([(request_id, id)].into_iter().collect());
        });
    }

    fn publish_applied(&mut self, interest_id: &str, cursor: u64) {
        self.publish_interests(|status| {
            if status.interest_id == interest_id {
                status.applied_cursor = Some(cursor);
            }
        });
    }

    /// The thread's interests report `edit`ed positions.
    fn publish_interests(&mut self, edit: impl Fn(&mut akort_client::InterestStatus)) {
        self.app.publish(|next| {
            for status in Arc::make_mut(&mut next.interests) {
                edit(status);
            }
        });
    }
}

#[gpui::test]
fn a_receipt_before_the_row_keeps_the_message_until_the_row_is_loaded(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    let id = sent.host_id();
    sent.publish_receipt("transcript", &id);
    assert_eq!((sent.drawn(), sent.phase()), (1, Some("Sent".to_owned())));
    sent.publish_row();
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

#[gpui::test]
fn a_receipt_and_its_row_in_one_snapshot_swap_in_one_frame(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    let receipt = receipt(&sent.request_id, "transcript", &sent.host_id());
    let ordinal = sent.app.scale.visible_rows;
    sent.app.publish(|next| {
        put_row(next, 0, ordinal, TEXT.to_owned());
        add_receipt(next, receipt);
    });
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

#[gpui::test]
fn a_row_before_its_receipt_replaces_the_message_at_once(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_linked_row();
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
    let id = sent.host_id();
    sent.publish_receipt("transcript", &id);
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

#[gpui::test]
fn a_queued_message_leaves_the_conversation_once_the_queue_shows_it(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_receipt("queue", "queue-1");
    assert_eq!(sent.drawn(), 1);
    sent.app.publish(|next| {
        let item = v1::QueueItem {
            thread_id: thread_id(0),
            text_preview: TEXT.to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut next.queue).insert("queue-1".to_owned(), item);
    });
    assert_eq!((sent.drawn(), sent.phase()), (0, None));
}

#[gpui::test]
fn a_row_outside_the_loaded_window_settles_its_message(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    let request_id = sent.request_id.clone();
    sent.app.publish(|next| {
        let row = (request_id, "not-loaded".to_owned());
        next.request_rows = Arc::new([row].into_iter().collect());
    });
    assert_eq!((sent.drawn(), sent.phase()), (0, None));
}

#[gpui::test]
fn a_transcript_ahead_of_the_queue_does_not_settle_a_queued_message(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_receipt("queue", "queue-1");
    sent.publish_applied(COORDINATOR_TRANSCRIPT, COMMITTED + 1);
    assert_eq!((sent.drawn(), sent.phase()), (1, Some("Sent".to_owned())));
    sent.app.publish(|next| {
        let item = v1::QueueItem {
            thread_id: thread_id(0),
            ..Default::default()
        };
        Arc::make_mut(&mut next.queue).insert("queue-1".to_owned(), item);
    });
    assert_eq!((sent.drawn(), sent.phase()), (0, None));
}

/// The item came and went between two snapshots, and the transcript stream has nothing to say about it.
#[gpui::test]
fn a_queued_message_promoted_unseen_is_settled_by_the_queue_alone(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_receipt("queue", "queue-1");
    sent.publish_applied(COORDINATOR_QUEUE, COMMITTED - 1);
    assert_eq!(sent.phase(), Some("Sent".to_owned()), "it can still come");
    sent.publish_row();
    sent.publish_applied(COORDINATOR_QUEUE, COMMITTED + 1);
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

#[gpui::test]
fn a_row_left_to_a_pending_refresh_keeps_its_message(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    let (request_id, id) = (sent.request_id.clone(), sent.host_id());
    sent.app.publish(|next| {
        next.set_thread_stale(&thread_id(0), true);
        next.request_rows = Arc::new([(request_id, id)].into_iter().collect());
    });
    assert_eq!(sent.drawn(), 1);
    assert!(sent.phase().is_some());
    let ordinal = sent.app.scale.visible_rows;
    sent.app.publish(|next| {
        put_row(next, 0, ordinal, TEXT.to_owned());
        next.set_thread_stale(&thread_id(0), false);
    });
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

#[gpui::test]
fn a_refresh_without_the_row_settles_its_message(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_receipt("transcript", "never-loaded");
    sent.app
        .publish(|next| next.set_thread_stale(&thread_id(0), true));
    sent.publish_applied(COORDINATOR_TRANSCRIPT, COMMITTED);
    assert_eq!(sent.phase(), Some("Sent".to_owned()), "refresh pending");
    sent.app
        .publish(|next| next.set_thread_stale(&thread_id(0), false));
    assert_eq!(sent.phase(), None);
}

/// A send that the host queues and takes in one commit: its row carries the request, its receipt names the queue.
#[gpui::test]
fn a_message_queued_and_taken_at_once_is_drawn_once(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_linked_row();
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
    sent.publish_receipt("queue", "queue-1");
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

/// The host takes a queued message in a later commit, whose row does not carry the sender's request.
#[gpui::test]
fn a_message_taken_from_the_queue_unseen_is_settled_by_the_applied_receipt(
    cx: &mut TestAppContext,
) {
    let mut sent = Sent::open(ROWS, cx);
    let receipt = receipt(&sent.request_id, "queue", "queue-1");
    let ordinal = sent.app.scale.visible_rows;
    sent.app.publish(|next| {
        add_receipt(next, receipt);
        put_row(next, 0, ordinal, TEXT.to_owned());
        for status in Arc::make_mut(&mut next.interests) {
            status.applied_cursor = Some(COMMITTED + 1);
        }
    });
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

// Known gap: a page can load that row before the receipt is known, and nothing else links it to the message.
#[gpui::test]
fn a_message_taken_from_the_queue_before_any_receipt_is_drawn_twice_until_it_comes(
    cx: &mut TestAppContext,
) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_row();
    sent.publish_interests(|status| status.applied_cursor = Some(COMMITTED + 1));
    assert_eq!(sent.drawn(), 2);
    sent.publish_receipt("queue", "queue-1");
    assert_eq!((sent.drawn(), sent.phase()), (1, None));
}

#[gpui::test]
fn a_message_is_settled_once_its_thread_loaded_past_the_receipt(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_receipt("transcript", "never-loaded");
    sent.publish_interests(|status| status.applied_cursor = Some(COMMITTED - 1));
    assert_eq!(sent.phase(), Some("Sent".to_owned()), "it can still come");
    sent.publish_interests(|status| status.applied_cursor = Some(COMMITTED));
    assert_eq!(sent.phase(), None);
}

#[gpui::test]
fn a_message_is_settled_once_its_thread_reloaded_without_it(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_interests(|status| status.generation = 1);
    sent.publish_receipt("queue", "already-taken");
    sent.publish_interests(|status| {
        status.generation = 2;
        status.caught_up = false;
    });
    assert_eq!(sent.phase(), Some("Sent".to_owned()), "still catching up");
    sent.publish_interests(|status| status.caught_up = true);
    assert_eq!(sent.phase(), None);
}

#[gpui::test]
fn a_message_is_settled_by_a_receipt_that_names_no_row(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    sent.publish_receipt("", "");
    assert_eq!(sent.phase(), None);
}

#[gpui::test]
fn a_send_that_fails_after_a_thread_switch_returns_to_its_own_draft(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    let request_id = sent.request_id.clone();
    sent.app.act(|s, cx| {
        s.active_mission_id = mission_id(1);
        s.fail_outgoing_for_test(&request_id, "refused", cx);
    });
    sent.app.act(|s, _| {
        assert_eq!(
            s.composer_draft, "",
            "the open thread's composer is left alone"
        );
        assert_eq!(s.thread_draft(&thread_id(0)), TEXT);
        assert_eq!(s.thread_draft(&thread_id(1)), "");
    });
}

#[gpui::test]
fn sending_scrolls_to_the_end(cx: &mut TestAppContext) {
    // `open_after` checks that the message is drawn, and the list draws only what is near the viewport.
    let mut sent = Sent::open_after(500, scroll_up, cx);
    let last = format!("conversation-row-{}", row_id(0, 499));
    assert!(sent.y_of(last).is_some());
    assert!(
        sent.app
            .vcx
            .debug_bounds("jump-to-latest-message")
            .is_none()
    );
}

#[gpui::test]
fn the_hand_over_moves_nothing_for_a_reader_who_scrolled_up(cx: &mut TestAppContext) {
    let mut sent = Sent::open(ROWS, cx);
    scroll_up(&mut sent.app);
    let above: Vec<(String, f32)> = (0..ROWS)
        .map(|ordinal| format!("conversation-row-{}", row_id(0, ordinal)))
        .filter_map(|row| Some((row.clone(), sent.y_of(row)?)))
        .collect();
    assert!(!above.is_empty());
    let id = sent.host_id();
    sent.publish_receipt("transcript", &id);
    sent.publish_row();
    assert_eq!(sent.phase(), None);
    for (row, y) in above {
        assert_eq!(sent.y_of(row.clone()), Some(y), "{row}");
    }
}

#[gpui::test]
fn sending_visits_no_rows_of_a_long_conversation(cx: &mut TestAppContext) {
    let mut sent = Sent::open(5_000, cx);
    let rows = sent.app.take_counts().rows(Surface::Coordinator);
    assert!(rows.visited < 20, "{rows:?}");
}
