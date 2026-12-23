//! The skipped setup is read with the outbox, survives a new store and is never overwritten by a late read.

use std::sync::Arc;

use crate::outbox::{DeviceScope, MemoryDeviceStorage};
use crate::store::AkortStore;

fn store_on(storage: &MemoryDeviceStorage) -> AkortStore {
    let (client, _) = crate::shadow::ShadowBackend::atlas();
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    AkortStore::with_storage(Arc::new(client), scope, Arc::new(storage.clone()))
}

#[tokio::test]
async fn a_skip_is_unknown_until_read_and_survives_a_new_store() {
    let storage = MemoryDeviceStorage::new();
    let first = store_on(&storage);
    assert_eq!(first.setup_skipped(), None);
    first.restore_outbox().await.unwrap();
    assert_eq!(first.setup_skipped(), Some(false));
    first.set_setup_skipped(true).await.unwrap();

    let second = store_on(&storage);
    second.load_setup_skipped().await.unwrap();
    assert_eq!(second.setup_skipped(), Some(true));
    second.set_setup_skipped(false).await.unwrap();
    assert!(!storage.state(second.scope()).setup_skipped);
}

#[tokio::test]
async fn the_newest_choice_wins_over_a_late_read_and_a_late_write() {
    let storage = MemoryDeviceStorage::new();
    let store = store_on(&storage);
    let read = store.load_setup_skipped();
    let skip = store.set_setup_skipped(true);
    read.await.unwrap();
    assert_eq!(store.setup_skipped(), Some(true));
    let undo = store.set_setup_skipped(false);
    undo.await.unwrap();
    skip.await.unwrap();
    assert_eq!(store.setup_skipped(), Some(false));
    assert!(!storage.state(store.scope()).setup_skipped);
}
