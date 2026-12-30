use crate::daemon::Actor;
use crate::ipc::test_support::{meta_conn, write_bridge_token};
use crate::ipc::{BridgeTokenRecord, bridge_token_meta_key, lookup_bridge_token};

#[test]
fn bridge_token_record_round_trips_through_meta() {
    let conn = meta_conn();
    let record = BridgeTokenRecord {
        token_id: "tok-1".into(),
        digest_hex: "ab".repeat(32),
        profile_id: "default".into(),
        expires_at_ms: 1_000,
        revoked: false,
    };
    assert_eq!(lookup_bridge_token(&conn, "tok-1").unwrap(), None);
    write_bridge_token(&conn, &record).unwrap();
    assert_eq!(bridge_token_meta_key("tok-1"), "bridge.token.tok-1");
    assert_eq!(
        lookup_bridge_token(&conn, "tok-1").unwrap(),
        Some(record.clone())
    );
    assert!(akort_daemon_authz::authz::check_bridge_token_live(&record, 999).is_ok());
    assert_eq!(
        akort_daemon_authz::authz::check_bridge_token_live(&record, 1_000)
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    assert!(record.is_live(999));
    assert!(!record.is_live(1_000));
    let revoked = BridgeTokenRecord {
        revoked: true,
        ..record.clone()
    };
    assert_eq!(
        akort_daemon_authz::authz::check_bridge_token_live(&revoked, 999)
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    write_bridge_token(&conn, &revoked).unwrap();
    let bridge = |token_id: &str| Actor {
        principal: "owner".into(),
        device: akort_daemon_authz::authz::bridge_device_id(token_id),
        kind: akort_daemon_authz::authz::ActorKind::Bridge {
            token_id: token_id.into(),
            profile_id: "default".into(),
        },
    };
    let state = crate::state::DaemonState::default();
    write_bridge_token(
        &conn,
        &BridgeTokenRecord {
            token_id: "tok-2".into(),
            ..record
        },
    )
    .unwrap();
    let verify = |token_id: &str, now_ms: i64| {
        akort_daemon_authz::authz::verify_actor_active_in_tx_at(
            &conn,
            &state,
            &bridge(token_id),
            now_ms,
        )
    };
    assert!(verify("tok-2", 999).is_ok());
    assert_eq!(
        verify("tok-2", 1_000).unwrap_err().code(),
        tonic::Code::Unauthenticated,
        "expired bridge token"
    );
    for gone in ["tok-1", "missing"] {
        assert_eq!(
            verify(gone, 999).expect_err(gone).code(),
            tonic::Code::PermissionDenied
        );
    }
}
