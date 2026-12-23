//! A sent command is visible at once, durable before it leaves, and gone if it could not be recorded.

use std::sync::Arc;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use akort_client::{AkortStore, ClientError, Command, PendingPhase, Rpc, v1};
use tokio::sync::Notify;

use crate::common::{DEVICE, HookedClient, scope, shadow, target, within};
use crate::storage::{Step, TestStorage, Write};

const REQUEST: &str = "0195f2c0-0000-7000-8000-0000000000aa";

fn send_command() -> Command {
    Command::Send(v1::SendRequest {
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
    })
}

/// A store whose host answers every send at once and logs it next to the storage writes.
fn store_on(storage: &TestStorage) -> (Arc<HookedClient>, AkortStore) {
    let hooked = HookedClient::wrap(shadow().0, true);
    let log = storage.clone();
    hooked.hooks.send.set(move |request| {
        let meta = request.meta.unwrap_or_default();
        log.log(Step::Dispatched(meta.client_request_id.clone()));
        let receipt = v1::Receipt {
            client_request_id: meta.client_request_id,
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: 1,
            ..Default::default()
        };
        Box::pin(async move { Ok(receipt) })
    });
    let store = AkortStore::with_storage(hooked.clone(), scope(), Arc::new(storage.clone()));
    (hooked, store)
}

fn phase(store: &AkortStore) -> Option<PendingPhase> {
    let snapshot = store.snapshot();
    snapshot.pending.get(REQUEST).map(|pending| pending.phase)
}

#[tokio::test]
async fn a_send_shows_before_it_is_recorded_and_leaves_only_after() {
    let storage = TestStorage::new();
    let (_client, store) = store_on(&storage);
    let (started, release) = storage.hold_next(Write::Intent);

    let sending = store.submit(send_command());
    assert_eq!(phase(&store), Some(PendingPhase::Sending), "not yet polled");

    let sending = tokio::spawn(sending);
    within(started).await.unwrap();
    assert_eq!(phase(&store), Some(PendingPhase::Sending));
    assert!(store.reconcile_pending().await.unwrap().is_empty());
    assert_eq!(storage.steps(), [], "nothing left the device");

    release.send(()).unwrap();
    within(sending).await.unwrap().unwrap();
    assert_eq!(
        storage.steps(),
        [
            Step::Recorded(REQUEST.into()),
            Step::Dispatched(REQUEST.into()),
            Step::Cleaned(REQUEST.into()),
        ]
    );
    assert_eq!(phase(&store), None);
}

#[tokio::test]
async fn a_send_that_cannot_be_recorded_is_never_dispatched() {
    let storage = TestStorage::new();
    let (_client, store) = store_on(&storage);
    storage.refuse_next(Write::Intent);
    let result = within(store.submit(send_command())).await;
    assert!(matches!(result, Err(ClientError::DeviceStorage(_))));
    assert_eq!(phase(&store), None);
    assert!(store.reconcile_pending().await.unwrap().is_empty());
    assert_eq!(storage.steps(), [Step::Refused(Write::Intent)]);

    within(store.submit(send_command())).await.unwrap();
    assert!(storage.steps().contains(&Step::Dispatched(REQUEST.into())));
}

#[tokio::test]
async fn a_retry_that_cannot_be_recorded_leaves_the_first_attempt_open() {
    let storage = TestStorage::new();
    let (hooked, store) = store_on(&storage);
    hooked.hooks.send.set(|_| {
        Box::pin(async { Err(ClientError::Transport("reply lost".into())) }) as Rpc<v1::Receipt>
    });
    let first = within(store.submit(send_command())).await;
    assert!(matches!(first, Err(ClientError::Transport(_))));
    assert_eq!(phase(&store), Some(PendingPhase::Unknown));

    storage.refuse_next(Write::Intent);
    let retry = within(store.submit(send_command())).await;
    assert!(matches!(retry, Err(ClientError::DeviceStorage(_))));
    assert_eq!(
        phase(&store),
        Some(PendingPhase::Unknown),
        "still to be reconciled"
    );
    assert!(storage.state().intents.contains_key(REQUEST));
}

#[tokio::test]
async fn a_crash_before_the_record_sends_nothing_then_or_later() {
    let storage = TestStorage::new();
    let (_client, store) = store_on(&storage);
    drop(store.submit(send_command()));
    assert_eq!(phase(&store), None, "a call nobody awaits is taken back");

    let (started, _release) = storage.hold_next(Write::Intent);
    let sending = tokio::spawn(store.submit(send_command()));
    within(started).await.unwrap();
    sending.abort();
    assert!(within(sending).await.unwrap_err().is_cancelled());
    assert_eq!(phase(&store), None);

    let (_client, restarted) = store_on(&storage);
    assert!(within(restarted.restore_outbox()).await.unwrap().is_empty());
    assert_eq!(storage.steps(), []);
}

#[tokio::test]
async fn a_queued_message_shows_its_text_while_the_body_uploads() {
    let storage = TestStorage::new();
    let (hooked, store) = store_on(&storage);
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    hooked.hooks.stage_batch.set(move |_| {
        let gate = gate.clone();
        Box::pin(async move {
            gate.notified().await;
            Err(ClientError::InvalidArgument("body refused".into()))
        })
    });
    let queueing = store.queue_message(THREAD_COORDINATOR, "Run it again");
    let shown = store.snapshot().queue_view(THREAD_COORDINATOR);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].text.as_deref(), Some("Run it again"));
    assert!(shown[0].tentative);

    release.notify_one();
    assert!(within(queueing).await.is_err());
    assert!(store.snapshot().pending.is_empty());
    let steps = storage.steps();
    let recorded = steps.iter().filter(|s| matches!(s, Step::Recorded(_)));
    assert_eq!(recorded.count(), 1, "the upload, never the message");
}
