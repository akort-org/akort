//! A repeated request id is one message, whatever became of the first attempt.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use prost::Message;

use super::helpers::reference;
use super::scripted::ScriptedClient;
use crate::client::Rpc;
use crate::outbox::{DeviceScope, DeviceStorage, LocalBatch, LocalState, MemoryDeviceStorage};
use crate::store::AkortStore;
use crate::{ClientError, v1};

type Queued = Result<v1::Receipt, ClientError>;

#[derive(Default)]
enum Lookups {
    #[default]
    Served,
    Empty,
    /// The link goes down with the first send, so its outcome stays unknown.
    DownAfterSend,
    /// Every absence names another request.
    Misnamed,
}

/// A host that keeps receipts and refuses an id that returns with another command.
#[derive(Default)]
struct Host {
    stages: usize,
    sends: Vec<v1::SendRequest>,
    receipts: BTreeMap<String, (v1::SendRequest, v1::Receipt)>,
    lookups: Lookups,
    /// The next sends never arrive.
    lost_requests: usize,
    /// The next sends arrive, but their replies do not.
    lost_replies: usize,
}

impl Host {
    fn answer(&mut self, method: &str, body: &[u8]) -> Result<Vec<u8>, ClientError> {
        match method {
            "stage_batch" => {
                let request = v1::StageBatchRequest::decode(body).unwrap();
                self.stages += 1;
                let staged = reference("staged", &format!("body-{}", self.stages), 1);
                Ok(receipt(request.meta.as_ref(), staged).encode_to_vec())
            }
            "send" => self.send(v1::SendRequest::decode(body).unwrap()),
            "get_receipt" => self.look_up(&v1::ReceiptQuery::decode(body).unwrap()),
            other => panic!("unexpected call of {other}"),
        }
    }

    fn send(&mut self, request: v1::SendRequest) -> Result<Vec<u8>, ClientError> {
        self.sends.push(request.clone());
        if self.lost_requests > 0 {
            self.lost_requests -= 1;
            return Err(ClientError::Transport("request lost".into()));
        }
        let id = request.meta.as_ref().unwrap().client_request_id.clone();
        let (first, kept) = self.receipts.entry(id).or_insert_with(|| {
            let kept = receipt(request.meta.as_ref(), None);
            (request.clone(), kept)
        });
        let mut answer = kept.clone();
        if *first != request {
            answer.phase = Some(v1::ReceiptPhase::Rejected as i32);
        }
        if self.lost_replies > 0 {
            self.lost_replies -= 1;
            return Err(ClientError::Transport("reply lost".into()));
        }
        Ok(answer.encode_to_vec())
    }

    fn look_up(&self, query: &v1::ReceiptQuery) -> Result<Vec<u8>, ClientError> {
        use v1::receipt_lookup::Lookup;
        let lookup = match self.lookups {
            Lookups::DownAfterSend if !self.sends.is_empty() => {
                return Err(ClientError::Transport("link down".into()));
            }
            Lookups::Empty => None,
            Lookups::Misnamed => Some(Lookup::Absent(v1::ReceiptAbsent {
                client_request_id: "another-request".into(),
            })),
            Lookups::Served | Lookups::DownAfterSend => {
                Some(match self.receipts.get(&query.client_request_id) {
                    Some((_, receipt)) => Lookup::Receipt(receipt.clone()),
                    None => Lookup::Absent(v1::ReceiptAbsent {
                        client_request_id: query.client_request_id.clone(),
                    }),
                })
            }
        };
        Ok(v1::ReceiptLookup { lookup }.encode_to_vec())
    }
}

fn receipt(meta: Option<&v1::CommandMeta>, result: Option<v1::Ref>) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta.unwrap().client_request_id.clone(),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result,
        ..Default::default()
    }
}

/// Yields on every call, so that two attempts really overlap, and keeps every write.
#[derive(Clone, Default)]
struct YieldingStorage(MemoryDeviceStorage, Arc<Mutex<Vec<LocalBatch>>>);

impl DeviceStorage for YieldingStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        let loaded = self.0.load(scope);
        Box::pin(async move {
            tokio::task::yield_now().await;
            loaded.await
        })
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        let storage = self.0.clone();
        self.1.lock().push(batch.clone());
        Box::pin(async move {
            tokio::task::yield_now().await;
            storage.commit(batch).await
        })
    }
}

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    }
}

