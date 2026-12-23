use akort_daemon::state::InternalState;
use akort_daemon::storage::DATABASE_FILE;
use akort_daemon::v1;
use prost::Message;
use rusqlite::{Connection, params};

use crate::common::*;
use crate::support::{ENV, STREAM_EPOCH, insert_0004_receipt, read_receipt_row, seed_0004_schema};
use akort_daemon::Command;

#[tokio::test]
async fn upgrade_0004_to_0007_preserves_legacy_pairing_credential_scrub() {
    use sha2::Digest;

    const SECRET: &str = "legacy-upgrade-secret-7a91c3";
    const LEGACY_DEV: &str = "device-legacy-0004";

    let dir = TestDir::new("migration-pairing-scrub");
    let db_path = dir.path().join(DATABASE_FILE);
    let pair_rid = rid();
    let pair_target = v1::Target {
        environment_id: ENV.into(),
        owner_epoch: 0,
        ..Default::default()
    };
    let pair_req = v1::PairDeviceRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: pair_rid.clone(),
            target: Some(pair_target.clone()),
            expected_revision: 0,
            device_id: "desktop-local".into(),
        }),
        code_ref: Some(v1::Ref {
            kind: "pairing_codes".into(),
            id: "pair-000001".into(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        identity: Some(v1::DeviceIdentity {
            device_id: LEGACY_DEV.into(),
            label: "Legacy iPad".into(),
            public_key: SECRET.into(),
            platform_key: "ipados".into(),
            ..Default::default()
        }),
    };
    let pair_receipt = v1::Receipt {
        client_request_id: pair_rid.clone(),
        target: Some(pair_target),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: 1,
        result: Some(v1::Ref {
            kind: "devices".into(),
            id: LEGACY_DEV.into(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        ..Default::default()
    };

    {
        let conn = Connection::open(&db_path).expect("open 0004 db");
        seed_0004_schema(&conn);
        conn.execute(
            "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
            params![ENV, STREAM_EPOCH, "2026-11-01T00:00:00Z"],
        )
        .expect("insert env");
        let dev = v1::Device {
            r#ref: Some(v1::Ref {
                kind: "devices".into(),
                id: LEGACY_DEV.into(),
                revision: 1,
                environment_id: ENV.into(),
            }),
            label: "Legacy iPad".into(),
            principal_id: "owner".into(),
            platform_key: "ipados".into(),
            revoked: false,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('devices', ?1, ?2, 1)",
            params![LEGACY_DEV, dev.encode_to_vec()],
        )
        .expect("insert device");

        let legacy_sha: String = sha2::Sha256::digest(SECRET.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut internal = InternalState {
            sequence: 2,
            credential_verifier_version: 0,
            ..Default::default()
        };
        internal
            .device_credentials
            .insert(LEGACY_DEV.into(), legacy_sha);
        conn.execute(
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 1, ?1)",
            params![serde_json::to_string(&internal).expect("serialize internal")],
        )
        .expect("insert snapshot");

        insert_0004_receipt(
            &conn,
            "owner",
            "desktop-local",
            &pair_rid,
            v1::PairDeviceRequest::METHOD,
            &pair_req.encode_to_vec(),
            &pair_receipt.encode_to_vec(),
            1,
            0,
        );
    }

    let daemon = open_plain(&dir, ENV, clock());
    let row = read_receipt_row(&daemon, "owner", "desktop-local", &pair_rid);
    assert_eq!(row.is_legacy_pre_0006, 1);
    assert_eq!(row.command_digest, None);
    assert_eq!(row.provenance_unknown, 0);
    assert_eq!(
        count(
            &daemon,
            &format!(
                "SELECT COUNT(*) FROM receipts WHERE instr(request, CAST('{SECRET}' AS BLOB)) > 0"
            )
        ),
        0,
        "legacy plaintext secret must be scrubbed after 0004->0007 upgrade"
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM receipts WHERE method = 'PairDeviceRequest' AND format_version = 1"
        ),
        1
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM meta WHERE key = 'credential_scrub_pending' AND value = '0'"
        ),
        1
    );
    let canonical = akort_daemon::daemon::credential_digest(LEGACY_DEV, SECRET);
    assert_eq!(
        daemon.read(|s| s.internal.device_credentials.get(LEGACY_DEV).cloned()),
        Some(canonical)
    );
    shutdown(daemon);
}
