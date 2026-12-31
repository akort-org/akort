use super::test_support::{candidate, draining_state};
use super::*;

#[test]
fn an_updater_state_missing_any_field_is_refused() {
    let conn = Connection::open_in_memory().expect("db");
    conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .expect("meta");
    let store = |body: &serde_json::Value| {
        storage::set_meta(&conn, UPDATER_STATE_META_KEY, &body.to_string()).expect("set");
        read_persisted_state(&conn)
    };
    let state = PersistedUpdateState {
        available: Some(candidate("9.0.0")),
        ..draining_state("upd-1")
    };
    let written = serde_json::to_value(&state).expect("json");
    let read = store(&written).expect("a complete state reads");
    assert_eq!(serde_json::to_value(&read).expect("json"), written);
    for pointer in ["", "/policy", "/available"] {
        let object = written.pointer(pointer).and_then(|v| v.as_object());
        for key in object.expect("object").keys() {
            let mut body = written.clone();
            let object = body.pointer_mut(pointer).and_then(|v| v.as_object_mut());
            object.expect("object").remove(key);
            assert!(store(&body).is_err(), "without {pointer}/{key}");
        }
    }
}

#[test]
fn a_cancel_that_committed_first_aborts_a_claimed_dispatch() {
    let state = draining_state("upd-1");
    assert!(activation_still_current(&state, "upd-1", 0));
    let cancelled = PersistedUpdateState {
        cancel_epoch: 1,
        ..draining_state("upd-1")
    };
    assert!(!activation_still_current(&cancelled, "upd-1", 0));
    let cleared = PersistedUpdateState {
        pending_daemon_activation: None,
        ..draining_state("upd-1")
    };
    assert!(!activation_still_current(&cleared, "upd-1", 0));
    assert!(!activation_still_current(&state, "upd-2", 0));
}

#[test]
fn the_release_key_is_the_builtin_one_unless_a_test_installs_another() {
    let mut overrides = UpdaterRuntimeOverrides::default();
    assert_eq!(public_key_for(&overrides), release_public_key());
    overrides.public_key_b64url = Some("installed".into());
    assert_eq!(public_key_for(&overrides), "installed");
}

#[test]
fn only_a_host_that_releases_ship_for_may_update_itself() {
    for target in KNOWN_TARGETS {
        let overrides = UpdaterRuntimeOverrides {
            current_target: Some((*target).into()),
            ..Default::default()
        };
        assert!(refuse_unsupported_host(&overrides).is_ok(), "{target}");
    }
    let windows = UpdaterRuntimeOverrides {
        current_target: Some("windows-x86_64".into()),
        ..Default::default()
    };
    let refusal = refuse_unsupported_host(&windows).expect_err("refused");
    let issue = refusal.into_issue();
    assert_eq!(issue.code, Some(IssueCode::GateBlocked as i32));
    let reason = issue.provider.expect("a reason").reason_code;
    assert_eq!(reason, "This build does not update itself.");
}
