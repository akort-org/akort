//! The marks follow the journal and reach device storage.

use std::sync::atomic::{AtomicBool, Ordering};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    ActivityMarks, AkortStore, BackendMode, ClientError, DeviceScope, DeviceStorage, LocalBatch,
    LocalState, MemoryDeviceStorage, Rpc, connect,
};
use gpui::AppContext as _;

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

    fn read_marks(&self) -> Vec<String> {
        let marks = self.inner.state(&scope()).activity_marks;
        marks.read.into_iter().collect()
    }
}

impl DeviceStorage for Disk {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        if self.refuses_reads.load(Ordering::SeqCst) {
            return Box::pin(async { Err(ClientError::DeviceStorage("unreadable".into())) });
        }
        let mut state = self.inner.state(&scope);
        if self.is_damaged {
            state.activity_marks_refused = Some("not a list".to_owned());
        }
        Box::pin(async move { Ok(state) })
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        if self.refuses_writes.load(Ordering::SeqCst) {
            return Box::pin(async { Err(ClientError::DeviceStorage("disk full".into())) });
        }
        self.inner.commit(batch)
    }
}

/// A session whose journal has not been loaded.
fn open(cx: &mut TestAppContext, disk: &Arc<Disk>) -> Entity<DesktopSession> {
    let rt = test_runtime();
    let connected = rt.block_on(connect(BackendMode::Shadow));
    let client = connected.expect("shadow connects").client;
    let store = AkortStore::with_storage(client, scope(), disk.clone());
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
    let connected = rt.block_on(connect(BackendMode::Shadow));
    let client = connected.expect("shadow connects").client;
    let store = AkortStore::with_storage(client, scope(), disk);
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
