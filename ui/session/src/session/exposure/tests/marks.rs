//! The marks follow the journal and reach device storage.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    ActivityMarks, AkortStore, BackendMode, ClientError, DeviceScope, DeviceStorage, LocalBatch,
    LocalState, MemoryDeviceStorage, Rpc, connect,
};
use gpui::AppContext as _;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use super::*;
use crate::test_support::test_runtime;

const MAX_ROWS: usize = akort_proto::MAX_ACTIVITY_ROWS;

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

#[derive(Default)]
struct Disk {
    inner: MemoryDeviceStorage,
    refuses_writes: AtomicBool,
    refuses_reads: AtomicBool,
    is_damaged: bool,
    write_attempts: AtomicU64,
    /// The next call answers only when the sender is used.
    held: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Disk {
    fn holding(read: &[u64]) -> Self {
        let disk = Self::default();
        let mut batch = LocalBatch::new(scope());
        batch.activity_marks = Some(ActivityMarks {
            read: read.iter().map(|cursor| row_id(*cursor)).collect(),
            dismissed: BTreeSet::new(),
        });
        drop(disk.inner.commit(batch));
        disk
    }

    fn hold_next_call(&self) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        *self.held.lock() = Some(held);
        release
    }

    fn answer<T: Send + 'static>(&self, answer: Result<T, ClientError>) -> Rpc<T> {
        let held = self.held.lock().take();
        Box::pin(async move {
            if let Some(held) = held {
                held.await.expect("the test releases it");
            }
            answer
        })
    }

    fn read_marks(&self) -> Vec<String> {
        let marks = self.inner.state(&scope()).activity_marks;
        marks.read.into_iter().collect()
    }
}

impl DeviceStorage for Disk {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        if self.refuses_reads.load(Ordering::SeqCst) {
            return self.answer(Err(ClientError::DeviceStorage("unreadable".into())));
        }
        let mut state = self.inner.state(&scope);
        if self.is_damaged {
            state.activity_marks_refused = Some("not a list".to_owned());
        }
        self.answer(Ok(state))
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        self.write_attempts.fetch_add(1, Ordering::SeqCst);
        if self.refuses_writes.load(Ordering::SeqCst) {
            return self.answer(Err(ClientError::DeviceStorage("disk full".into())));
        }
        self.inner.commit(batch)
    }
}

fn store_on(rt: &tokio::runtime::Runtime, disk: &Arc<Disk>) -> AkortStore {
    let connected = rt.block_on(connect(BackendMode::Shadow));
    let client = connected.expect("shadow connects").client;
    AkortStore::with_storage(client, scope(), disk.clone())
}

/// A session whose journal has not been loaded.
fn open(cx: &mut TestAppContext, disk: &Arc<Disk>) -> Entity<DesktopSession> {
    let rt = test_runtime();
    let store = store_on(&rt, disk);
    let session = cx.new(|cx| {
        let mut session = DesktopSession::new(rt, store, None, "test", String::new(), false, cx);
        session.detach_store_feed();
        session
    });
    cx.run_until_parked();
    session
}

fn publish(cx: &mut TestAppContext, session: &Entity<DesktopSession>, cursors: &[u64]) {
    let rows = cursors
        .iter()
        .map(|n| failed_agent(*n, &format!("m-{n}"), 0));
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(|next| set_rows(next, rows), cx);
    });
    cx.run_until_parked();
}

fn see(cx: &mut TestAppContext, session: &Entity<DesktopSession>, cursor: u64) {
    session.update(cx, |s, cx| {
        s.note_exposed(events([EventKey::Host(row_id(cursor))]), cx);
    });
    cx.run_until_parked();
}

fn close(cx: &mut TestAppContext, session: &Entity<DesktopSession>) {
    session.update(cx, |s, cx| {
        s.clear_recent_on_screen(RecentSurface::Drawer, cx);
    });
    cx.run_until_parked();
}

fn log_len(cx: &mut TestAppContext, session: &Entity<DesktopSession>) -> usize {
    session.read_with(cx, |s, _| s.center.log.len())
}

