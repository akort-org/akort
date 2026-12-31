use super::*;
use crate::client::Rpc;
use crate::client::idle::IdleClient;
use crate::outbox::{DeviceScope, DeviceStorage, HeldMessage, LocalState, MemoryDeviceStorage};
use crate::store::{AkortStore, next_draft_seq};

const THREAD: &str = "thread-1";

/// Refuses as many writes as told, and keeps the time of every attempt.
#[derive(Clone, Default)]
struct FailingStorage {
    memory: MemoryDeviceStorage,
    failures: Arc<Mutex<u32>>,
    attempts: Arc<Mutex<Vec<tokio::time::Instant>>>,
}

impl DeviceStorage for FailingStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        self.memory.load(scope)
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        self.attempts.lock().push(tokio::time::Instant::now());
        let mut failures = self.failures.lock();
        if *failures > 0 {
            *failures -= 1;
            return Box::pin(async { Err(ClientError::DeviceStorage("disk full".into())) });
        }
        self.memory.commit(batch)
    }
}

fn open(storage: &FailingStorage) -> AkortStore {
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    AkortStore::with_storage(Arc::new(IdleClient), scope, Arc::new(storage.clone()))
}

fn draft(text: &str) -> Option<DraftContent> {
    Some(DraftContent {
        text: text.into(),
        edited_at_ms: 1,
        ..Default::default()
    })
}

fn stored(storage: &FailingStorage, store: &AkortStore) -> Option<String> {
    let state = storage.memory.state(store.scope());
    state.drafts.get(THREAD).map(|draft| draft.text.clone())
}

fn save(store: &AkortStore, text: &str) {
    store
        .save_draft(THREAD, next_draft_seq(), draft(text))
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refused_save_is_retried_slower_with_the_newest_content_and_told_after_three() {
    let storage = FailingStorage::default();
    *storage.failures.lock() = 3;
    let store = open(&storage);
    store.inner.ensure_draft_flusher();
    let mut not_saved = store.drafts_not_saved();
    let start = tokio::time::Instant::now();
    save(&store, "first");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(not_saved.borrow().is_none(), "one failure is no news");
    save(&store, "newest");

    let limit = Duration::from_secs(60);
    let told = not_saved.wait_for(Option::is_some);
    let reason = tokio::time::timeout(limit, told).await.unwrap().unwrap();
    assert!(reason.as_deref().unwrap().contains("disk full"));
    drop(reason);
    let saved = not_saved.wait_for(Option::is_none);
    drop(tokio::time::timeout(limit, saved).await.unwrap().unwrap());

    assert_eq!(stored(&storage, &store).as_deref(), Some("newest"));
    let attempts = storage.attempts.lock();
    let seconds: Vec<u64> = attempts.iter().map(|at| (*at - start).as_secs()).collect();
    assert_eq!(seconds, [1, 3, 7, 15]);
}

#[tokio::test(start_paused = true)]
async fn no_save_starts_while_the_message_leaves_and_an_older_one_is_dropped() {
    let storage = FailingStorage::default();
    let store = open(&storage);
    save(&store, "sent");
    let begin = store.begin_send(HeldMessage {
        request_id: "r".into(),
        thread_id: THREAD.into(),
        content: draft("sent").unwrap(),
    });
    store.flush_drafts().await.unwrap();
    assert_eq!(storage.memory.commit_count(), 0, "held back");

    save(&store, "typed meanwhile");
    begin.await.unwrap();
    assert_eq!(stored(&storage, &store), None);
    store.flush_drafts().await.unwrap();
    assert_eq!(stored(&storage, &store).as_deref(), Some("typed meanwhile"));
    let state = storage.memory.state(store.scope());
    assert!(state.sending.contains_key("r"));
}

#[tokio::test(start_paused = true)]
async fn a_refused_or_abandoned_send_lets_the_draft_be_saved() {
    let storage = FailingStorage::default();
    let store = open(&storage);
    let message = HeldMessage {
        request_id: "r".into(),
        thread_id: THREAD.into(),
        content: draft("kept").unwrap(),
    };
    save(&store, "kept");
    drop(store.begin_send(message.clone()));
    *storage.failures.lock() = 1;
    assert!(store.begin_send(message).await.is_err());
    store.flush_drafts().await.unwrap();
    assert_eq!(stored(&storage, &store).as_deref(), Some("kept"));
    assert!(storage.memory.state(store.scope()).sending.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_draft_that_is_too_long_is_refused_and_keeps_the_last_good_one() {
    let storage = FailingStorage::default();
    let store = open(&storage);
    save(&store, "short");
    let long = "x".repeat(crate::outbox::MAX_DRAFT_BYTES + 1);
    let refused = store.save_draft(THREAD, next_draft_seq(), draft(&long));
    assert!(matches!(refused, Err(ClientError::InvalidArgument(_))));
    store.flush_drafts().await.unwrap();
    assert_eq!(stored(&storage, &store).as_deref(), Some("short"));

    store
        .save_draft(THREAD, next_draft_seq(), draft(""))
        .unwrap();
    store.flush_drafts().await.unwrap();
    assert_eq!(stored(&storage, &store), None, "an empty draft is removed");
}

#[tokio::test(start_paused = true)]
async fn loaded_drafts_are_handed_out_once_with_the_oldest_message_first() {
    let storage = FailingStorage::default();
    let store = open(&storage);
    for id in ["r-2", "r-1"] {
        let message = HeldMessage {
            request_id: id.into(),
            thread_id: THREAD.into(),
            content: draft(id).unwrap(),
        };
        store.begin_send(message).await.unwrap();
    }
    save(&store, "typed");
    store.flush_drafts().await.unwrap();

    let restarted = open(&storage);
    assert_eq!(restarted.take_loaded_drafts(), None);
    restarted.load_drafts().await.unwrap();
    let loaded = restarted.take_loaded_drafts().unwrap();
    assert_eq!(loaded.drafts[THREAD].text, "typed");
    let sending: Vec<_> = loaded.sending.iter().map(|m| &*m.request_id).collect();
    assert_eq!(sending, ["r-1", "r-2"]);
    assert!(loaded.handed_over.is_empty());
    assert_eq!(restarted.take_loaded_drafts(), None);
}
