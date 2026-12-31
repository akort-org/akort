use std::future::Future;

use akort_client::{AkortStore, BackendMode, ScenarioInput, connect, v1};

use super::*;
use crate::handoff::tests::TempDir;

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

fn scope(env: &str, device: &str) -> DeviceScope {
    DeviceScope {
        environment_id: env.to_owned(),
        principal_id: "owner".to_owned(),
        device_id: device.to_owned(),
    }
}

#[test]
fn round_trips_cursors_and_intents_across_reopen() {
    let dir = TempDir::new("storage-roundtrip");
    let s1 = scope("env-local", "desktop-1");
    let s2 = scope("env-studio", "desktop-1");
    let payload: Vec<u8> = (0u8..=255).collect();

    let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
    assert_eq!(storage.path(), dir.path().join(DEVICE_STORAGE_FILE));
    assert_eq!(
        block_on(storage.load(s1.clone())).unwrap(),
        LocalState::default()
    );

    let mut b1 = LocalBatch::new(s1.clone());
    b1.put_cursors.push(AppliedCursor {
        interest_id: "env".to_owned(),
        stream_epoch: "epoch-7".to_owned(),
        cursor: 42,
    });
    b1.put_intents.push(PendingIntent {
        client_request_id: "req-1".to_owned(),
        method: "send".to_owned(),
        payload: payload.clone(),
    });
    block_on(storage.commit(b1)).unwrap();

    let mut b2 = LocalBatch::new(s2.clone());
    b2.put_cursors.push(AppliedCursor {
        interest_id: "mission-1".to_owned(),
        stream_epoch: "epoch-2".to_owned(),
        cursor: 9,
    });
    block_on(storage.commit(b2)).unwrap();
    drop(storage);

    let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
    let loaded1 = block_on(reopened.load(s1.clone())).unwrap();
    assert_eq!(loaded1.cursors.len(), 1);
    assert_eq!(loaded1.cursors["env"].cursor, 42);
    assert_eq!(loaded1.cursors["env"].stream_epoch, "epoch-7");
    assert_eq!(loaded1.intents.len(), 1);
    assert_eq!(loaded1.intents["req-1"].method, "send");
    assert_eq!(loaded1.intents["req-1"].payload, payload);

    let loaded2 = block_on(reopened.load(s2.clone())).unwrap();
    assert_eq!(loaded2.cursors["mission-1"].cursor, 9);
    assert!(loaded2.intents.is_empty());

    let mut remove = LocalBatch::new(s1.clone());
    remove.remove_intents.push("req-1".to_owned());
    block_on(reopened.commit(remove)).unwrap();
    drop(reopened);

    let reopened_again = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
    let loaded_after = block_on(reopened_again.load(s1)).unwrap();
    assert!(loaded_after.intents.is_empty());
    assert_eq!(loaded_after.cursors["env"].cursor, 42);
}

#[test]
fn identities_are_written_with_their_intent_and_outlive_only_a_settled_one() {
    let dir = TempDir::new("storage-identities");
    let s = scope("env-local", "desktop-1");
    let reload = || {
        let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        block_on(reopened.load(s.clone())).unwrap()
    };
    let commit = |batch: LocalBatch| {
        let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        block_on(storage.commit(batch)).unwrap();
    };
    let mut put = LocalBatch::new(s.clone());
    for id in ["req-settled", "req-dropped"] {
        put.put_intents.push(PendingIntent {
            client_request_id: id.to_owned(),
            method: "send".to_owned(),
            payload: vec![1],
        });
        put.put_identities
            .push((id.to_owned(), format!("first \"use\" of {id}")));
    }
    commit(put);
    let loaded = reload();
    assert_eq!(loaded.intents.len(), 2);
    assert_eq!(
        loaded.identities["req-settled"],
        "first \"use\" of req-settled"
    );
    assert_eq!(loaded.identities.len(), 2);

    let mut remove = LocalBatch::new(s.clone());
    remove.remove_intents = vec!["req-settled".to_owned(), "req-dropped".to_owned()];
    remove.settled.push(v1::Receipt {
        client_request_id: "req-settled".to_owned(),
        ..Default::default()
    });
    commit(remove);
    let loaded = reload();
    assert!(loaded.intents.is_empty());
    let kept: Vec<&String> = loaded.identities.keys().collect();
    assert_eq!(kept, ["req-settled"]);

    let mut many = LocalBatch::new(s.clone());
    many.put_identities = (0..MAX_SETTLED_IDENTITIES)
        .map(|i| (format!("s-{i:05}"), "use".to_owned()))
        .collect();
    commit(many);
    let loaded = reload();
    assert_eq!(loaded.identities.len(), MAX_SETTLED_IDENTITIES);
    assert!(!loaded.identities.contains_key("req-settled"));
}

