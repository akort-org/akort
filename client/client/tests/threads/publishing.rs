//! How many snapshots a store publishes for the frames it reads, and calls made while it reads them.

use crate::common;
use std::sync::Arc;

use akort_client::v1::client_frame::Frame as Sent;
use akort_client::v1::event::Change;
use akort_client::v1::server_frame::Frame;
use akort_client::{
    AkortClient, AkortStore, Collection, InterestPhase, InterestSpec, InterestStatus,
    MemoryDeviceStorage, StoreSnapshot, v1,
};

use crate::client::ScriptedClient;
use crate::common::{HookedClient, interest_live, scope, shadow, until};

const INTEREST: &str = "missions";
/// The Shadow host refuses pages at a cut it has not reached.
const CUT: u64 = 0;
/// Opened before the stream, so connecting subscribes the second generation.
const GENERATION: u64 = 2;

fn mission(id: &str, revision: u64) -> Change {
    Change::Mission(v1::Mission {
        r#ref: Some(v1::Ref {
            kind: "missions".into(),
            id: id.into(),
            revision,
            environment_id: String::new(),
        }),
        title: format!("Revision {revision}"),
        ..Default::default()
    })
}

fn delta(cursor: u64, change: Option<Change>) -> Frame {
    Frame::Delta(v1::DeltaFrame {
        cursor,
        interest_id: INTEREST.into(),
        generation: GENERATION,
        event: change.map(|change| v1::Event {
            event_id: format!("event-{cursor}"),
            client_request_id: None,
            change: Some(change),
        }),
    })
}

fn ready() -> Frame {
    Frame::Ready(v1::SubscribeReady {
        interest_id: INTEREST.into(),
        generation: GENERATION,
        snapshot_cursor: CUT,
        stream_epoch: "epoch-1".into(),
    })
}

fn caught_up(cursor: u64) -> Frame {
    Frame::CaughtUp(v1::CaughtUpFrame {
        interest_id: INTEREST.into(),
        generation: GENERATION,
        cursor,
    })
}

fn status(snapshot: &StoreSnapshot) -> &InterestStatus {
    snapshot.interest(INTEREST).expect("open interest")
}

fn subscribed(generation: u64) -> impl Fn(&Sent) -> Option<v1::SubscribeRequest> {
    move |frame| match frame {
        Sent::Subscribe(request) if request.generation == generation => Some(request.clone()),
        _ => None,
    }
}

fn acknowledged(cursor: u64) -> impl Fn(&Sent) -> Option<()> {
    move |frame| matches!(frame, Sent::Ack(ack) if ack.cursor == cursor).then_some(())
}

/// A subscribed store whose stream delivered nothing yet.
async fn subscribed_store(
    base: Arc<dyn AkortClient>,
    storage: &MemoryDeviceStorage,
) -> (Arc<ScriptedClient>, AkortStore) {
    let client = ScriptedClient::new(base);
    let store = AkortStore::with_storage(client.clone(), scope(), Arc::new(storage.clone()));
    store.open_interest(InterestSpec {
        interest_id: INTEREST.into(),
        collection: Collection::Missions,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    });
    store.start();
    client.wait_sent(subscribed(GENERATION)).await;
    (client, store)
}

async fn live_store(storage: &MemoryDeviceStorage) -> (Arc<ScriptedClient>, AkortStore) {
    let (client, store) = subscribed_store(shadow().0, storage).await;
    client.deliver([ready()]);
    until(&store, |s| interest_live(s, INTEREST)).await;
    (client, store)
}

#[tokio::test]
async fn ready_frames_are_reduced_in_order_and_published_once_per_batch() {
    let (client, store) = live_store(&MemoryDeviceStorage::new()).await;
    let before = store.snapshot().revision;
    client.deliver((1..=200).map(|n| delta(CUT + n, Some(mission(&format!("m-{n}"), n)))));
    let after = until(&store, |s| status(s).applied_cursor == Some(CUT + 200)).await;
    assert!(
        after.revision - before <= 2,
        "{before} -> {}",
        after.revision
    );
    for n in 1..=200 {
        assert!(after.missions.contains_key(&format!("m-{n}")), "m-{n}");
    }

    let before = after.revision;
    client.deliver((201..=800).map(|n| delta(CUT + n, Some(mission("same", n)))));
    let after = until(&store, |s| status(s).applied_cursor == Some(CUT + 800)).await;
    assert_eq!(after.revision - before, 3, "600 frames in batches of 256");
    assert_eq!(after.missions["same"].title, "Revision 800");
    store.close();
}

