use super::test_support::{
    TempDir, candidate, draining_state, handoff_record, plant_handoff, test_verify_options,
};
use super::*;
use crate::updater::stage::UPDATES_DIR_NAME;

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
            if key == "claim" {
                continue;
            }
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
fn handoff_recovery_skips_live_claims_and_clears_dead_ones() {
    let dir = TempDir::new("claims");
    let updates = dir.0.join(UPDATES_DIR_NAME);
    std::fs::create_dir_all(&updates).expect("updates");
    let write_claim = |name: &str| {
        let path = updates.join(format!("{DESKTOP_HANDOFF_CLAIM_PREFIX}{name}"));
        std::fs::write(
            &path,
            serde_json::to_vec(&handoff_record("upd-1")).expect("json"),
        )
        .expect("claim");
        path
    };
    let live = HandoffClaim::hold(write_claim("live")).expect("hold");
    let dead = write_claim("dead");
    assert_eq!(
        sweep_handoff_claims_locked(&updates).expect("sweep"),
        [Some("upd-1".to_owned())]
    );
    assert!(live.path.exists(), "an in-flight claim is never stolen");
    assert!(!dead.exists(), "a crashed consumer's claim is recovered");
    drop(live.lock);
    assert!(
        sweep_handoff_claims_locked(&updates)
            .expect("sweep")
            .is_empty()
    );
}

#[tokio::test]
async fn a_missing_database_removes_a_stale_handoff() {
    let dir = TempDir::new("missing-db");
    let handoff = plant_handoff(&dir.0, "upd-m");
    assert!(
        read_desktop_handoff_with(&dir.0, &test_verify_options())
            .await
            .expect("read")
            .is_none()
    );
    assert!(!handoff.exists(), "no committed intent means no handoff");
    assert!(
        claim_desktop_handoff_with(&dir.0, &test_verify_options())
            .await
            .expect("claim")
            .is_none()
    );
}

#[test]
fn a_handoff_for_another_update_is_rejected() {
    let raw = serde_json::to_vec(&handoff_record("upd-other")).expect("json");
    assert!(matches!(
        parse_expected_handoff(&raw, "upd-committed"),
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert_eq!(
        parse_expected_handoff(&raw, "upd-other")
            .expect("matching id")
            .update_id,
        "upd-other"
    );
}

#[test]
fn an_install_is_pending_by_its_phase_or_by_either_saved_field() {
    let none = PersistedUpdateState::default();
    assert!(!is_install_pending(&none));
    let by_phase = |phase: v1::UpdatePhase| PersistedUpdateState {
        phase: phase as i32,
        ..Default::default()
    };
    assert!(is_install_pending(&by_phase(v1::UpdatePhase::Applying)));
    assert!(is_install_pending(&by_phase(v1::UpdatePhase::Draining)));
    assert!(!is_install_pending(&by_phase(v1::UpdatePhase::Staged)));
    assert!(is_install_pending(&PersistedUpdateState {
        pending_desktop_handoff: Some(handoff_record("upd-1")),
        ..Default::default()
    }));
    assert!(is_install_pending(&PersistedUpdateState {
        phase: v1::UpdatePhase::Staged as i32,
        ..draining_state("upd-1")
    }));
}