#[test]
fn a_scope_that_only_holds_a_skipped_setup_survives_reopen_until_it_is_cleared() {
    let dir = TempDir::new("storage-setup-skipped");
    let open = || {
        let connected = block_on(connect(BackendMode::Shadow)).unwrap();
        let storage = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
        AkortStore::with_storage(connected.client, scope("env-local", "desktop-1"), storage)
    };
    let read = || std::fs::read_to_string(dir.path().join(DEVICE_STORAGE_FILE)).unwrap();

    let store = open();
    block_on(store.load_setup_skipped()).unwrap();
    assert_eq!(store.setup_skipped(), Some(false));
    block_on(store.set_setup_skipped(true)).unwrap();
    assert!(read().contains("\"setup_skipped\":true"));

    let reopened = open();
    block_on(reopened.restore_outbox()).unwrap();
    assert_eq!(reopened.setup_skipped(), Some(true));
    block_on(reopened.set_setup_skipped(false)).unwrap();
    assert!(!read().contains("setup_skipped"));

    let cleared = open();
    block_on(cleared.load_setup_skipped()).unwrap();
    assert_eq!(cleared.setup_skipped(), Some(false));
}

#[test]
fn a_file_without_the_setup_field_loads_and_keeps_its_rows() {
    let dir = TempDir::new("storage-before-setup");
    let old = br#"{"schema_version":2,"scopes":[{"environment_id":"e","principal_id":"owner","device_id":"d","cursors":[{"interest_id":"env","stream_epoch":"ep","cursor":7}],"intents":[],"identities":[]}]}"#;
    std::fs::write(dir.path().join(DEVICE_STORAGE_FILE), old).unwrap();
    let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
    let loaded = block_on(storage.load(scope("e", "d"))).unwrap();
    assert!(!loaded.setup_skipped);
    assert_eq!(loaded.cursors["env"].cursor, 7);

    let mut skip = LocalBatch::new(scope("e", "d"));
    skip.setup_skipped = Some(true);
    block_on(storage.commit(skip)).unwrap();
    let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
    let loaded = block_on(reopened.load(scope("e", "d"))).unwrap();
    assert!(loaded.setup_skipped);
    assert_eq!(loaded.cursors["env"].cursor, 7);
}

#[test]
fn activity_marks_round_trip_per_environment_and_clear_cleanly() {
    let dir = TempDir::new("storage-activity-marks");
    let open = |env: &str| {
        let connected = block_on(connect(BackendMode::Shadow)).unwrap();
        let storage = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
        AkortStore::with_storage(connected.client, scope(env, "desktop-1"), storage)
    };
    let read_file = || std::fs::read_to_string(dir.path().join(DEVICE_STORAGE_FILE)).unwrap();

    let local = open("env-local");
    block_on(local.load_activity_marks()).unwrap();
    assert!(local.activity_marks().is_empty());
    assert_eq!(local.activity_marks_refused(), None);

    let mut marks = ActivityMarks::default();
    marks.read.insert("00000000000000000011-a".to_owned());
    marks.dismissed.insert("00000000000000000012-b".to_owned());
    block_on(local.save_activity_marks(&marks)).unwrap();
    assert!(read_file().contains("\"activity_marks\""));

    let other = open("env-studio");
    block_on(other.load_activity_marks()).unwrap();
    assert!(other.activity_marks().is_empty());

    let reopened = open("env-local");
    block_on(reopened.restore_outbox()).unwrap();
    assert_eq!(reopened.activity_marks(), marks);
    assert_eq!(reopened.activity_marks_refused(), None);

    block_on(reopened.save_activity_marks(&ActivityMarks::default())).unwrap();
    assert!(!read_file().contains("activity_marks"));

    let cleared = open("env-local");
    block_on(cleared.load_activity_marks()).unwrap();
    assert!(cleared.activity_marks().is_empty());
}

