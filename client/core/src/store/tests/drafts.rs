//! A message whose request was answered but not settled before a stop is neither sent twice nor lost.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use prost::Message;

use super::scripted::ScriptedClient;
use crate::client::Rpc;
use crate::outbox::{
    DeviceScope, DeviceStorage, DraftContent, HeldMessage, LocalBatch, LocalState,
    MemoryDeviceStorage,
};
use crate::store::AkortStore;
use crate::{ClientError, Command, v1};

const REQUEST: &str = "0195f2c0-0000-7000-8000-0000000000ac";

/// Refuses to settle requests while told to, like a disk that fills up after the send.
#[derive(Clone, Default)]
struct UnsettledStorage(MemoryDeviceStorage, Arc<AtomicBool>);

impl DeviceStorage for UnsettledStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.0.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        if !batch.remove_intents.is_empty() && self.1.load(Ordering::Relaxed) {
            return Box::pin(async { Err(ClientError::DeviceStorage("disk full".into())) });
        }
        self.0.commit(batch)
    }
}

/// The app on a host that answers the request with `phase`, live and when asked again.
fn open(
    storage: &UnsettledStorage,
    sends: &Arc<AtomicUsize>,
    phase: v1::ReceiptPhase,
) -> AkortStore {
    let sends = sends.clone();
    let client = ScriptedClient(move |method: &str, _body: Vec<u8>| {
        let receipt = v1::Receipt {
            client_request_id: REQUEST.into(),
            phase: Some(phase as i32),
            ..Default::default()
        };
        match method {
            "send" => {
                sends.fetch_add(1, Ordering::Relaxed);
                Ok(receipt.encode_to_vec())
            }
            "get_receipt" => {
                let lookup = Some(v1::receipt_lookup::Lookup::Receipt(receipt));
                Ok(v1::ReceiptLookup { lookup }.encode_to_vec())
            }
            other => panic!("unexpected call of {other}"),
        }
    });
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    AkortStore::with_storage(Arc::new(client), scope, Arc::new(storage.clone()))
}

#[tokio::test]
async fn a_stop_between_the_answer_and_settling_asks_again_and_sends_once() {
    use v1::ReceiptPhase::{Completed, Rejected};
    for (phase, is_unsent) in [(Completed, false), (Rejected, true)] {
        let storage = UnsettledStorage::default();
        let sends = Arc::default();
        let store = open(&storage, &sends, phase);
        let message = HeldMessage {
            request_id: REQUEST.into(),
            thread_id: "thread-1".into(),
            content: DraftContent {
                text: "Ship it".into(),
                ..Default::default()
            },
        };
        store.begin_send(message.clone()).await.unwrap();
        storage.1.store(true, Ordering::Relaxed);
        let command = Command::Send(v1::SendRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: REQUEST.into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        let unsettled = store.submit(command).await;
        assert!(matches!(unsettled, Err(ClientError::DeviceStorage(_))));
        let state = storage.0.state(store.scope());
        assert!(state.intents.contains_key(REQUEST) && state.sending.is_empty());
        assert_eq!(state.handed_over[REQUEST], message);

        storage.1.store(false, Ordering::Relaxed);
        let restarted = open(&storage, &sends, phase);
        restarted.restore_outbox().await.unwrap();
        restarted.load_drafts().await.unwrap();
        let loaded = restarted.take_loaded_drafts().unwrap();
        assert!(loaded.handed_over.is_empty() && loaded.drafts.is_empty());
        assert_eq!(loaded.sending, vec![message; usize::from(is_unsent)]);
        assert_eq!(sends.load(Ordering::Relaxed), 1);
    }
}