/// A store as the app opens it; another one on the same storage is the app after a restart.
fn open(host: &Arc<Mutex<Host>>, storage: &YieldingStorage) -> AkortStore {
    let host = host.clone();
    let client =
        ScriptedClient(move |method: &str, body: Vec<u8>| host.lock().answer(method, &body));
    AkortStore::with_storage(Arc::new(client), scope(), Arc::new(storage.clone()))
}

async fn queue(store: &AkortStore, id: &str) -> Queued {
    let id = Some(id.to_owned());
    store
        .queue_message_fenced("thread-1", "hello", id, 0, 3)
        .await
}

fn assert_taken_once(host: &Mutex<Host>, answer: Queued) {
    let answer = answer.unwrap();
    assert_eq!(answer.phase, Some(v1::ReceiptPhase::Completed as i32));
    let host = host.lock();
    assert_eq!(host.receipts.len(), 1);
    assert_eq!(host.stages, 1, "the body is staged once");
}

#[tokio::test]
async fn a_delivered_message_is_answered_by_its_receipt() {
    let (host, storage) = Default::default();
    let id = akort_proto::new_request_id();
    let store = open(&host, &storage);
    queue(&store, &id).await.unwrap();
    assert_taken_once(&host, queue(&store, &id).await);
    assert_taken_once(&host, queue(&open(&host, &storage), &id).await);
    assert_eq!(host.lock().sends.len(), 1);
}

#[tokio::test]
async fn a_lost_reply_is_answered_by_the_receipt_after_a_restart() {
    let (host, storage): (Arc<Mutex<Host>>, YieldingStorage) = Default::default();
    host.lock().lost_replies = 1;
    host.lock().lookups = Lookups::DownAfterSend;
    let id = akort_proto::new_request_id();
    let first = queue(&open(&host, &storage), &id).await;
    assert!(matches!(first, Err(ClientError::Transport(_))));

    host.lock().lookups = Lookups::Served;
    assert_taken_once(&host, queue(&open(&host, &storage), &id).await);
    assert_eq!(host.lock().sends.len(), 1);
    assert!(storage.0.state(&scope()).intents.is_empty());
}

#[tokio::test]
async fn a_lost_request_is_repeated_with_the_body_that_was_staged_first() {
    let (host, storage): (Arc<Mutex<Host>>, YieldingStorage) = Default::default();
    host.lock().lost_requests = 1;
    host.lock().lookups = Lookups::DownAfterSend;
    let id = akort_proto::new_request_id();
    let first = queue(&open(&host, &storage), &id).await;
    assert!(matches!(first, Err(ClientError::Transport(_))));

    host.lock().lookups = Lookups::Served;
    assert_taken_once(&host, queue(&open(&host, &storage), &id).await);
    let host = host.lock();
    assert_eq!(host.sends.len(), 2);
    assert_eq!(host.sends[0], host.sends[1]);
}

#[tokio::test]
async fn an_empty_lookup_is_no_leave_to_send() {
    let (host, storage): (Arc<Mutex<Host>>, YieldingStorage) = Default::default();
    host.lock().lookups = Lookups::Empty;
    let store = open(&host, &storage);
    let refused = queue(&store, &akort_proto::new_request_id()).await;
    assert!(matches!(refused, Err(ClientError::IncompatibleProtocol(_))));
    let host = host.lock();
    assert!(host.sends.is_empty() && host.stages == 0);
    assert!(store.snapshot().pending.is_empty());
}

#[tokio::test]
async fn two_attempts_at_once_are_one_message() {
    let (host, storage) = Default::default();
    let store = open(&host, &storage);
    let id = akort_proto::new_request_id();
    let (one, two) = tokio::join!(queue(&store, &id), queue(&store, &id));
    assert_taken_once(&host, one);
    assert_taken_once(&host, two);
    assert_eq!(host.lock().sends.len(), 1);
}

#[tokio::test]
async fn an_unresolved_request_does_not_hold_up_the_others() {
    let (host, storage): (Arc<Mutex<Host>>, YieldingStorage) = Default::default();
    let mut batch = LocalBatch::new(scope());
    let mut ids = [(); 2].map(|()| akort_proto::new_request_id());
    ids.sort();
    for (id, mode) in ids.iter().zip([None, Some(v1::SendDeliveryMode::Queue)]) {
        let command = crate::Command::Send(v1::SendRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: id.clone(),
                ..Default::default()
            }),
            delivery_mode: mode.map(|mode| mode as i32),
            ..Default::default()
        });
        batch.put_intents.push(crate::PendingIntent {
            client_request_id: id.clone(),
            method: command.method().to_owned(),
            payload: command.encode(),
        });
    }
    storage.commit(batch).await.unwrap();

    let restored = open(&host, &storage).restore_outbox().await;
    assert!(matches!(restored, Err(ClientError::Transport(_))));
    let kept = storage.0.state(&scope()).intents;
    assert_eq!(kept.keys().collect::<Vec<_>>(), [&ids[0]]);
    assert!(host.lock().receipts.contains_key(&ids[1]));
}

