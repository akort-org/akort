use akort_client::v1;

use super::*;

mod drafts;
mod receipts;
mod scopes;

fn test_scope() -> DeviceScope {
    DeviceScope {
        environment_id: "env-local".to_owned(),
        principal_id: "principal-1".to_owned(),
        device_id: "device-1".to_owned(),
    }
}

#[test]
fn atomic_outbox_persists_fences_and_enforces_0600_permissions() {
    let dir = std::env::temp_dir().join(format!("akort-outbox-atomic-{}", Uuid::now_v7()));
    let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    let scope = test_scope();

    let entry = storage
        .enqueue_offline_queue_fenced(&scope, "thread-1", "fenced message", 7, 3)
        .unwrap();
    assert_eq!(
        storage
            .outbox_entry_fence(&scope, &entry.client_request_id)
            .unwrap(),
        Some((7, 3))
    );

    let cmd = Command::Send(v1::SendRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: "req-fenced-1".to_owned(),
            target: Some(v1::Target {
                environment_id: scope.environment_id.clone(),
                thread_id: Some("thread-1".to_owned()),
                owner_epoch: 11,
                ..Default::default()
            }),
            expected_revision: 19,
            device_id: scope.device_id.clone(),
        }),
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        ..Default::default()
    });
    let mut batch = LocalBatch::new(scope.clone());
    batch.put_intents.push(PendingIntent {
        client_request_id: "req-fenced-1".to_owned(),
        method: cmd.method().to_owned(),
        payload: cmd.encode(),
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(storage.commit(batch)).unwrap();

    let path = MobileDeviceStorage::scope_file(&dir, &scope)
        .path()
        .to_owned();
    let raw_json = fs::read_to_string(&path).unwrap();
    assert!(raw_json.contains("\"expected_revision\":7"));
    assert!(raw_json.contains("\"owner_epoch\":3"));
    assert!(raw_json.contains("\"expected_revision\":19"));
    assert!(raw_json.contains("\"owner_epoch\":11"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().map(Result::unwrap).collect();
        assert_eq!(entries.len(), 1, "no temporary files left behind");
        let mode = entries[0].metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let reloaded = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    assert_eq!(
        reloaded
            .outbox_entry_fence(&scope, &entry.client_request_id)
            .unwrap(),
        Some((7, 3))
    );
    assert_eq!(
        reloaded.intent_fence(&scope, "req-fenced-1").unwrap(),
        Some((19, 11))
    );

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_refused_entry_stays_after_a_restart_and_can_only_be_discarded() {
    let dir = std::env::temp_dir().join(format!("akort-outbox-refused-{}", Uuid::now_v7()));
    let storage = Arc::new(MobileDeviceStorage::file_backed(dir.clone()).unwrap());
    let scope = test_scope();
    let id = storage
        .enqueue_offline_queue_fenced(&scope, "thread-1", "keep me", 0, 3)
        .unwrap()
        .client_request_id;
    OutboxClaim::take(&storage, &scope, &id)
        .unwrap()
        .expect("a queued entry can be claimed")
        .settle(&MobileReceipt {
            client_request_id: id.clone(),
            phase: MobileReceiptPhase::Rejected,
            revision: 4,
            result_id: None,
            issue_code: Some("RevisionConflict".to_owned()),
        })
        .unwrap();

    let reopened = Arc::new(MobileDeviceStorage::file_backed(dir.clone()).unwrap());
    let rows = reopened.list_offline_queue(&scope).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].body.as_str(), rows[0].refused_code.as_deref()),
        ("keep me", Some("RevisionConflict"))
    );
    assert!(
        OutboxClaim::take(&reopened, &scope, &id).unwrap().is_none(),
        "no flush may send it again"
    );
    assert!(matches!(
        reopened.edit_offline_queue(&scope, &id, "changed"),
        Err(MobileError::Conflict { .. })
    ));
    assert!(reopened.cancel_offline_queue(&scope, &id).unwrap());
    assert!(reopened.list_offline_queue(&scope).unwrap().is_empty());
    let _ = fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn an_outbox_that_cannot_be_read_is_an_error_not_an_empty_queue() {
    let dir = std::env::temp_dir().join(format!("akort-outbox-loop-{}", Uuid::now_v7()));
    let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    let scope = test_scope();
    assert!(storage.list_offline_queue(&scope).unwrap().is_empty());

    let path = MobileDeviceStorage::scope_file(&dir, &scope)
        .path()
        .to_owned();
    std::os::unix::fs::symlink(&path, &path).unwrap();
    let reopened = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    assert!(matches!(
        reopened.list_offline_queue(&scope),
        Err(MobileError::Storage { .. })
    ));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn outbox_json_missing_a_fence_or_state_is_refused_and_left_untouched() {
    let dir = std::env::temp_dir().join(format!("akort-outbox-unfenced-{}", Uuid::now_v7()));
    fs::create_dir_all(&dir).unwrap();
    let scope = test_scope();
    let path = MobileDeviceStorage::scope_file(&dir, &scope)
        .path()
        .to_owned();
    let complete = serde_json::json!({
        "owner": ["env-local", "principal-1", "device-1"],
        "content": {
        "cursors": {},
        "intents": {
            "intent-1": {
                "client_request_id": "intent-1",
                "method": "send",
                "payload": [1, 2, 3],
                "expected_revision": 19,
                "owner_epoch": 11
            }
        },
        "identities": {},
        "thread_missions": [],
        "offline_queue": [{
            "client_request_id": "req-1",
            "thread_id": "thread-1",
            "body": "queued body",
            "created_at_ms": 123,
            "environment_id": "env-local",
            "device_id": "device-1",
            "expected_revision": 7,
            "owner_epoch": 3,
            "state": "Queued"
        }]
        }
    });
    fs::write(&path, serde_json::to_vec(&complete).unwrap()).unwrap();
    let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    assert_eq!(storage.list_offline_queue(&scope).unwrap().len(), 1);

    for (entry, fields) in [
        (
            "/content/intents/intent-1",
            &["expected_revision", "owner_epoch"][..],
        ),
        (
            "/content/offline_queue/0",
            &["expected_revision", "owner_epoch", "state"][..],
        ),
    ] {
        for &field in fields {
            let mut partial = complete.clone();
            partial
                .pointer_mut(entry)
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|object| object.remove(field))
                .expect("field was present");
            let bytes = serde_json::to_vec(&partial).unwrap();
            fs::write(&path, &bytes).unwrap();
            let storage = Arc::new(MobileDeviceStorage::file_backed(dir.clone()).unwrap());
            for refused in [
                storage.list_offline_queue(&scope).map(drop),
                storage
                    .enqueue_offline_queue_fenced(&scope, "thread-1", "new", 1, 1)
                    .map(drop),
                crate::session::MobileSession::connect_backend_with(
                    akort_client::BackendMode::Shadow,
                    None,
                    scope.environment_id.clone(),
                    scope.principal_id.clone(),
                    scope.device_id.clone(),
                    storage.clone(),
                )
                .map(drop),
            ] {
                assert!(
                    matches!(&refused, Err(MobileError::Storage { message }) if message.contains(field)),
                    "{entry} without {field}: {refused:?}"
                );
            }
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }
    let _ = fs::remove_dir_all(dir);
}

fn commit(storage: &MobileDeviceStorage, batch: LocalBatch) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(storage.commit(batch)).unwrap();
}

fn recorded_draft(storage: &MobileDeviceStorage, scope: &DeviceScope) -> String {
    let draft = storage
        .enqueue_offline_queue_fenced(scope, "thread-1", "keep me", 0, 3)
        .unwrap();
    let id = draft.client_request_id;
    let mut batch = LocalBatch::new(scope.clone());
    batch.put_intents.push(PendingIntent {
        client_request_id: id.clone(),
        method: "send".to_owned(),
        payload: Vec::new(),
    });
    batch.put_identities.push((id.clone(), "first use".into()));
    commit(storage, batch);
    id
}

#[test]
fn each_end_of_an_intent_leaves_its_draft_settled_or_editable_after_a_restart() {
    use v1::ReceiptPhase::{Completed, Failed, Rejected};
    let dir = std::env::temp_dir().join(format!("akort-outbox-ends-{}", Uuid::now_v7()));
    let scope = test_scope();
    for (phase, refused_code) in [
        (Some(Completed), None),
        (Some(Rejected), Some("Rejected")),
        (Some(Failed), Some("Failed")),
        (None, None),
    ] {
        let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
        let id = recorded_draft(&storage, &scope);
        let mut batch = LocalBatch::new(scope.clone());
        batch.remove_intents.push(id.clone());
        batch.settled.extend(phase.map(|phase| v1::Receipt {
            client_request_id: id.clone(),
            phase: Some(phase as i32),
            ..Default::default()
        }));
        commit(&storage, batch);

        let reopened = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
        assert!(!reopened.has_pending_intent(&scope, &id));
        let kept = reopened.read_blob(&scope, |blob| blob.identities.contains_key(&id));
        assert_eq!(kept.unwrap(), phase.is_some(), "{phase:?}");
        let rows = reopened.list_offline_queue(&scope).unwrap();
        let row = rows.iter().find(|row| row.client_request_id == id);
        assert_eq!(row.is_none(), phase == Some(Completed), "{phase:?}");
        assert_eq!(row.and_then(|r| r.refused_code.as_deref()), refused_code);
        if phase.is_none() {
            let edited = reopened.edit_offline_queue(&scope, &id, "edited");
            assert_eq!(edited.unwrap().unwrap().body, "edited");
        }
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn only_settled_identities_are_dropped_and_the_oldest_first() {
    let storage = MobileDeviceStorage::in_memory();
    let scope = test_scope();
    let open = recorded_draft(&storage, &scope);
    let mut batch = LocalBatch::new(scope.clone());
    let settled: Vec<String> = (0..=MAX_SETTLED_IDENTITIES)
        .map(|_| Uuid::now_v7().to_string())
        .collect();
    batch
        .put_identities
        .extend(settled.iter().map(|id| (id.clone(), "use".into())));
    commit(&storage, batch);
    let has = |id: &str| {
        let known = storage.read_blob(&scope, |blob| blob.identities.contains_key(id));
        known.unwrap()
    };
    assert!(has(&open) && !has(&settled[0]) && has(&settled[1]));
}

#[test]
fn a_thread_keeps_only_the_last_mission_the_host_showed() {
    let storage = MobileDeviceStorage::in_memory();
    let scope = test_scope();
    let show = |thread: &str, owner_epoch| {
        let shown = vec![StoredThreadMission {
            thread_id: thread.to_owned(),
            mission_id: "mission-1".to_owned(),
            owner_epoch,
        }];
        storage
            .remember_thread_missions(&scope, shown, || false)
            .unwrap();
    };
    show("thread-1", 1);
    show("thread-2", 1);
    show("thread-1", 2);
    let known = |thread| storage.thread_mission(&scope, thread).unwrap().unwrap();
    assert_eq!(known("thread-1").owner_epoch, 2);
    assert_eq!(known("thread-2").owner_epoch, 1);
}
