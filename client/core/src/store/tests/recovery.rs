//! Retry finds its batch on any page of the host's list.

use std::sync::Arc;

use parking_lot::Mutex;
use prost::Message;

use super::scripted::ScriptedClient;
use crate::outbox::DeviceScope;
use crate::store::AkortStore;
use crate::{ClientError, v1};

/// A host whose page `n` holds the batch `batch-n` and names page `n + 1`, up to `last`.
fn host(last: usize) -> (AkortStore, Arc<Mutex<Vec<String>>>) {
    host_with(last, usize::MAX)
}

/// The same host, but page `broken` answers with an error.
fn host_with(last: usize, broken: usize) -> (AkortStore, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let tokens = asked.clone();
    let client = ScriptedClient(move |method: &str, request: Vec<u8>| {
        if method != "list_recovery_batches" {
            return Ok(Vec::new());
        }
        let request = v1::ListRecoveryBatchesRequest::decode(request.as_slice()).unwrap();
        let token = request.window.unwrap().page.unwrap().page_token;
        let at = token.parse().unwrap_or(0);
        tokens.lock().push(token);
        if at == broken {
            return Err(ClientError::InvalidPageCut("expired".into()));
        }
        let page = v1::ListRecoveryBatchesResponse {
            rows: vec![v1::RecoveryBatch {
                recovery_id: format!("batch-{at}"),
                ..Default::default()
            }],
            page: Some(v1::PageInfo {
                next_page_token: (at + 1).to_string(),
                has_more: at < last,
                ..Default::default()
            }),
            at: None,
        };
        Ok(page.encode_to_vec())
    });
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    (AkortStore::new(Arc::new(client), scope), asked)
}

#[tokio::test]
async fn retry_finds_a_batch_on_the_last_page() {
    let (store, asked) = host(2);
    assert_eq!(store.retry_unresolved("batch-2").await, Ok(Vec::new()));
    assert_eq!(*asked.lock(), ["", "1", "2"]);
}

#[tokio::test]
async fn retry_reads_no_page_after_the_one_with_its_batch() {
    let (store, asked) = host_with(3, 2);
    assert_eq!(store.retry_unresolved("batch-1").await, Ok(Vec::new()));
    assert_eq!(*asked.lock(), ["", "1"]);
}

#[tokio::test]
async fn a_batch_is_missing_only_after_the_last_page() {
    let (store, asked) = host(2);
    let missing = store.retry_unresolved("batch-9").await;
    assert!(
        matches!(missing, Err(ClientError::NotFound(_))),
        "{missing:?}"
    );
    assert_eq!(asked.lock().len(), 3);

    let (store, _) = host(usize::MAX);
    let endless = store.retry_unresolved("batch-none").await;
    assert!(
        matches!(endless, Err(ClientError::InvalidPageCut(_))),
        "{endless:?}"
    );
}

#[tokio::test]
async fn a_refresh_reads_every_page() {
    let (store, _) = host(2);
    store.refresh_recovery().await.unwrap();
    assert_eq!(store.snapshot().recovery_batches.len(), 3);
}
