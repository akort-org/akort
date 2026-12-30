//! Only a readable receipt settles a draft.

use super::*;

#[test]
fn a_malformed_receipt_settles_nothing_and_a_later_valid_one_does() {
    let storage = MobileDeviceStorage::in_memory();
    let scope = test_scope();
    let id = recorded_draft(&storage, &scope);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let settle = |phase| {
        let mut batch = LocalBatch::new(scope.clone());
        batch.remove_intents.push(id.clone());
        batch.settled.push(v1::Receipt {
            client_request_id: id.clone(),
            phase,
            ..Default::default()
        });
        runtime.block_on(storage.commit(batch))
    };
    for phase in [None, Some(99)] {
        let refused = settle(phase);
        assert!(
            matches!(&refused, Err(ClientError::DeviceStorage(m)) if m.contains("malformed receipt")),
            "{refused:?}"
        );
        assert!(storage.has_pending_intent(&scope, &id));
        let rows = storage.list_offline_queue(&scope).unwrap();
        assert_eq!(rows[0].body, "keep me");
        assert_eq!(rows[0].refused_code, None);
    }
    settle(Some(v1::ReceiptPhase::Completed as i32)).unwrap();
    assert!(storage.list_offline_queue(&scope).unwrap().is_empty());
    assert!(!storage.has_pending_intent(&scope, &id));
}
