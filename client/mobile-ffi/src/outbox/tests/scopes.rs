//! A stored file belongs to one exact scope.

use super::*;

fn scope(environment_id: &str, principal_id: &str, device_id: &str) -> DeviceScope {
    DeviceScope {
        environment_id: environment_id.to_owned(),
        principal_id: principal_id.to_owned(),
        device_id: device_id.to_owned(),
    }
}

#[test]
fn scopes_whose_ids_look_alike_keep_separate_files() {
    let dir = std::env::temp_dir().join(format!("akort-outbox-alike-{}", Uuid::now_v7()));
    let scopes = [
        scope("env.a", "owner", "device"),
        scope("env/a", "owner", "device"),
        scope("env_a", "owner", "device"),
        scope("ENV_a", "owner", "device"),
        scope("env_a", "owner", "device."),
        scope("env_a__owner", "device", ""),
        scope("env_a", "owner__device", ""),
    ];
    let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    for (n, scope) in scopes.iter().enumerate() {
        let body = format!("text {n}");
        storage
            .enqueue_offline_queue_fenced(scope, "thread-1", &body, 0, 1)
            .unwrap();
    }
    let reopened = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    for (n, scope) in scopes.iter().enumerate() {
        let rows = reopened.list_offline_queue(scope).unwrap();
        let bodies: Vec<_> = rows.iter().map(|row| row.body.as_str()).collect();
        assert_eq!(bodies, [format!("text {n}")], "{scope:?}");
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_file_that_names_another_scope_is_refused_visibly_and_left_untouched() {
    let dir = std::env::temp_dir().join(format!("akort-outbox-foreign-{}", Uuid::now_v7()));
    let (theirs, ours) = (
        scope("env-1", "owner", "device"),
        scope("env-2", "owner", "device"),
    );
    MobileDeviceStorage::file_backed(dir.clone())
        .unwrap()
        .enqueue_offline_queue_fenced(&theirs, "thread-1", "not yours", 0, 1)
        .unwrap();
    let file = |scope| MobileDeviceStorage::scope_file(&dir, scope);
    let bytes = fs::read(file(&theirs).path()).unwrap();
    fs::write(file(&ours).path(), &bytes).unwrap();

    let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
    let shown = storage.outbox_error(&ours).unwrap();
    assert!(shown.contains("belongs to"), "{shown}");
    for refused in [
        storage.list_offline_queue(&ours).map(drop),
        storage
            .enqueue_offline_queue_fenced(&ours, "thread-1", "new", 0, 1)
            .map(drop),
    ] {
        assert!(matches!(refused, Err(MobileError::Storage { .. })));
    }
    assert_eq!(fs::read(file(&ours).path()).unwrap(), bytes);
    assert_eq!(storage.outbox_error(&theirs), None);
    let _ = fs::remove_dir_all(dir);
}
