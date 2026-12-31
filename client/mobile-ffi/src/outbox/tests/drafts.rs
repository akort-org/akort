use akort_client::DraftOp;

use super::*;

#[test]
fn a_write_with_drafts_is_refused_as_a_whole() {
    let storage = MobileDeviceStorage::in_memory();
    let scope = test_scope();
    let mut batch = LocalBatch::new(scope.clone());
    batch.put_cursors.push(AppliedCursor {
        interest_id: "env".to_owned(),
        stream_epoch: "epoch".to_owned(),
        cursor: 1,
    });
    batch.draft_ops.push(DraftOp::Save {
        thread_id: "thread-1".to_owned(),
        seq: 1,
        content: None,
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let refused = runtime.block_on(storage.commit(batch));
    assert!(matches!(refused, Err(ClientError::DeviceStorage(_))));
    let state = runtime.block_on(storage.load(scope)).unwrap();
    assert_eq!(state, LocalState::default());
}