#[gpui::test]
fn marks_stay_bounded_over_a_moving_journal(cx: &mut TestAppContext) {
    const STEP: u64 = 20;
    let session = session_with(cx, Vec::new());
    session.update(cx, |s, cx| {
        for step in 0..250 {
            let newest = (step + 1) * STEP;
            let oldest = newest.saturating_sub(MAX_ROWS as u64 - 1).max(1);
            s.publish_edit_for_test(
                |next| {
                    set_rows(next, (oldest..=newest).map(|n| failed_agent(n, "live", 0)));
                },
                cx,
            );
            let fresh = (newest - STEP + 1..=newest).map(|n| EventKey::Host(row_id(n)));
            let (seen, dismissed): (Vec<_>, Vec<_>) =
                fresh.enumerate().partition(|(n, _)| n % 2 == 0);
            s.note_exposed(events(seen.into_iter().map(|(_, key)| key)), cx);
            let dismissed: Vec<_> = dismissed.into_iter().map(|(_, key)| key).collect();
            s.dismiss_event(&dismissed, cx);
        }
        let marks = &s.center.marks;
        assert_eq!((marks.read.len(), marks.dismissed.len()), (500, 500));
        let rows = &s.snapshot.activity.rows;
        assert_eq!(rows.len(), MAX_ROWS);
        let mut ids = marks.read.iter().chain(&marks.dismissed);
        assert!(ids.all(|id| rows.contains_key(id)));
    });
}

#[gpui::test]
fn stored_marks_wait_for_the_first_journal(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::holding(&[1, 2]));
    let session = open(cx, &disk);
    session.update(cx, |s, cx| s.publish_edit_for_test(|_| {}, cx));
    see(cx, &session, 1);
    close(cx, &session);
    wait(cx, Duration::from_secs(5));
    assert_eq!(disk.read_marks(), [row_id(1), row_id(2)]);
    assert_eq!(disk.inner.commit_count(), 1, "only the one that set it up");

    publish(cx, &session, &[2, 3]);
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.marks.read, BTreeSet::from([row_id(2)]));
        assert_eq!(pulse(s).unread_failures, 1);
    });
}

#[gpui::test]
fn marks_a_store_has_already_read_apply_from_the_start(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::holding(&[1]));
    let rt = test_runtime();
    let store = store_on(&rt, &disk);
    rt.block_on(store.load_activity_marks()).expect("readable");
    let session =
        cx.new(|cx| DesktopSession::new(rt, store, None, "test", String::new(), false, cx));
    session.read_with(cx, |s, _| {
        assert_eq!(s.center.marks.read, BTreeSet::from([row_id(1)]));
    });
}

#[gpui::test]
fn changes_are_written_at_most_every_two_seconds_and_on_closing(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::default());
    let session = open(cx, &disk);
    publish(cx, &session, &[1, 2, 3, 4]);
    see(cx, &session, 1);
    see(cx, &session, 2);
    wait(cx, Duration::from_millis(1_900));
    assert_eq!(disk.inner.commit_count(), 0);
    wait(cx, Duration::from_millis(200));
    assert_eq!(disk.inner.commit_count(), 1, "one write for both");
    assert_eq!(disk.read_marks(), [row_id(1), row_id(2)]);

    see(cx, &session, 3);
    close(cx, &session);
    assert_eq!(disk.inner.commit_count(), 2, "closing does not wait");
    assert_eq!(disk.read_marks().len(), 3);
    see(cx, &session, 3);
    close(cx, &session);
    wait(cx, Duration::from_secs(5));
    assert_eq!(disk.inner.commit_count(), 2, "nothing new to write");
}

