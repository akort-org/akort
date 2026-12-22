//! Applied cursors are visible at once, saved in batches, and acknowledged only once saved.

use std::sync::Arc;
use std::time::Duration;

use akort_client::v1::event::Change;
use akort_client::{AkortStore, Collection, InterestSpec, StoreSnapshot, v1};
use tokio::time::Instant;

use crate::common::{HookedClient, interest_live, live_env, scope, shadow, until, within};
use crate::storage::{Step, TestStorage, Write};

const WINDOW: Duration = Duration::from_millis(500);

fn mission(revision: u64) -> Change {
    Change::Mission(v1::Mission {
        r#ref: Some(v1::Ref {
            kind: "missions".into(),
            id: "m-1".into(),
            revision,
            environment_id: String::new(),
        }),
        title: format!("Revision {revision}"),
        ..Default::default()
    })
}

fn generation(snapshot: &StoreSnapshot) -> u64 {
    snapshot.interest("environment").unwrap().generation
}

fn title(store: &AkortStore) -> String {
    store.snapshot().missions["m-1"].title.clone()
}

fn store_on(storage: &TestStorage) -> (Arc<HookedClient>, AkortStore) {
    let hooked = HookedClient::wrap(shadow().0, true);
    let store = AkortStore::with_storage(hooked.clone(), scope(), Arc::new(storage.clone()));
    store.open_environment_interest();
    store.start();
    (hooked, store)
}

/// A live store with nothing left to save, and the acknowledgments cleared.
async fn settled(storage: &TestStorage) -> (Arc<HookedClient>, AkortStore) {
    let (hooked, store) = store_on(storage);
    until(&store, live_env).await;
    within(store.flush_cursors()).await.unwrap();
    wait_for_ack(&hooked, 0).await;
    hooked.acks.lock().clear();
    (hooked, store)
}

async fn wait_for_ack(hooked: &HookedClient, cursor: u64) {
    within(async {
        while !hooked.acks.lock().iter().any(|ack| ack.cursor == cursor) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// Sends the `environment` deltas `cursors` and waits until the view shows the last one.
async fn apply(hooked: &HookedClient, store: &AkortStore, cursors: std::ops::RangeInclusive<u64>) {
    let last = *cursors.end();
    for cursor in cursors {
        hooked
            .push_delta("environment", cursor, mission(cursor))
            .await;
    }
    until(store, move |s| {
        s.interest("environment").unwrap().applied_cursor == Some(last)
    })
    .await;
}

fn saved(cursor: u64) -> Vec<(String, u64)> {
    vec![("environment".into(), cursor)]
}

#[tokio::test(start_paused = true)]
async fn the_cursors_of_one_window_become_one_commit() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    store.open_interest(InterestSpec {
        interest_id: "missions".into(),
        collection: Collection::Missions,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    });
    until(&store, |s| interest_live(s, "missions")).await;
    let before = storage.saved().len();
    let start = Instant::now();
    apply(&hooked, &store, 1..=20).await;
    hooked.push_delta("missions", 20, mission(20)).await;
    until(&store, |s| {
        s.interest("missions").unwrap().applied_cursor == Some(20)
    })
    .await;
    assert!(start.elapsed() < WINDOW, "applying waits for no window");
    assert_eq!(storage.saved().len(), before);

    wait_for_ack(&hooked, 20).await;
    tokio::time::sleep(WINDOW * 4).await;
    let commits = storage.saved().split_off(before);
    assert_eq!(
        commits,
        [vec![
            ("environment".to_owned(), 20),
            ("missions".to_owned(), 20)
        ]]
    );
    let acks = hooked.acks.lock();
    assert_eq!(acks.len(), 2, "one per interest: {acks:?}");
    assert!(acks.iter().all(|ack| ack.cursor == 20));
    store.close();
}

#[tokio::test(start_paused = true)]
async fn a_slow_disk_delays_acks_but_neither_frames_nor_other_writes_pile_up() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    let before = storage.saved().len();
    let (started, release) = storage.hold_next(Write::Cursors);
    let (second_started, second_release) = storage.hold_next(Write::Cursors);
    second_release.send(()).unwrap();
    let mut second_started = second_started;
    apply(&hooked, &store, 1..=1).await;
    within(started).await.unwrap();
    apply(&hooked, &store, 2..=50).await;
    tokio::time::sleep(WINDOW * 5).await;
    assert_eq!(title(&store), "Revision 50");
    assert!(hooked.acks.lock().is_empty(), "nothing is saved yet");
    assert!(
        second_started.try_recv().is_err(),
        "one cursor write at a time"
    );

    release.send(()).unwrap();
    wait_for_ack(&hooked, 50).await;
    let cursors: Vec<u64> = hooked.acks.lock().iter().map(|ack| ack.cursor).collect();
    assert_eq!(cursors, [1, 50]);
    assert_eq!(
        storage.saved().split_off(before),
        [saved(1), saved(50)],
        "saved before acknowledged, in order"
    );
    store.close();
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_keeps_the_newest_cursor_and_tries_again() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    storage.refuse_next(Write::Cursors);
    apply(&hooked, &store, 1..=3).await;
    storage
        .wait_for(|steps| steps.contains(&Step::Refused(Write::Cursors)))
        .await;
    assert!(hooked.acks.lock().is_empty());
    assert_eq!(storage.state().cursors["environment"].cursor, 0);
    apply(&hooked, &store, 4..=4).await;
    wait_for_ack(&hooked, 4).await;
    assert_eq!(storage.state().cursors["environment"].cursor, 4);
    assert_eq!(hooked.acks.lock().len(), 1);
    store.close();
}

#[tokio::test(start_paused = true)]
async fn a_lost_connection_and_a_close_save_at_once() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    let first = generation(&store.snapshot());
    let start = Instant::now();
    apply(&hooked, &store, 1..=2).await;
    hooked.drop_stream().await;
    storage
        .wait_for(|steps| steps.contains(&Step::Saved(saved(2))))
        .await;
    assert!(start.elapsed() < WINDOW);

    until(&store, move |s| live_env(s) && generation(s) > first).await;
    within(store.flush_cursors()).await.unwrap();
    let start = Instant::now();
    apply(&hooked, &store, 3..=7).await;
    store.close();
    storage
        .wait_for(|steps| steps.contains(&Step::Saved(saved(7))))
        .await;
    assert!(start.elapsed() < WINDOW);
}

