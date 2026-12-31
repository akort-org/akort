//! Tests for activity marks persistence, refusal, size budget, save ordering, and restore semantics.

#[allow(dead_code)]
#[path = "../../activity/tests/host.rs"]
mod host;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use akort_proto::MAX_ACTIVITY_ROWS;
use host::{Host, journal_interest, quiet};
use parking_lot::Mutex;

use super::ActivityMarks;
use crate::ClientError;
use crate::client::Rpc;
use crate::outbox::{DeviceScope, DeviceStorage, LocalBatch, LocalState, MemoryDeviceStorage};
use crate::store::AkortStore;

fn scope(env: &str) -> DeviceScope {
    DeviceScope {
        environment_id: env.to_owned(),
        principal_id: "owner".to_owned(),
        device_id: "dev".to_owned(),
    }
}

fn mark_id(cursor: u64, unique: u64) -> String {
    format!("{cursor:020}-00000000000070008000{unique:012x}")
}

fn open_with_storage(host: &Host, storage: Arc<dyn DeviceStorage>) -> AkortStore {
    let store = AkortStore::with_storage(Arc::new(host.clone()), scope("env-local"), storage);
    store.open_interest(journal_interest());
    store.start();
    store
}

#[derive(Clone, Default)]
struct ScriptedStorage {
    inner: MemoryDeviceStorage,
    refused_reason: Arc<Mutex<Option<String>>>,
    fail_commits: Arc<AtomicBool>,
}

impl DeviceStorage for ScriptedStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        let mut state = self.inner.state(&scope);
        if let Some(reason) = self.refused_reason.lock().clone() {
            state.activity_marks = ActivityMarks::default();
            state.activity_marks_refused = Some(reason);
        }
        Box::pin(async move { Ok(state) })
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        if self.fail_commits.load(Ordering::SeqCst) {
            return Box::pin(async { Err(ClientError::DeviceStorage("disk full".into())) });
        }
        if batch.activity_marks.is_some() {
            *self.refused_reason.lock() = None;
        }
        self.inner.commit(batch)
    }
}

#[tokio::test(start_paused = true)]
async fn marks_round_trip_and_empty_store_loads_empty() {
    let host = Host::with_rows(0);
    let storage = Arc::new(MemoryDeviceStorage::new());

    let first = AkortStore::with_storage(Arc::new(host.clone()), scope("env-a"), storage.clone());
    assert!(first.activity_marks().is_empty());
    first.load_activity_marks().await.unwrap();
    assert!(first.activity_marks().is_empty());
    assert_eq!(first.activity_marks_refused(), None);

    let mut marks = ActivityMarks::default();
    marks.read.insert(mark_id(11, 1));
    marks.dismissed.insert(mark_id(12, 2));
    first.save_activity_marks(&marks).await.unwrap();
    assert_eq!(first.activity_marks(), marks);

    let other_env =
        AkortStore::with_storage(Arc::new(host.clone()), scope("env-b"), storage.clone());
    other_env.load_activity_marks().await.unwrap();
    assert!(other_env.activity_marks().is_empty());

    let reopened = AkortStore::with_storage(Arc::new(host), scope("env-a"), storage);
    reopened.load_activity_marks().await.unwrap();
    assert_eq!(reopened.activity_marks(), marks);
    assert_eq!(reopened.activity_marks_refused(), None);
}

