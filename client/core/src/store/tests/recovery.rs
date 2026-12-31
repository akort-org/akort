//! Retry finds its batch on any page of the host's list.

use std::sync::Arc;

use parking_lot::Mutex;
use prost::Message;

use super::scripted::ScriptedClient;
use crate::outbox::DeviceScope;
use crate::store::api::ResumedRecovery;
use crate::store::{AkortStore, RESUME_GROUP};
use crate::{ClientError, v1};

/// A retry that found its batch, but no lead to resume.
const NOTHING: ResumedRecovery = ResumedRecovery {
    groups: Vec::new(),
    refresh: Ok(()),
};

/// A host whose page `n` holds the batch `batch-n` and names page `n + 1`, up to `last`.
fn host(last: usize) -> (AkortStore, Arc<Mutex<Vec<String>>>) {
    host_with(last, usize::MAX)
}

/// The same host, but page `broken` answers with an error.
fn host_with(last: usize, broken: usize) -> (AkortStore, Arc<Mutex<Vec<String>>>) {
    host_of(last, broken, |_, _| Ok(Vec::new()))
}

/// The same host; `other` answers every call but the list of batches.
fn host_of(
    last: usize,
    broken: usize,
    other: impl Fn(&str, Vec<u8>) -> Result<Vec<u8>, ClientError> + Send + Sync + 'static,
) -> (AkortStore, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let tokens = asked.clone();
    let client = ScriptedClient(move |method: &str, request: Vec<u8>| {
        if method != "list_recovery_batches" {
            return other(method, request);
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
    assert_eq!(store.retry_unresolved("batch-2").await, Ok(NOTHING));
    assert_eq!(*asked.lock(), ["", "1", "2"]);
}

#[tokio::test]
async fn retry_reads_no_page_after_the_one_with_its_batch() {
    let (store, asked) = host_with(3, 2);
    assert_eq!(store.retry_unresolved("batch-1").await, Ok(NOTHING));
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

/// A host with leads for two full groups and one more; page 1 of its batches is broken, group `refused` too.
fn host_with_leads(refused: usize) -> (AkortStore, Arc<Mutex<Vec<usize>>>) {
    let groups = Arc::new(Mutex::new(Vec::new()));
    let seen = groups.clone();
    let (store, _) = host_of(1, 1, move |method, request| match method {
        "list_recovery_leads" => {
            let lead = |n| v1::RecoveryLeadEntry {
                recovery_id: "batch-0".into(),
                lead_id: format!("lead-{n}"),
                unresolved: true,
                last_outcome: None,
            };
            let page = v1::ListRecoveryLeadsResponse {
                leads: (0..=2 * RESUME_GROUP).map(lead).collect(),
                page_info: None,
            };
            Ok(page.encode_to_vec())
        }
        "resume_all" => {
            let request = v1::ResumeAllRequest::decode(request.as_slice()).unwrap();
            let mut seen = seen.lock();
            seen.push(request.lead_ids.len());
            if seen.len() == refused {
                return Err(ClientError::Conflict("busy".into()));
            }
            let outcome = |lead_id| v1::RecoveryLeadOutcome {
                lead_id,
                ..Default::default()
            };
            let response = v1::ResumeAllResponse {
                recovery_id: request.recovery_id,
                outcomes: request.lead_ids.into_iter().map(outcome).collect(),
                ..Default::default()
            };
            Ok(response.encode_to_vec())
        }
        _ => Ok(Vec::new()),
    });
    (store, groups)
}

#[tokio::test]
async fn a_failed_refresh_neither_stops_the_groups_nor_hides_their_result() {
    let (store, groups) = host_with_leads(usize::MAX);
    let resumed = store.retry_unresolved("batch-0").await.unwrap();
    assert_eq!(*groups.lock(), [RESUME_GROUP, RESUME_GROUP, 1]);
    assert_eq!(resumed.groups.len(), 3);
    assert!(
        matches!(resumed.refresh, Err(ClientError::InvalidPageCut(_))),
        "{:?}",
        resumed.refresh
    );
    let outcomes = store.snapshot().recovery_outcomes.len();
    assert_eq!(outcomes, 2 * RESUME_GROUP + 1);

    let single = store.resume_all("batch-0", vec!["lead-0".into()]).await;
    assert_eq!(single.unwrap().outcomes.len(), 1);
}

#[tokio::test]
async fn a_refused_group_is_the_error_and_earlier_groups_stay() {
    let (store, groups) = host_with_leads(2);
    let resumed = store.retry_unresolved("batch-0").await;
    assert_eq!(resumed, Err(ClientError::Conflict("busy".into())));
    assert_eq!(groups.lock().len(), 2);
    assert_eq!(store.snapshot().recovery_outcomes.len(), RESUME_GROUP);
}