#[test]
fn malformed_or_oversized_activity_marks_are_refused_without_losing_scope_state() {
    let oversized_ids = (0..1001)
        .map(|i| format!("\"0000000000000000{i:04}-u\""))
        .collect::<Vec<_>>()
        .join(",");
    let oversized_read = format!(
        "{{\"schema_version\":2,\"scopes\":[{{\"environment_id\":\"e\",\"principal_id\":\"owner\",\"device_id\":\"d\",\"cursors\":[{{\"interest_id\":\"env\",\"stream_epoch\":\"ep\",\"cursor\":9}}],\"intents\":[],\"identities\":[],\"setup_skipped\":true,\"activity_marks\":{{\"read\":[{oversized_ids}],\"dismissed\":[]}}}}]}}"
    );
    let oversized_dismissed = format!(
        "{{\"schema_version\":2,\"scopes\":[{{\"environment_id\":\"e\",\"principal_id\":\"owner\",\"device_id\":\"d\",\"cursors\":[{{\"interest_id\":\"env\",\"stream_epoch\":\"ep\",\"cursor\":9}}],\"intents\":[],\"identities\":[],\"setup_skipped\":true,\"activity_marks\":{{\"read\":[],\"dismissed\":[{oversized_ids}]}}}}]}}"
    );
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "wrong_type",
            br#"{"schema_version":2,"scopes":[{"environment_id":"e","principal_id":"owner","device_id":"d","cursors":[{"interest_id":"env","stream_epoch":"ep","cursor":9}],"intents":[],"identities":[],"setup_skipped":true,"activity_marks":42}]}"#.to_vec(),
        ),
        (
            "missing_dismissed",
            br#"{"schema_version":2,"scopes":[{"environment_id":"e","principal_id":"owner","device_id":"d","cursors":[{"interest_id":"env","stream_epoch":"ep","cursor":9}],"intents":[],"identities":[],"setup_skipped":true,"activity_marks":{"read":["a"]}}]}"#.to_vec(),
        ),
        (
            "non_string_id",
            br#"{"schema_version":2,"scopes":[{"environment_id":"e","principal_id":"owner","device_id":"d","cursors":[{"interest_id":"env","stream_epoch":"ep","cursor":9}],"intents":[],"identities":[],"setup_skipped":true,"activity_marks":{"read":[123],"dismissed":[]}}]}"#.to_vec(),
        ),
        (
            "empty_id",
            br#"{"schema_version":2,"scopes":[{"environment_id":"e","principal_id":"owner","device_id":"d","cursors":[{"interest_id":"env","stream_epoch":"ep","cursor":9}],"intents":[],"identities":[],"setup_skipped":true,"activity_marks":{"read":[""],"dismissed":[]}}]}"#.to_vec(),
        ),
        (
            "duplicate_id",
            br#"{"schema_version":2,"scopes":[{"environment_id":"e","principal_id":"owner","device_id":"d","cursors":[{"interest_id":"env","stream_epoch":"ep","cursor":9}],"intents":[],"identities":[],"setup_skipped":true,"activity_marks":{"read":["dup","dup"],"dismissed":[]}}]}"#.to_vec(),
        ),
        ("oversized_read", oversized_read.into_bytes()),
        ("oversized_dismissed", oversized_dismissed.into_bytes()),
    ];

    for (name, raw) in cases {
        let dir = TempDir::new(&format!("storage-bad-marks-{name}"));
        std::fs::write(dir.path().join(DEVICE_STORAGE_FILE), &raw).unwrap();
        let storage = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
        let loaded = block_on(storage.load(scope("e", "d"))).unwrap();
        assert_eq!(loaded.cursors["env"].cursor, 9, "{name}: cursor preserved");
        assert!(loaded.setup_skipped, "{name}: setup_skipped preserved");
        assert!(
            loaded.activity_marks.is_empty(),
            "{name}: refused marks load empty"
        );
        assert!(
            loaded.activity_marks_refused.is_some(),
            "{name}: refusal reason recorded"
        );

        let connected = block_on(connect(BackendMode::Shadow)).unwrap();
        let store = AkortStore::with_storage(connected.client, scope("e", "d"), storage.clone());
        block_on(store.load_activity_marks()).unwrap();
        assert!(store.activity_marks().is_empty(), "{name}");
        assert!(
            store.activity_marks_refused().is_some(),
            "{name}: refusal visible on store"
        );

        let mut replacement = ActivityMarks::default();
        replacement
            .read
            .insert("00000000000000000001-ok".to_owned());
        block_on(store.save_activity_marks(&replacement)).unwrap();
        assert_eq!(store.activity_marks_refused(), None, "{name}: save clears");

        let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let after = block_on(reopened.load(scope("e", "d"))).unwrap();
        assert_eq!(after.activity_marks, replacement, "{name}");
        assert_eq!(after.activity_marks_refused, None, "{name}");
        assert_eq!(after.cursors["env"].cursor, 9, "{name}");
    }
}