#[tokio::test(start_paused = true)]
async fn malformed_and_oversized_marks_are_refused_and_write_errors_surface() {
    let host = Host::with_rows(0);
    let storage = Arc::new(ScriptedStorage::default());
    *storage.refused_reason.lock() = Some("field `activity_marks` is not a string".into());

    let store = AkortStore::with_storage(Arc::new(host.clone()), scope("env-a"), storage.clone());
    store.load_activity_marks().await.unwrap();
    assert!(store.activity_marks().is_empty());
    assert_eq!(
        store.activity_marks_refused().as_deref(),
        Some("field `activity_marks` is not a string")
    );

    store.load_activity_marks().await.unwrap();
    assert!(store.activity_marks_refused().is_some());

    storage.fail_commits.store(true, Ordering::SeqCst);
    let mut next = ActivityMarks::default();
    next.read.insert(mark_id(11, 1));
    let err = store.save_activity_marks(&next).await.unwrap_err();
    assert!(matches!(err, ClientError::DeviceStorage(_)));
    assert!(store.activity_marks_refused().is_some());

    storage.fail_commits.store(false, Ordering::SeqCst);
    let mut newer = ActivityMarks::default();
    newer.read.insert(mark_id(12, 2));
    let older_ok = store.save_activity_marks(&next);
    let newer_fail = store.save_activity_marks(&newer);
    older_ok.await.unwrap();
    storage.fail_commits.store(true, Ordering::SeqCst);
    assert!(matches!(
        newer_fail.await,
        Err(ClientError::DeviceStorage(_))
    ));
    assert_eq!(store.activity_marks_refused(), None);
    storage.fail_commits.store(false, Ordering::SeqCst);
    store.save_activity_marks(&next).await.unwrap();
    assert_eq!(store.activity_marks(), next);

    assert_eq!(
        ActivityMarks::from_storage_string("\n"),
        Ok(ActivityMarks::default())
    );
    let mut empty_id = ActivityMarks::default();
    empty_id.read.insert(String::new());
    assert!(matches!(
        store.save_activity_marks(&empty_id).await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(ActivityMarks::from_storage_string(" \n").is_err());

    for bad_id in [
        "short",
        "00000000000000000001-abc",
        "00000000000000000001-0000000000007000800000000000000A",
        "00000000000000000001-00000000-0000-7000-8000-000000000001",
    ] {
        let mut bad = ActivityMarks::default();
        bad.read.insert(bad_id.to_owned());
        assert!(
            matches!(
                store.save_activity_marks(&bad).await,
                Err(ClientError::InvalidArgument(_))
            ),
            "bad id `{bad_id}` must be refused"
        );
        assert!(ActivityMarks::from_storage_string(&format!("{bad_id}\n")).is_err());
    }

    let too_many: BTreeSet<String> = (1..=(MAX_ACTIVITY_ROWS as u64 + 1))
        .map(|i| mark_id(i, i))
        .collect();
    let oversized = ActivityMarks {
        read: too_many.clone(),
        dismissed: BTreeSet::new(),
    };
    assert!(matches!(
        store.save_activity_marks(&oversized).await,
        Err(ClientError::InvalidArgument(_))
    ));

    let raw_storage = Arc::new(MemoryDeviceStorage::new());
    let mut batch = LocalBatch::new(scope("env-over"));
    batch.activity_marks = Some(ActivityMarks {
        read: BTreeSet::new(),
        dismissed: too_many,
    });
    raw_storage.commit(batch).await.unwrap();

    let loader = AkortStore::with_storage(Arc::new(host), scope("env-over"), raw_storage);
    loader.load_activity_marks().await.unwrap();
    assert!(loader.activity_marks().is_empty());
    assert!(loader.activity_marks_refused().is_some());
}

#[test]
fn two_thousand_marks_encode_below_110_kb_and_round_trip() {
    let mut marks = ActivityMarks::default();
    for i in 1..=(MAX_ACTIVITY_ROWS as u64) {
        marks.read.insert(mark_id(i, i));
        marks
            .dismissed
            .insert(mark_id(MAX_ACTIVITY_ROWS as u64 + i, i));
    }
    assert_eq!(marks.read.len() + marks.dismissed.len(), 2_000);
    let encoded = marks.to_storage_string();
    assert!(
        encoded.len() < 110 * 1024,
        "2,000 encoded marks must stay below 110 KB, got {}",
        encoded.len()
    );
    let decoded = ActivityMarks::from_storage_string(&encoded).unwrap();
    assert_eq!(decoded, marks);
}

#[tokio::test(start_paused = true)]
async fn dropped_older_save_cannot_overwrite_a_newer_save() {
    let host = Host::with_rows(0);
    let storage = Arc::new(MemoryDeviceStorage::new());
    let store =
        AkortStore::with_storage(Arc::new(host.clone()), scope("env-order"), storage.clone());

    let mut older = ActivityMarks::default();
    older.read.insert(mark_id(10, 1));
    let mut newer = ActivityMarks::default();
    newer.read.insert(mark_id(20, 2));

    let older_fut = store.save_activity_marks(&older);
    let newer_fut = store.save_activity_marks(&newer);

    newer_fut.await.unwrap();
    older_fut.await.unwrap();

    assert_eq!(store.activity_marks(), newer);
    assert_eq!(storage.state(&scope("env-order")).activity_marks, newer);

    // An older save arriving after a newer empty save cannot bring old marks back.
    let old_nonempty_fut = store.save_activity_marks(&older);
    let empty_fut = store.save_activity_marks(&ActivityMarks::default());
    empty_fut.await.unwrap();
    old_nonempty_fut.await.unwrap();
    assert!(store.activity_marks().is_empty());
    assert!(storage.state(&scope("env-order")).activity_marks.is_empty());

    // A second AkortStore on the same storage gets higher sequence numbers and is not skipped.
    let second = AkortStore::with_storage(Arc::new(host), scope("env-order"), storage.clone());
    let mut from_second = ActivityMarks::default();
    from_second.dismissed.insert(mark_id(30, 3));
    second.save_activity_marks(&from_second).await.unwrap();
    assert_eq!(
        storage.state(&scope("env-order")).activity_marks,
        from_second
    );
}

#[tokio::test(start_paused = true)]
async fn restored_host_keeps_pre_backup_rows_read_and_leaves_reused_cursors_unread() {
    let host = Host::with_rows(3);
    let pre_backup_ids: Vec<String> = host.state().rows.keys().cloned().collect();
    host.state().head = 100;
    let backup = host.state().backup();
    for _ in 0..4 {
        host.state().skip_and_write(10);
    }
    assert_eq!(host.state().head, 140);

    let storage = Arc::new(MemoryDeviceStorage::new());
    let store = open_with_storage(&host, storage);
    quiet().await;

    let post_backup_ids: Vec<String> = store
        .snapshot()
        .activity
        .rows
        .keys()
        .filter(|id| !pre_backup_ids.contains(*id))
        .cloned()
        .collect();
    assert_eq!(post_backup_ids.len(), 4);

    let mut marks = ActivityMarks::default();
    marks.dismissed.insert(pre_backup_ids[0].clone());
    for id in &pre_backup_ids[1..] {
        marks.read.insert(id.clone());
    }
    // Dismiss one post-backup row and mark the rest read, so reused cursors cover both sets.
    marks.dismissed.insert(post_backup_ids[0].clone());
    for id in &post_backup_ids[1..] {
        marks.read.insert(id.clone());
    }
    store.save_activity_marks(&marks).await.unwrap();
    let reused_dismissed_cursor = post_backup_ids[0][..20].to_owned();
    let old_post_backup_cursors: BTreeSet<String> = post_backup_ids
        .iter()
        .map(|id| id[..20].to_owned())
        .collect();
    assert_eq!(old_post_backup_cursors.len(), 4);

    {
        let mut state = host.state();
        state.restore(backup);
        for _ in 0..5 {
            state.skip_and_write(10);
        }
        assert_eq!(state.head, 150);
    }
    quiet().await;

    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.activity.rows.values().collect::<Vec<_>>(),
        host.state().rows.values().collect::<Vec<_>>()
    );
    let current_marks = store.activity_marks();
    assert!(current_marks.is_dismissed(&pre_backup_ids[0]));
    for id in &pre_backup_ids[1..] {
        assert!(snapshot.activity.rows.contains_key(id));
        assert!(current_marks.is_read(id), "pre-backup row stays read");
    }
    let mut reused_cursor_hits = 0;
    let mut saw_reused_dismissed_cursor = false;
    for id in snapshot.activity.rows.keys() {
        if !pre_backup_ids.contains(id) {
            assert!(
                !current_marks.is_read(id) && !current_marks.is_dismissed(id),
                "post-restore row {id} must be unread"
            );
            if old_post_backup_cursors.contains(&id[..20]) {
                reused_cursor_hits += 1;
            }
            if &id[..20] == reused_dismissed_cursor {
                saw_reused_dismissed_cursor = true;
            }
        }
    }
    assert_eq!(reused_cursor_hits, 4);
    assert!(saw_reused_dismissed_cursor);
}

#[tokio::test(start_paused = true)]
async fn restored_host_while_client_was_closed_keeps_stored_marks_exact() {
    let host = Host::with_rows(3);
    let pre_backup_ids: Vec<String> = host.state().rows.keys().cloned().collect();
    host.state().head = 100;
    let backup = host.state().backup();
    for _ in 0..4 {
        host.state().skip_and_write(10);
    }
    assert_eq!(host.state().head, 140);

    let storage = Arc::new(MemoryDeviceStorage::new());
    let old_post_backup_cursors: BTreeSet<String>;
    let reused_dismissed_cursor: String;
    {
        let store = open_with_storage(&host, storage.clone());
        quiet().await;
        let post_backup_ids: Vec<String> = store
            .snapshot()
            .activity
            .rows
            .keys()
            .filter(|id| !pre_backup_ids.contains(*id))
            .cloned()
            .collect();
        assert_eq!(post_backup_ids.len(), 4);

        let mut marks = ActivityMarks::default();
        marks.dismissed.insert(pre_backup_ids[0].clone());
        for id in &pre_backup_ids[1..] {
            marks.read.insert(id.clone());
        }
        marks.dismissed.insert(post_backup_ids[0].clone());
        for id in &post_backup_ids[1..] {
            marks.read.insert(id.clone());
        }
        store.save_activity_marks(&marks).await.unwrap();
        reused_dismissed_cursor = post_backup_ids[0][..20].to_owned();
        old_post_backup_cursors = post_backup_ids
            .iter()
            .map(|id| id[..20].to_owned())
            .collect();
        store.close();
    }
    assert_eq!(old_post_backup_cursors.len(), 4);

    {
        let mut state = host.state();
        state.restore(backup);
        for _ in 0..5 {
            state.skip_and_write(10);
        }
        assert_eq!(state.head, 150);
    }

    let reopened = open_with_storage(&host, storage);
    reopened.restore_outbox().await.unwrap();
    quiet().await;

    let snapshot = reopened.snapshot();
    assert_eq!(
        snapshot.activity.rows.values().collect::<Vec<_>>(),
        host.state().rows.values().collect::<Vec<_>>()
    );
    let loaded_marks = reopened.activity_marks();
    assert!(loaded_marks.is_dismissed(&pre_backup_ids[0]));
    for id in &pre_backup_ids[1..] {
        assert!(snapshot.activity.rows.contains_key(id));
        assert!(loaded_marks.is_read(id), "pre-backup row stays read");
    }
    let mut reused_cursor_hits = 0;
    let mut saw_reused_dismissed_cursor = false;
    for id in snapshot.activity.rows.keys() {
        if !pre_backup_ids.contains(id) {
            assert!(
                !loaded_marks.is_read(id) && !loaded_marks.is_dismissed(id),
                "post-restore row {id} must be unread"
            );
            if old_post_backup_cursors.contains(&id[..20]) {
                reused_cursor_hits += 1;
            }
            if &id[..20] == reused_dismissed_cursor {
                saw_reused_dismissed_cursor = true;
            }
        }
    }
    assert_eq!(reused_cursor_hits, 4);
    assert!(saw_reused_dismissed_cursor);
}