#[tokio::test(start_paused = true)]
async fn cursor_only_frames_publish_nothing_but_are_saved_and_acknowledged() {
    let storage = MemoryDeviceStorage::new();
    let (client, store) = live_store(&storage).await;
    let before = store.snapshot().revision;
    for cursor in CUT + 1..=CUT + 200 {
        client.deliver([delta(cursor, None)]);
        tokio::task::yield_now().await;
    }
    client.wait_sent(acknowledged(CUT + 200)).await;
    let saved = &storage.state(&scope()).cursors[INTEREST];
    assert_eq!(saved.cursor, CUT + 200);
    let quiet = store.snapshot();
    assert_eq!(quiet.revision, before);
    assert_eq!(status(&quiet).applied_cursor, Some(CUT));

    store.set_draft("thread", "any later publish");
    let next = store.snapshot();
    assert_eq!(status(&next).applied_cursor, Some(CUT + 200));
    store.close();
}

#[tokio::test(start_paused = true)]
async fn becoming_caught_up_publishes_once() {
    let (client, store) = live_store(&MemoryDeviceStorage::new()).await;
    let before = store.snapshot();
    assert!(!status(&before).caught_up);
    client.deliver([caught_up(CUT)]);
    let after = until(&store, |s| status(s).caught_up).await;
    assert_eq!(after.revision, before.revision + 1);
    client.deliver([caught_up(CUT + 1), caught_up(CUT + 2)]);
    client.wait_sent(acknowledged(CUT + 2)).await;
    assert_eq!(store.snapshot().revision, after.revision);
    store.close();
}

#[tokio::test]
async fn a_new_phase_or_generation_publishes_without_any_event() {
    let hooked = HookedClient::wrap(shadow().0, false);
    hooked
        .hooks
        .list_missions
        .set(|_| Box::pin(std::future::pending()));
    let (client, store) = subscribed_store(hooked, &MemoryDeviceStorage::new()).await;
    client.deliver([ready()]);
    until(&store, |s| status(s).phase == InterestPhase::Loading).await;
    client.deliver([Frame::Gap(v1::GapFrame {
        interest_id: INTEREST.into(),
        generation: GENERATION,
        ..Default::default()
    })]);
    let rebased = until(&store, |s| status(s).generation == GENERATION + 1).await;
    assert_eq!(status(&rebased).phase, InterestPhase::Subscribing);
    client.wait_sent(subscribed(GENERATION + 1)).await;
    store.close();
}

#[tokio::test(start_paused = true)]
async fn frames_read_before_the_stream_ended_are_reduced() {
    let (client, store) = live_store(&MemoryDeviceStorage::new()).await;
    client.deliver_and_end((1..=5).map(|n| delta(CUT + n, Some(mission(&format!("m-{n}"), n)))));
    let resumed = client.wait_sent(subscribed(GENERATION + 1)).await;
    assert_eq!(resumed.after_cursor, Some(CUT + 5));
    let snapshot = store.snapshot();
    assert!((1..=5).all(|n| snapshot.missions.contains_key(&format!("m-{n}"))));
    store.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drafts_written_while_frames_are_reduced_keep_the_last_call_of_each_thread() {
    const CALLS: usize = 200;
    let (client, store) = live_store(&MemoryDeviceStorage::new()).await;
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let store = store.clone();
            std::thread::spawn(move || {
                let thread = format!("thread-{writer}");
                let mut revision = 0;
                for call in 0..CALLS {
                    store.set_draft(&thread, &call.to_string());
                    let seen = store.snapshot();
                    assert_eq!(seen.drafts[&thread], call.to_string());
                    assert!(seen.revision >= revision);
                    revision = seen.revision;
                }
            })
        })
        .collect();
    for n in 1..=400 {
        client.deliver([delta(CUT + n, Some(mission(&format!("m-{n}"), n)))]);
        tokio::task::yield_now().await;
    }
    let joined = tokio::task::spawn_blocking(move || {
        writers.into_iter().all(|writer| writer.join().is_ok())
    });
    assert!(common::within(joined).await.unwrap());
    let last = (CALLS - 1).to_string();
    let done = until(&store, move |s| {
        status(s).applied_cursor == Some(CUT + 400) && s.drafts.values().all(|text| *text == last)
    })
    .await;
    assert_eq!(done.drafts.len(), 4);
    assert!((1..=400).all(|n| done.missions.contains_key(&format!("m-{n}"))));
    store.close();
}