#[test]
fn atomic_write_enforces_0600_perms_and_leaves_no_temp_files() {
    let dir = TempDir::new("storage-perms");
    let nested = dir.path().join("private-state");
    let storage = FileDeviceStorage::in_state_dir(&nested).unwrap();
    let mut batch = LocalBatch::new(scope("env-local", "desktop-local"));
    batch.put_intents.push(PendingIntent {
        client_request_id: "req-perm".to_owned(),
        method: "send".to_owned(),
        payload: vec![1, 2, 3, 4],
    });
    block_on(storage.commit(batch)).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = std::fs::metadata(storage.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "desktop-device.json must be 0600");
        let dir_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "created state dir must be 0700");
    }

    let entries: Vec<String> = std::fs::read_dir(&nested)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec![DEVICE_STORAGE_FILE.to_owned()]);
}

#[test]
fn corrupt_or_truncated_json_fails_closed_without_overwriting() {
    let cases: &[(&str, &[u8])] = &[
        ("truncated", b"{\"schema_version\":2,\"scopes\":["),
        ("bad_version", b"{\"schema_version\":99,\"scopes\":[]}"),
        ("bad_hex", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[{\"client_request_id\":\"r\",\"method\":\"queue\",\"payload_hex\":\"zz\"}],\"identities\":[]}]}"),
        ("odd_hex", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[{\"client_request_id\":\"r\",\"method\":\"queue\",\"payload_hex\":\"abc\"}],\"identities\":[]}]}"),
        ("bad_setup_skipped", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[],\"identities\":[],\"setup_skipped\":1}]}"),
        ("missing_identities", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[]}]}"),
        ("non_utf8", &[0xff, 0xfe, 0x00]),
        ("duplicate_scope", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[],\"identities\":[]},{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[],\"identities\":[]}]}"),
    ];
    for (name, bytes) in cases {
        let dir = TempDir::new(&format!("storage-corrupt-{name}"));
        let path = dir.path().join(DEVICE_STORAGE_FILE);
        std::fs::write(&path, bytes).unwrap();
        let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let load_err = block_on(storage.load(scope("e", "d"))).unwrap_err();
        assert!(
            matches!(load_err, ClientError::DeviceStorage(_)),
            "{name}: expected DeviceStorage error, got {load_err:?}"
        );
        let mut batch = LocalBatch::new(scope("e", "d"));
        batch.put_intents.push(PendingIntent {
            client_request_id: "r2".to_owned(),
            method: "send".to_owned(),
            payload: vec![9],
        });
        let commit_err = block_on(storage.commit(batch)).unwrap_err();
        assert!(
            matches!(commit_err, ClientError::DeviceStorage(_)),
            "{name}: commit must fail closed on corrupt file, got {commit_err:?}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            *bytes,
            "{name}: corrupt file must not be overwritten"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlink_target_and_symlink_parent_are_refused() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("storage-symlink");
    let real_file = dir.path().join("outside.json");
    std::fs::write(&real_file, b"{\"schema_version\":2,\"scopes\":[]}").unwrap();
    let linked_target = dir.path().join(DEVICE_STORAGE_FILE);
    symlink(&real_file, &linked_target).unwrap();
    assert!(FileDeviceStorage::in_state_dir(dir.path()).is_err());

    let parent_dir = TempDir::new("storage-symlink-parent");
    let real_dir = parent_dir.path().join("real");
    std::fs::create_dir_all(&real_dir).unwrap();
    let linked_dir = parent_dir.path().join("link");
    symlink(&real_dir, &linked_dir).unwrap();
    assert!(FileDeviceStorage::in_state_dir(&linked_dir).is_err());

    let swapped_dir = TempDir::new("storage-symlink-swap");
    let storage = FileDeviceStorage::in_state_dir(swapped_dir.path()).unwrap();
    symlink(&real_file, swapped_dir.path().join(DEVICE_STORAGE_FILE)).unwrap();
    assert!(matches!(
        block_on(storage.load(scope("e", "d"))),
        Err(ClientError::DeviceStorage(_))
    ));
    let mut batch = LocalBatch::new(scope("e", "d"));
    batch.put_intents.push(PendingIntent {
        client_request_id: "r1".to_owned(),
        method: "send".to_owned(),
        payload: vec![1],
    });
    assert!(matches!(
        block_on(storage.commit(batch)),
        Err(ClientError::DeviceStorage(_))
    ));
}

#[test]
fn concurrent_commits_serialize_without_losing_updates() {
    let dir = TempDir::new("storage-concurrent");
    let storage = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
    let s = scope("env-local", "desktop-local");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut handles = Vec::new();
        for i in 0..16u64 {
            let st = storage.clone();
            let sc = s.clone();
            handles.push(tokio::spawn(async move {
                let mut batch = LocalBatch::new(sc);
                batch.put_intents.push(PendingIntent {
                    client_request_id: format!("req-{i:02}"),
                    method: "send".to_owned(),
                    payload: vec![i as u8],
                });
                batch.put_cursors.push(AppliedCursor {
                    interest_id: format!("interest-{i:02}"),
                    stream_epoch: "ep".to_owned(),
                    cursor: i + 1,
                });
                st.commit(batch).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
    });
    drop(storage);

    let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
    let state = block_on(reopened.load(s)).unwrap();
    assert_eq!(state.intents.len(), 16);
    assert_eq!(state.cursors.len(), 16);
    for i in 0..16u64 {
        assert_eq!(state.intents[&format!("req-{i:02}")].payload, vec![i as u8]);
        assert_eq!(state.cursors[&format!("interest-{i:02}")].cursor, i + 1);
    }
}

#[test]
fn store_outbox_intents_and_receipts_survive_restart_and_reconcile() {
    let dir = TempDir::new("storage-outbox-restart");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.unwrap();
        let controls = connected.shadow.clone().unwrap();
        let env_id = akort_client::shadow::atlas::ENV_LOCAL.to_owned();
        let thread_id = akort_client::shadow::atlas::THREAD_COORDINATOR.to_owned();
        let dev_scope = DeviceScope {
            environment_id: env_id.clone(),
            principal_id: "owner".to_owned(),
            device_id: "desktop-local".to_owned(),
        };

        let storage1 = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
        let store1 = AkortStore::with_storage(
            connected.client.clone(),
            dev_scope.clone(),
            storage1.clone(),
        );
        controls.inject(ScenarioInput::LoseNextReply).await.unwrap();
        let receipt = store1
            .queue_message(&thread_id, "persist across restart")
            .await
            .unwrap();
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
        assert!(
            storage1
                .load(dev_scope.clone())
                .await
                .unwrap()
                .intents
                .is_empty(),
            "settled receipt clears intent from disk"
        );

        let target = v1::Target {
            environment_id: env_id.clone(),
            thread_id: Some(thread_id.clone()),
            ..Default::default()
        };
        let staged_ref = store1
            .stage_for(
                v1::StagePurpose::MessageBody,
                v1::Target {
                    environment_id: env_id.clone(),
                    ..Default::default()
                },
                b"queued before crash".to_vec(),
            )
            .await
            .unwrap();
        let req_id = "01950000-0000-7000-8000-000000000001";
        let pending_req = v1::SendRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: req_id.to_owned(),
                target: Some(target),
                expected_revision: 0,
                device_id: "desktop-local".to_owned(),
            }),
            message_ref: Some(staged_ref),
            delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
            ..Default::default()
        };
        let mut batch = LocalBatch::new(dev_scope.clone());
        batch.put_intents.push(PendingIntent {
            client_request_id: req_id.to_owned(),
            method: "send".to_owned(),
            payload: akort_client::Command::Send(pending_req).encode(),
        });
        storage1.commit(batch).await.unwrap();
        drop(store1);
        drop(storage1);

        let storage2 = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
        assert!(
            storage2
                .load(dev_scope.clone())
                .await
                .unwrap()
                .intents
                .contains_key(req_id)
        );
        let store2 = AkortStore::with_storage(
            connected.client.clone(),
            dev_scope.clone(),
            storage2.clone(),
        );
        let restored = store2.restore_outbox().await.unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].client_request_id, req_id);
        assert_eq!(restored[0].phase, Some(v1::ReceiptPhase::Completed as i32));
        assert!(
            storage2.load(dev_scope).await.unwrap().intents.is_empty(),
            "reconciled outbox intent is cleared after restart"
        );
    });
}

