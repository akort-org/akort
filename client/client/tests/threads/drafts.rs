//! A message is in the composer, unsent, or with the outbox: exactly one of them, wherever the process stops.

use std::sync::Arc;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use akort_client::{
    AkortStore, ClientError, Command, DraftContent, HeldMessage, Rpc, next_draft_seq, v1,
};

use crate::common::{DEVICE, HookedClient, scope, shadow, target, within};
use crate::storage::{Step, TestStorage, Write};

const REQUEST: &str = "0195f2c0-0000-7000-8000-0000000000ab";

#[derive(Debug, PartialEq, Eq)]
enum Place {
    Composer,
    Unsent,
    Outbox,
}

/// Where the message is on the device; panics unless that is one place.
fn place(storage: &TestStorage) -> Option<Place> {
    let state = storage.state();
    assert_eq!(
        state.handed_over.contains_key(REQUEST),
        state.intents.contains_key(REQUEST),
        "handed over exactly while the outbox has the request"
    );
    let mut places = Vec::new();
    places.extend(
        state
            .drafts
            .contains_key(THREAD_COORDINATOR)
            .then_some(Place::Composer),
    );
    places.extend(state.sending.contains_key(REQUEST).then_some(Place::Unsent));
    places.extend(state.intents.contains_key(REQUEST).then_some(Place::Outbox));
    assert!(places.len() <= 1, "{places:?}");
    places.pop()
}

/// The app on a host that answers every send with `phase`.
fn open(storage: &TestStorage, phase: v1::ReceiptPhase) -> AkortStore {
    let hooked = HookedClient::wrap(shadow().0, true);
    let log = storage.clone();
    hooked.hooks.send.set(move |request| {
        let id = request.meta.unwrap_or_default().client_request_id;
        log.log(Step::Dispatched(id.clone()));
        let receipt = receipt(id, phase);
        Box::pin(async move { Ok(receipt) })
    });
    AkortStore::with_storage(hooked, scope(), Arc::new(storage.clone()))
}

fn receipt(id: String, phase: v1::ReceiptPhase) -> v1::Receipt {
    v1::Receipt {
        client_request_id: id,
        phase: Some(phase as i32),
        revision: 1,
        ..Default::default()
    }
}

fn content() -> DraftContent {
    DraftContent {
        text: "Ship it".into(),
        edited_at_ms: 1,
        ..Default::default()
    }
}

fn message() -> HeldMessage {
    HeldMessage {
        request_id: REQUEST.into(),
        thread_id: THREAD_COORDINATOR.into(),
        content: content(),
    }
}

fn save(store: &AkortStore) {
    store
        .save_draft(THREAD_COORDINATOR, next_draft_seq(), Some(content()))
        .unwrap();
}

fn dispatch(store: &AkortStore) -> Rpc<v1::Receipt> {
    store.submit(Command::Send(v1::SendRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: REQUEST.into(),
            target: Some(v1::Target {
                thread_id: Some(THREAD_COORDINATOR.into()),
                ..target()
            }),
            expected_revision: 0,
            device_id: DEVICE.into(),
        }),
        ..Default::default()
    }))
}

fn sends(storage: &TestStorage) -> usize {
    let steps = storage.steps().into_iter();
    steps
        .filter(|step| matches!(step, Step::Dispatched(_)))
        .count()
}

#[tokio::test]
async fn a_held_save_brings_nothing_back_after_the_send_or_the_hand_over() {
    for is_handed_over in [false, true] {
        let storage = TestStorage::new();
        let store = open(&storage, v1::ReceiptPhase::Completed);
        save(&store);
        let (started, release) = storage.hold_next(Write::Draft);
        let saving = tokio::spawn(store.flush_drafts());
        within(started).await.unwrap();

        within(store.begin_send(message())).await.unwrap();
        let mut expected = Place::Unsent;
        let mut stopped = None;
        if is_handed_over {
            let (settling, hold) = storage.hold_next(Write::Cleanup);
            let sending = tokio::spawn(dispatch(&store));
            within(settling).await.unwrap();
            expected = Place::Outbox;
            stopped = Some((sending, hold));
        }
        release.send(()).unwrap();
        within(saving).await.unwrap().unwrap();
        assert_eq!(place(&storage), Some(expected));
        if let Some((sending, _hold)) = stopped {
            sending.abort();
        }
    }
}

#[tokio::test]
async fn a_save_just_before_the_send_leaves_no_draft() {
    let storage = TestStorage::new();
    let store = open(&storage, v1::ReceiptPhase::Completed);
    save(&store);
    within(store.flush_drafts()).await.unwrap();
    assert_eq!(place(&storage), Some(Place::Composer));
    within(store.begin_send(message())).await.unwrap();
    assert_eq!(place(&storage), Some(Place::Unsent));
    within(dispatch(&store)).await.unwrap();
    assert_eq!(place(&storage), None);
}

#[tokio::test]
async fn a_refused_begin_leaves_the_message_in_the_composer_and_works_again() {
    let storage = TestStorage::new();
    let store = open(&storage, v1::ReceiptPhase::Completed);
    save(&store);
    within(store.flush_drafts()).await.unwrap();
    storage.refuse_next(Write::BeginSend);
    let refused = within(store.begin_send(message())).await;
    assert!(matches!(refused, Err(ClientError::DeviceStorage(_))));
    assert_eq!(place(&storage), Some(Place::Composer));
    within(store.begin_send(message())).await.unwrap();
    assert_eq!(place(&storage), Some(Place::Unsent));
}

#[tokio::test]
async fn a_refused_outbox_write_goes_back_now_or_after_a_restart() {
    for is_end_refused in [false, true] {
        let storage = TestStorage::new();
        let store = open(&storage, v1::ReceiptPhase::Completed);
        within(store.begin_send(message())).await.unwrap();
        storage.refuse_next(Write::Intent);
        assert!(within(dispatch(&store)).await.is_err());
        assert_eq!(sends(&storage), 0);
        assert_eq!(place(&storage), Some(Place::Unsent));

        if is_end_refused {
            storage.refuse_next(Write::EndSend);
        }
        let ended = within(store.end_send(THREAD_COORDINATOR, REQUEST, Some(content()))).await;
        assert_eq!(ended.is_err(), is_end_refused);

        let restarted = open(&storage, v1::ReceiptPhase::Completed);
        within(restarted.restore_outbox()).await.unwrap();
        within(restarted.load_drafts()).await.unwrap();
        let loaded = restarted.take_loaded_drafts().unwrap();
        if is_end_refused {
            assert_eq!(loaded.sending, [message()]);
            assert!(loaded.drafts.is_empty());
        } else {
            assert!(loaded.sending.is_empty());
            assert_eq!(loaded.drafts[THREAD_COORDINATOR], content());
        }
    }
}

#[tokio::test]
async fn a_live_refusal_leaves_the_message_unsent_until_it_is_put_back_or_dismissed() {
    for draft in [Some(content()), None] {
        let storage = TestStorage::new();
        let store = open(&storage, v1::ReceiptPhase::Rejected);
        within(store.begin_send(message())).await.unwrap();
        within(dispatch(&store)).await.unwrap();
        assert_eq!(place(&storage), Some(Place::Unsent));
        let expected = draft.is_some().then_some(Place::Composer);
        within(store.end_send(THREAD_COORDINATOR, REQUEST, draft))
            .await
            .unwrap();
        assert_eq!(place(&storage), expected);
    }
}
