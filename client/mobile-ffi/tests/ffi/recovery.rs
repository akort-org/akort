//! What a restart finds after a crash at each step of a delivery, and what a start without a connection can queue.

use std::path::PathBuf;
use std::sync::Arc;

use akort_client::shadow::atlas::*;
use akort_client::{ConnectedClient, v1};
use akort_mobile_ffi::*;

use super::support::QueueMessage;
use super::wave4_ffi::{
    FakeState, QueueMode, TIMEOUT, fake_client, load_agents, send_error, session_on, test_scope,
};

/// A phone with one paired host; each `start` is the app after a restart, reading only what is on the disk.
struct Phone {
    dir: PathBuf,
    host: ConnectedClient,
    state: Arc<FakeState>,
}

impl Phone {
    fn new() -> Self {
        let state = Arc::new(FakeState::default());
        Self {
            dir: std::env::temp_dir().join(format!("akort-recovery-{}", new_request_id())),
            host: fake_client(state.clone()).0,
            state,
        }
    }

    fn storage(&self) -> Arc<MobileDeviceStorage> {
        Arc::new(MobileDeviceStorage::file_backed(self.dir.clone()).unwrap())
    }

    fn start(&self) -> Arc<MobileSession> {
        session_on(self.host.clone(), self.storage())
    }

    fn start_live(&self) -> Arc<MobileSession> {
        let session = self.start();
        session
            .wait_until(
                |s| s.connection == MobileConnectionState::Live && !s.missions.is_empty(),
                TIMEOUT,
            )
            .unwrap();
        session
    }

    /// One run of the app that ends in a crash after `submit`.
    fn crash_after<T>(&self, submit: impl FnOnce(&Arc<MobileSession>) -> T) -> T {
        let session = self.start_live();
        load_agents(&session);
        let result = submit(&session);
        session.close();
        result
    }

    fn assert_delivered_once_at_the_first_live(&self, body: &str) {
        let session = self.start_live();
        session
            .wait_until(|s| s.outbox.is_empty(), TIMEOUT)
            .unwrap();
        assert_eq!(*self.state.delivered.lock(), 1);
        let bodies = self.state.staged.lock().clone();
        assert_eq!(bodies.last().unwrap(), body.as_bytes());
        assert!(session.flush_outbox().unwrap().is_empty());
        assert_eq!(*self.state.delivered.lock(), 1);
        session.close();
    }
}