#[test]
fn bridge_token_validation_and_atomic_mirror_enforce_0600_and_reject_unsafe_targets() {
    let dir = TempDir::new("storage-bridge");
    let secret = "ab".repeat(32);
    let bearer = format!("akort-bridge:tok-1:{secret}");
    let src = dir.path().join(BRIDGE_TOKEN_FILE);
    write_private_atomic(&src, bearer.as_bytes()).unwrap();
    assert!(has_valid_bridge_token(dir.path()));

    let dest_dir = dir.path().join("browser-host");
    let dest = dest_dir.join(BRIDGE_TOKEN_FILE);
    mirror_bridge_token(&src, &dest, "tok-1").unwrap();
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), bearer);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    assert!(mirror_bridge_token(&src, &dest, "wrong-id").is_err());
    assert!(mirror_bridge_token(&src, &dest_dir.join(SESSION_TOKEN_FILE), "tok-1").is_err());
    assert!(validate_bridge_token("not-a-bridge-token").is_err());
    assert!(validate_bridge_token("akort-bridge::abcd").is_err());
    assert!(validate_bridge_token("akort-bridge:tok:nothex!").is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let victim = dir.path().join("victim.token");
        std::fs::write(&victim, b"untouched").unwrap();
        let link = dir.path().join("link.token");
        symlink(&victim, &link).unwrap();
        assert!(mirror_bridge_token(&src, &link, "tok-1").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
    }
}