/// Every way in which a second message under a used id can differ from the first.
async fn assert_another_message_is_refused(host: &Mutex<Host>, store: &AkortStore, id: &str) {
    let sends = host.lock().sends.len();
    for (thread, text, revision, epoch) in [
        ("thread-1", "good bye", 0, 3),
        ("thread-2", "hello", 0, 3),
        ("thread-1", "hello", 1, 3),
        ("thread-1", "hello", 0, 4),
    ] {
        let id = Some(id.to_owned());
        let answer = store.queue_message_fenced(thread, text, id, revision, epoch);
        let answer = answer.await.unwrap();
        assert_eq!(answer.phase, Some(v1::ReceiptPhase::Rejected as i32));
        let code = answer.issue.unwrap().code;
        assert_eq!(code, Some(v1::IssueCode::IdempotencyConflict as i32));
    }
    let host = host.lock();
    assert_eq!((host.sends.len(), host.stages), (sends, 1));
}

#[tokio::test]
async fn a_settled_id_refuses_another_message_and_still_answers_its_own() {
    let (host, storage) = Default::default();
    let id = akort_proto::new_request_id();
    let store = open(&host, &storage);
    queue(&store, &id).await.unwrap();
    for store in [store, open(&host, &storage)] {
        assert_another_message_is_refused(&host, &store, &id).await;
        assert_taken_once(&host, queue(&store, &id).await);
    }
}

#[tokio::test]
async fn an_unresolved_id_refuses_another_message_and_keeps_its_own() {
    let (host, storage): (Arc<Mutex<Host>>, YieldingStorage) = Default::default();
    host.lock().lost_requests = 1;
    host.lock().lookups = Lookups::DownAfterSend;
    let id = akort_proto::new_request_id();
    let store = open(&host, &storage);
    queue(&store, &id).await.unwrap_err();
    for store in [store, open(&host, &storage)] {
        assert_another_message_is_refused(&host, &store, &id).await;
    }
    host.lock().lookups = Lookups::Served;
    assert_taken_once(&host, queue(&open(&host, &storage), &id).await);
}

#[tokio::test]
async fn a_receipt_without_a_known_first_use_is_no_answer() {
    let (host, storage) = Default::default();
    let id = akort_proto::new_request_id();
    queue(&open(&host, &storage), &id).await.unwrap();
    let reinstalled = YieldingStorage::default();
    let answer = queue(&open(&host, &reinstalled), &id).await.unwrap();
    assert_eq!(answer.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(host.lock().sends.len(), 1);
}

#[tokio::test]
async fn the_receipt_is_stored_in_the_write_that_removes_the_intent() {
    let (host, storage): (Arc<Mutex<Host>>, YieldingStorage) = Default::default();
    let id = akort_proto::new_request_id();
    queue(&open(&host, &storage), &id).await.unwrap();
    let commits = storage.1.lock();
    let removals: Vec<_> = commits
        .iter()
        .filter(|batch| batch.remove_intents.contains(&id))
        .collect();
    assert_eq!(removals.len(), 1);
    assert_eq!(removals[0].settled.len(), 1);
    assert_eq!(removals[0].settled[0].client_request_id, id);
}

#[tokio::test]
async fn an_absence_of_another_request_never_permits_a_resend() {
    let (host, storage): (Arc<Mutex<Host>>, YieldingStorage) = Default::default();
    host.lock().lost_replies = 1;
    host.lock().lookups = Lookups::DownAfterSend;
    let id = akort_proto::new_request_id();
    let first = queue(&open(&host, &storage), &id).await;
    assert!(matches!(first, Err(ClientError::Transport(_))));
    assert_eq!(host.lock().sends.len(), 1, "the host took it");

    host.lock().lookups = Lookups::Misnamed;
    let again = queue(&open(&host, &storage), &id).await;
    assert!(matches!(again, Err(ClientError::Transport(_))));
    assert_eq!(host.lock().sends.len(), 1);

    host.lock().lookups = Lookups::Served;
    assert_taken_once(&host, queue(&open(&host, &storage), &id).await);
    assert_eq!(host.lock().sends.len(), 1);
}