impl Drop for Phone {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn store_draft(session: &MobileSession, text: &str) -> String {
    let id = new_request_id();
    let thread = THREAD_COORDINATOR.to_owned();
    session
        .queue_draft(ENV_LOCAL.to_owned(), thread, text.to_owned(), id.clone())
        .unwrap();
    id
}

fn is_locked(storage: &MobileDeviceStorage, id: &str) -> bool {
    let edited = storage.edit_offline_queue(&test_scope(), id, "edited");
    let cancelled = storage.cancel_offline_queue(&test_scope(), id);
    matches!(
        (edited, cancelled),
        (
            Err(MobileError::Conflict { .. }),
            Err(MobileError::Conflict { .. })
        )
    )
}

#[test]
fn a_crash_after_the_draft_is_stored_leaves_it_editable_and_the_first_live_sends_the_edit() {
    let phone = Phone::new();
    let id = phone.crash_after(|session| store_draft(session, "stored"));
    assert!(phone.state.queued.lock().is_empty());

    let edited = phone
        .storage()
        .edit_offline_queue(&test_scope(), &id, "edited");
    assert_eq!(edited.unwrap().unwrap().body, "edited");
    phone.assert_delivered_once_at_the_first_live("edited");
}

#[test]
fn a_crash_after_a_send_that_never_arrived_keeps_the_draft_locked_until_the_repeat_settles_it() {
    let phone = Phone::new();
    *phone.state.queue_mode.lock() = QueueMode::Fail;
    let id = phone.crash_after(|session| {
        let id = store_draft(session, "submitted");
        let receipt = session
            .deliver_draft(ENV_LOCAL.to_owned(), id.clone())
            .unwrap();
        assert_eq!(receipt.phase, MobileReceiptPhase::PendingOffline);
        id
    });
    assert!(is_locked(&phone.storage(), &id));

    *phone.state.queue_mode.lock() = QueueMode::Delegate;
    phone.assert_delivered_once_at_the_first_live("submitted");
    let sends = phone.state.queued.lock();
    assert!(sends.iter().all(|send| *send == sends[0]));
}

#[test]
fn a_crash_after_the_host_took_the_message_keeps_the_draft_locked_until_its_receipt_is_read() {
    let phone = Phone::new();
    *phone.state.lost_replies.lock() = 1;
    let id = phone.crash_after(|session| {
        let id = store_draft(session, "taken");
        *phone.state.lookups_fail_after_send.lock() = true;
        let receipt = session
            .deliver_draft(ENV_LOCAL.to_owned(), id.clone())
            .unwrap();
        assert_eq!(receipt.phase, MobileReceiptPhase::PendingOffline);
        id
    });
    assert_eq!(*phone.state.delivered.lock(), 1);
    assert!(is_locked(&phone.storage(), &id));

    *phone.state.lookups_fail_after_send.lock() = false;
    phone.assert_delivered_once_at_the_first_live("taken");
    assert_eq!(phone.state.queued.lock().len(), 1);
}

#[test]
fn a_crash_after_the_settlement_finds_neither_the_draft_nor_its_intent() {
    let phone = Phone::new();
    let id = phone.crash_after(|session| {
        let id = store_draft(session, "settled");
        let receipt = session
            .deliver_draft(ENV_LOCAL.to_owned(), id.clone())
            .unwrap();
        assert_eq!(receipt.phase, MobileReceiptPhase::Completed);
        id
    });
    let storage = phone.storage();
    assert!(!storage.has_pending_intent(&test_scope(), &id));
    assert!(
        storage
            .list_offline_queue(&test_scope())
            .unwrap()
            .is_empty()
    );
    phone.assert_delivered_once_at_the_first_live("settled");
}

#[test]
fn a_settled_id_that_returns_with_another_text_is_refused_and_keeps_that_text() {
    let phone = Phone::new();
    let id = phone.crash_after(|session| {
        let id = store_draft(session, "first");
        session
            .deliver_draft(ENV_LOCAL.to_owned(), id.clone())
            .unwrap();
        id
    });
    let session = phone.start_live();
    load_agents(&session);
    let again = |text: &str| {
        session.queue_message_fenced(
            ENV_LOCAL.to_owned(),
            THREAD_COORDINATOR.to_owned(),
            text.to_owned(),
            id.clone(),
        )
    };
    assert_eq!(again("first").unwrap().phase, MobileReceiptPhase::Completed);
    let refused = again("second").unwrap();
    assert_eq!(refused.phase, MobileReceiptPhase::Rejected);
    let code = Some("IdempotencyConflict");
    assert_eq!(refused.issue_code.as_deref(), code);
    let outbox = session.snapshot().outbox;
    assert_eq!(outbox.len(), 1);
    assert_eq!(outbox[0].body, "second");
    assert_eq!(outbox[0].refused_code.as_deref(), code);
    assert_eq!(*phone.state.delivered.lock(), 1);
    session.close();
}

#[test]
fn a_draft_waits_for_the_slow_one_before_it_in_the_same_thread() {
    let phone = Phone::new();
    let session = phone.start_live();
    load_agents(&session);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *phone.state.queue_mode.lock() = QueueMode::Gate {
        entered: entered_tx,
        release: release_rx,
    };
    let deliver = |id: &str| {
        let (session, id) = (session.clone(), id.to_owned());
        std::thread::spawn(move || session.deliver_draft(ENV_LOCAL.to_owned(), id))
    };
    let first = store_draft(&session, "first");
    let first_delivery = deliver(&first);
    entered_rx.recv_timeout(TIMEOUT).unwrap();

    let second = store_draft(&session, "second");
    let second_delivery = deliver(&second);
    let shown = session.snapshot().outbox;
    let shown: Vec<&str> = shown.iter().map(|draft| draft.body.as_str()).collect();
    assert_eq!(shown, ["first", "second"]);
    assert_eq!(phone.state.queued.lock().len(), 1);

    release_tx.send(()).unwrap();
    for delivery in [first_delivery, second_delivery] {
        let receipt = delivery.join().unwrap().unwrap();
        assert_eq!(receipt.phase, MobileReceiptPhase::Completed);
    }
    let sends = phone.state.queued.lock();
    let sent = |send: &v1::SendRequest| send.meta.clone().unwrap().client_request_id;
    assert_eq!(sends.iter().map(sent).collect::<Vec<_>>(), [first, second]);
    session.close();
}

/// Tells when a snapshot with the coordinator was pushed; the missions of its threads are on the disk before that.
struct ShowsCoordinator(std::sync::mpsc::Sender<()>);

impl MobileObserver for ShowsCoordinator {
    fn on_snapshot(&self, snapshot: MobileSnapshot) {
        if snapshot.agents.iter().any(|a| a.id == AGENT_COORDINATOR) {
            self.0.send(()).ok();
        }
    }
}

#[test]
fn a_cold_start_without_a_connection_queues_on_the_stored_mission_and_a_new_owner_refuses_it() {
    let phone = Phone::new();
    let session = phone.start_live();
    let (shown_tx, shown_rx) = std::sync::mpsc::channel();
    session
        .subscribe(Box::new(ShowsCoordinator(shown_tx)))
        .unwrap();
    load_agents(&session);
    shown_rx.recv_timeout(TIMEOUT).unwrap();
    let epoch = session.store().snapshot().missions[MISSION_LIVE].owner_epoch;
    session.close();

    *phone.state.sync_fail_next.lock() = usize::MAX;
    let session = phone.start();
    assert!(session.store().snapshot().agents.is_empty());

    let id = store_draft(&session, "written on a plane");
    let receipt = session
        .deliver_draft(ENV_LOCAL.to_owned(), id.clone())
        .unwrap();
    assert_eq!(receipt.phase, MobileReceiptPhase::PendingOffline);
    assert_eq!(send_error(&session, &id), None);
    let fence = session.storage().outbox_entry_fence(&test_scope(), &id);
    assert_eq!(fence.unwrap(), Some((0, epoch)));
    let unseen = session.queue_draft(
        ENV_LOCAL.to_owned(),
        "thread-never-seen".to_owned(),
        "nobody owns this".to_owned(),
        new_request_id(),
    );
    assert!(matches!(unseen, Err(MobileError::NotFound { .. })));

    *phone.state.moved_owner_epoch.lock() = Some(epoch + 1);
    *phone.state.sync_fail_next.lock() = 0;
    session.store().reconnect_now();
    let refused = |s: &MobileSnapshot| s.outbox.iter().any(|draft| draft.refused_code.is_some());
    let snapshot = session.wait_until(refused, TIMEOUT).unwrap();
    assert_eq!(snapshot.outbox[0].body, "written on a plane");
    let code = snapshot.outbox[0].refused_code.as_deref();
    assert_eq!(code, Some("RevisionConflict"));
    assert_eq!(*phone.state.delivered.lock(), 0);
    session.close();
}
