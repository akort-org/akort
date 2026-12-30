//! A queued message is a Send that keeps its fences and its request id through a lost reply.

use std::sync::Arc;

use parking_lot::Mutex;
use prost::Message;

use super::helpers::reference;
use super::scripted::ScriptedClient;
use crate::outbox::DeviceScope;
use crate::store::{AkortStore, PendingPreview};
use crate::{ClientError, v1};

#[derive(Default)]
struct Seen {
    sends: Vec<v1::SendRequest>,
    stages: Vec<v1::StageBatchRequest>,
}

fn completed(meta: Option<&v1::CommandMeta>) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta.unwrap().client_request_id.clone(),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result: reference("staged", "body-1", 1),
        ..Default::default()
    }
}

/// A store whose host loses the first send and then says that it never got it.
fn store() -> (AkortStore, Arc<Mutex<Seen>>) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let log = seen.clone();
    let client = ScriptedClient(move |method: &str, body: Vec<u8>| {
        let mut seen = log.lock();
        match method {
            "stage_batch" => {
                let request = v1::StageBatchRequest::decode(body.as_slice()).unwrap();
                let receipt = completed(request.meta.as_ref());
                seen.stages.push(request);
                Ok(receipt.encode_to_vec())
            }
            "send" => {
                let request = v1::SendRequest::decode(body.as_slice()).unwrap();
                let receipt = completed(request.meta.as_ref());
                seen.sends.push(request);
                if seen.sends.len() == 1 {
                    return Err(ClientError::Transport("reply lost".into()));
                }
                Ok(receipt.encode_to_vec())
            }
            "get_receipt" => {
                let query = v1::ReceiptQuery::decode(body.as_slice()).unwrap();
                let absent = v1::receipt_lookup::Lookup::Absent(v1::ReceiptAbsent {
                    client_request_id: query.client_request_id,
                });
                let lookup = v1::ReceiptLookup {
                    lookup: Some(absent),
                };
                Ok(lookup.encode_to_vec())
            }
            other => panic!("unexpected call of {other}"),
        }
    });
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    (AkortStore::new(Arc::new(client), scope), seen)
}

#[tokio::test]
async fn a_fenced_message_is_sent_again_unchanged_after_a_lost_reply() {
    let (store, seen) = store();
    let id = akort_proto::new_request_id();
    let queueing = store.queue_message_fenced("thread-1", "hello", Some(id.clone()), 7, 3);
    let snapshot = store.snapshot();
    let pending = &snapshot.pending[&id];
    assert_eq!(pending.method, "send");
    let preview = PendingPreview::Queue {
        thread_id: "thread-1".into(),
        text: "hello".into(),
    };
    assert_eq!(pending.preview, preview);

    assert_eq!(queueing.await.unwrap().client_request_id, id);
    assert!(store.snapshot().pending.is_empty());
    let seen = seen.lock();
    let [first, second] = &seen.sends[..] else {
        panic!("expected two sends, got {:?}", seen.sends);
    };
    assert_eq!(first, second);
    assert_eq!(first.delivery_mode(), v1::SendDeliveryMode::Queue);
    assert_eq!(first.message_ref, reference("staged", "body-1", 1));
    let meta = first.meta.as_ref().unwrap();
    assert_eq!((&meta.client_request_id, meta.expected_revision), (&id, 7));
    let target = meta.target.as_ref().unwrap();
    assert_eq!(target.owner_epoch, 3);
    assert_eq!(target.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(seen.stages.len(), 1);
    assert_eq!(seen.stages[0].chunk, b"hello");
}

#[tokio::test]
async fn a_plain_queued_message_has_a_new_id_and_no_fences() {
    let (store, seen) = store();
    store.queue_message("thread-1", "hello").await.unwrap();
    let seen = seen.lock();
    let meta = seen.sends[0].meta.as_ref().unwrap();
    assert!(!meta.client_request_id.is_empty());
    assert_eq!(meta.expected_revision, 0);
    assert_eq!(meta.target.as_ref().unwrap().owner_epoch, 0);
}

#[tokio::test]
async fn a_blank_request_id_is_refused_before_anything_leaves() {
    let (store, seen) = store();
    let refused = store.queue_message_fenced("thread-1", "hello", Some(" ".into()), 0, 0);
    assert!(matches!(
        refused.await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(store.snapshot().pending.is_empty());
    let seen = seen.lock();
    assert!(seen.sends.is_empty() && seen.stages.is_empty());
}