#[tokio::test(start_paused = true)]
async fn a_cursor_a_closed_store_could_not_save_is_saved_after_it_reopens() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    storage.refuse_next(Write::Cursors);
    apply(&hooked, &store, 1..=3).await;
    store.close();
    storage
        .wait_for(|steps| steps.contains(&Step::Refused(Write::Cursors)))
        .await;
    tokio::time::sleep(WINDOW * 4).await;
    assert_eq!(storage.state().cursors["environment"].cursor, 0);
    store.start();
    storage
        .wait_for(|steps| steps.contains(&Step::Saved(saved(3))))
        .await;
    store.close();
}

#[tokio::test(start_paused = true)]
async fn a_cursor_saved_after_its_generation_ended_is_not_acknowledged() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    let (started, release) = storage.hold_next(Write::Cursors);
    let first = generation(&store.snapshot());
    apply(&hooked, &store, 1..=5).await;
    within(started).await.unwrap();
    hooked.drop_stream().await;
    until(&store, move |s| live_env(s) && generation(s) > first).await;
    release.send(()).unwrap();
    storage
        .wait_for(|steps| steps.contains(&Step::Saved(saved(5))))
        .await;
    apply(&hooked, &store, 6..=6).await;
    wait_for_ack(&hooked, 6).await;
    let acks = hooked.acks.lock();
    assert!(
        acks.iter().all(|ack| ack.generation > first),
        "the first generation is retired: {acks:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reopened_interest_never_saves_the_position_of_the_one_it_replaced() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    let before = storage.saved().len();
    apply(&hooked, &store, 1..=9).await;
    store.close_interest("environment");
    store.open_environment_interest();
    until(&store, live_env).await;
    tokio::time::sleep(WINDOW * 2).await;
    assert_eq!(storage.saved().split_off(before), [saved(0)]);
    store.close();
}

#[tokio::test(start_paused = true)]
async fn a_crash_before_the_write_replays_to_the_same_view() {
    let storage = TestStorage::new();
    let (hooked, store) = settled(&storage).await;
    apply(&hooked, &store, 1..=8).await;
    let seen = title(&store);
    assert!(storage.state().cursors["environment"].cursor < 8);
    drop(store);

    let (hooked, restarted) = store_on(&storage);
    until(&restarted, live_env).await;
    apply(&hooked, &restarted, 1..=8).await;
    assert_eq!(title(&restarted), seen);
    let first = generation(&restarted.snapshot());
    hooked.drop_stream().await;
    until(&restarted, move |s| live_env(s) && generation(s) > first).await;
    apply(&hooked, &restarted, 3..=8).await;
    assert_eq!(title(&restarted), seen, "replayed rows change nothing");
    restarted.close();
}