#[gpui::test]
fn a_write_that_waited_keeps_the_next_one_two_seconds_away(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::default());
    let session = open(cx, &disk);
    let attempts = || disk.write_attempts.load(Ordering::SeqCst);
    publish(cx, &session, &[1, 2, 3]);
    see(cx, &session, 1);
    disk.refuses_writes.store(true, Ordering::SeqCst);
    let release = disk.hold_next_call();
    close(cx, &session);
    disk.refuses_writes.store(false, Ordering::SeqCst);
    see(cx, &session, 2);
    wait(cx, Duration::from_millis(2_100));
    see(cx, &session, 3);
    wait(cx, Duration::from_millis(1_800));
    assert_eq!(attempts(), 1, "the second is due and waits for the first");

    release.send(()).expect("the write waits");
    cx.run_until_parked();
    assert_eq!(attempts(), 2, "at 3.9 s");
    see(cx, &session, 1);
    session.update(cx, |s, cx| {
        s.dismiss_event(&[EventKey::Host(row_id(1))], cx)
    });
    wait(cx, Duration::from_millis(1_900));
    assert_eq!(attempts(), 2, "the timer for 4.1 s came too early");
    wait(cx, Duration::from_millis(200));
    assert_eq!(attempts(), 3);
}

#[gpui::test]
fn a_write_on_closing_puts_off_the_scheduled_one(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::default());
    let session = open(cx, &disk);
    publish(cx, &session, &[1, 2]);
    see(cx, &session, 1);
    wait(cx, Duration::from_millis(1_900));
    close(cx, &session);
    see(cx, &session, 2);
    wait(cx, Duration::from_millis(1_900));
    assert_eq!(disk.inner.commit_count(), 1, "3.8 s");
    wait(cx, Duration::from_millis(200));
    assert_eq!(disk.inner.commit_count(), 2);
    assert_eq!(disk.read_marks(), [row_id(1), row_id(2)]);
}

#[gpui::test]
fn a_failed_write_is_told_once_and_made_up_for(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::default());
    let session = open(cx, &disk);
    publish(cx, &session, &[1, 2]);
    disk.refuses_writes.store(true, Ordering::SeqCst);
    for cursor in [1, 2] {
        see(cx, &session, cursor);
        close(cx, &session);
    }
    session.read_with(cx, |s, _| {
        assert_eq!((s.center.log.len(), s.toasts.len()), (1, 0));
        assert_eq!(s.center.log[0].times, 1);
    });
    disk.refuses_writes.store(false, Ordering::SeqCst);
    close(cx, &session);
    assert_eq!(disk.read_marks(), [row_id(1), row_id(2)]);
}

#[gpui::test]
fn unreadable_marks_are_told_once_and_never_overwritten_unread(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::holding(&[1]));
    let session = open(cx, &disk);
    disk.refuses_reads.store(true, Ordering::SeqCst);
    publish(cx, &session, &[1, 2]);
    publish(cx, &session, &[1, 2, 3]);
    assert_eq!(log_len(cx, &session), 1);
    see(cx, &session, 2);
    close(cx, &session);
    assert_eq!(log_len(cx, &session), 1);
    assert_eq!(disk.read_marks(), [row_id(1)], "the stored ones are safe");

    disk.refuses_reads.store(false, Ordering::SeqCst);
    close(cx, &session);
    wait(cx, Duration::from_secs(3));
    assert_eq!(disk.read_marks(), [row_id(1), row_id(2)], "both kept");
}

#[gpui::test]
fn damaged_marks_are_told_once_and_start_over(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk {
        is_damaged: true,
        ..Default::default()
    });
    let session = open(cx, &disk);
    publish(cx, &session, &[1]);
    publish(cx, &session, &[1, 2]);
    session.read_with(cx, |s, _| {
        assert_eq!((s.center.log.len(), s.toasts.len()), (1, 0));
        assert!(s.center.log[0].title.contains("not a list"));
        assert!(s.center.marks.is_empty());
    });
}

#[gpui::test]
fn marks_of_rows_that_leave_the_journal_leave_storage_too(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::holding(&[1, 2]));
    let session = open(cx, &disk);
    publish(cx, &session, &[1, 2]);
    wait(cx, Duration::from_secs(5));
    assert_eq!(disk.inner.commit_count(), 1, "nothing has changed yet");
    publish(cx, &session, &[2]);
    wait(cx, Duration::from_millis(2_100));
    assert_eq!(disk.read_marks(), [row_id(2)]);
}

#[gpui::test]
fn closing_during_the_first_read_writes_as_soon_as_it_ends(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::holding(&[1]));
    let session = open(cx, &disk);
    let release = disk.hold_next_call();
    publish(cx, &session, &[1, 2]);
    see(cx, &session, 2);
    close(cx, &session);
    assert_eq!(disk.read_marks(), [row_id(1)], "the read is still running");
    release.send(()).expect("the read waits");
    cx.run_until_parked();
    assert_eq!(
        disk.read_marks(),
        [row_id(1), row_id(2)],
        "no time has passed"
    );
}

#[gpui::test]
fn closing_during_a_write_writes_the_newer_marks_after_it(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::default());
    let session = open(cx, &disk);
    publish(cx, &session, &[1, 2]);
    see(cx, &session, 1);
    disk.refuses_writes.store(true, Ordering::SeqCst);
    let release = disk.hold_next_call();
    close(cx, &session);
    disk.refuses_writes.store(false, Ordering::SeqCst);
    see(cx, &session, 2);
    close(cx, &session);
    assert_eq!(
        disk.write_attempts.load(Ordering::SeqCst),
        1,
        "one at a time"
    );
    release.send(()).expect("the write waits");
    cx.run_until_parked();
    assert_eq!(disk.write_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(disk.read_marks(), [row_id(1), row_id(2)]);
}

#[gpui::test]
fn a_late_error_of_an_earlier_store_changes_and_tells_nothing(cx: &mut TestAppContext) {
    for fails_on_read in [true, false] {
        let old = Arc::new(Disk::default());
        let session = open(cx, &old);
        let release = if fails_on_read {
            old.refuses_reads.store(true, Ordering::SeqCst);
            let release = old.hold_next_call();
            publish(cx, &session, &[1, 2]);
            release
        } else {
            publish(cx, &session, &[1, 2]);
            see(cx, &session, 1);
            old.refuses_writes.store(true, Ordering::SeqCst);
            let release = old.hold_next_call();
            close(cx, &session);
            release
        };

        let new = Arc::new(Disk::holding(&[2]));
        let store = session.read_with(cx, |s, _| store_on(&s.rt, &new));
        session.update(cx, |s, _| s.store = store);
        publish(cx, &session, &[1, 2, 3]);
        let state = |cx: &mut TestAppContext| {
            session.read_with(cx, |s, _| (s.center.clone(), s.last_error.clone()))
        };
        let before = state(cx);
        assert_eq!(before.0.marks.read, BTreeSet::from([row_id(2)]));
        release.send(()).expect("the call waits");
        cx.run_until_parked();
        assert_eq!(state(cx), before);
        assert!(before.0.log.is_empty() && before.1.is_none());

        see(cx, &session, 3);
        close(cx, &session);
        assert_eq!(new.read_marks(), [row_id(2), row_id(3)]);
        assert!(old.read_marks().is_empty());
    }
}

#[gpui::test]
fn telling_a_failed_write_causes_no_further_write(cx: &mut TestAppContext) {
    let disk = Arc::new(Disk::default());
    let session = open(cx, &disk);
    let attempts = || disk.write_attempts.load(Ordering::SeqCst);
    publish(cx, &session, &[1, 2]);
    disk.refuses_writes.store(true, Ordering::SeqCst);
    for (cursor, expected) in [(1, 1), (2, 2)] {
        see(cx, &session, cursor);
        for _ in 0..5 {
            wait(cx, Duration::from_millis(2_100));
            session.update(cx, |s, cx| {
                let rows = s.center.log.iter().map(|e| EventKey::Device(e.id));
                s.note_exposed(events(rows.collect::<Vec<_>>()), cx);
            });
        }
        assert_eq!(attempts(), expected, "one for each change");
        assert_eq!(log_len(cx, &session), 1);
    }
    session.read_with(cx, |s, _| assert_eq!(s.center.log[0].times, 1));
}
