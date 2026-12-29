use std::path::PathBuf;

use crate::error::issue;
use crate::mesh::DaemonCore;
use crate::mesh::open_core::open_core;
use crate::mesh::quarantine::{
    AttemptBinding, AttemptKey, AttemptLedger, pin_staged_attempt, test_binding, ttl_ms,
};
use crate::mesh::test_host::CoreConfig;
use crate::mesh::{QuarantineDirection, QuarantineState};

/// `env-origin`'s pinned ed25519 key in [`pin_origin`].
const TEST_PIN: [u8; 32] = [1; 32];

#[tokio::test]
async fn daemon_ledger_transitions_are_conditional_and_publish_is_durable() {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akl-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(root.join("state")).expect("state");
    let daemon = open_core(CoreConfig::new(root.join("state"))).expect("daemon");
    let ledger: &dyn AttemptLedger = &*daemon;
    let key = AttemptKey {
        dispatch_id: "d1".into(),
        attempt_id: "a1".into(),
        direction: QuarantineDirection::OriginReturn,
    };
    let (tip, other) = (&*"a".repeat(40), &*"b".repeat(40));
    use QuarantineState::*;
    let binding = test_binding("d1");
    let step = |from, to, tip| ledger.transition(&key, from, to, tip);
    assert!(ledger.begin(&key, &binding).await.expect("insert"));
    assert!(!ledger.begin(&key, &binding).await.expect("insert-only"));
    step(Verified, Staged, None)
        .await
        .expect_err("only mark_staged enters staged");
    assert!(step(Receiving, Verified, Some(tip)).await.expect("verify"));
    assert!(
        !step(Verified, ImportedUnreferenced, Some(other))
            .await
            .expect("tip"),
        "the tip is immutable once recorded"
    );
    ledger
        .mark_published(&key, tip, 1)
        .await
        .expect_err("not staged yet");
    assert!(
        step(Verified, ImportedUnreferenced, Some(tip))
            .await
            .expect("import")
    );
    assert!(
        ledger
            .mark_staged(&key, tip, &TEST_PIN)
            .await
            .expect("stage")
    );
    assert!(
        !step(ImportedUnreferenced, Failed, Some(tip))
            .await
            .expect("stale")
    );
    ledger
        .mark_published(&key, other, 7)
        .await
        .expect_err("publication is bound to the staged tip");
    ledger
        .mark_published(&key, tip, 7)
        .await
        .expect("published");
    let unknown = AttemptKey {
        attempt_id: "nope".into(),
        ..key.clone()
    };
    ledger
        .mark_published(&unknown, tip, 7)
        .await
        .expect_err("no row");
    drop(daemon);
    let _ = std::fs::remove_dir_all(&root);
}

async fn pin_origin(daemon: &DaemonCore, env: &str) {
    let pin = crate::mesh::PeerPin {
        env_id: env.into(),
        ed25519_pub: [1; 32],
        noise_x25519_pub: [1; 32],
        sealing_x25519_pub: [1; 32],
        revoked: false,
    };
    daemon
        .host(move |tx| crate::mesh::pin_peer(tx, &pin, 1))
        .await
        .expect("host")
        .expect("pin");
}

async fn pin(daemon: &DaemonCore, key: &AttemptKey, binding: &AttemptBinding, wnow: i64) -> bool {
    let (key, binding) = (key.clone(), binding.clone());
    daemon
        .host(move |tx| {
            pin_staged_attempt(tx.sql(), &key, &binding, wnow)
                .map_err(|_| issue(akort_proto::v1::IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("pin tx")
}

#[tokio::test]
async fn a_peer_attempt_stages_only_under_a_live_pin_and_records_its_packs_and_gc_clock() {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akp-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(root.join("state")).expect("state");
    let daemon = open_core(CoreConfig::new(root.join("state"))).expect("daemon");
    let ledger: &dyn AttemptLedger = &*daemon;
    let key = |attempt: &str| AttemptKey {
        dispatch_id: "d1".into(),
        attempt_id: attempt.into(),
        direction: QuarantineDirection::PeerReceive,
    };
    let (a1, a2) = (key("a1"), key("a2"));
    let binding = test_binding("d1");
    let tip = &*"a".repeat(40);
    let packs = vec![format!("pack-{}", "c".repeat(40))];
    use QuarantineState::*;
    for k in [&a1, &a2] {
        assert!(ledger.begin(k, &binding).await.expect("begin"));
        assert!(
            ledger
                .transition(k, Receiving, Verified, Some(tip))
                .await
                .expect("verify")
        );
        assert!(ledger.imported(k, tip, &packs).await.expect("imported"));
    }
    assert!(!ledger.imported(&a1, tip, &packs).await.expect("once"));
    assert_eq!(ledger.packs(&a1).await.expect("packs"), Some(packs.clone()));
    assert!(
        !ledger
            .mark_staged(&a1, tip, &TEST_PIN)
            .await
            .expect("stage"),
        "an unpinned origin cannot stage"
    );
    pin_origin(&daemon, "env-origin").await;
    assert!(
        !ledger.mark_staged(&a1, tip, &[2; 32]).await.expect("stage"),
        "a key other than the live pin cannot stage"
    );
    assert!(
        ledger
            .mark_staged(&a1, tip, &TEST_PIN)
            .await
            .expect("stage")
    );
    let (staged_at, due): (i64, i64) = daemon
        .query_ledger(|sql| {
            Ok(sql.query_row(
                "SELECT staged_at_ms, gc_due_at_ms FROM quarantine_attempts WHERE attempt_id = 'a1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .expect("row");
    assert_eq!(due - staged_at, ttl_ms());
    let mut stale = binding.clone();
    stale.dispatch_fence += 1;
    assert!(
        !pin(&daemon, &a1, &stale, staged_at + 1).await,
        "the exact tuple only"
    );
    assert!(
        !pin(&daemon, &a1, &binding, staged_at + ttl_ms()).await,
        "past the TTL"
    );
    assert!(pin(&daemon, &a1, &binding, staged_at + 1).await);
    assert!(
        pin(&daemon, &a1, &binding, staged_at + 2 * ttl_ms()).await,
        "a replay stays pinned"
    );
    daemon
        .host(|tx| crate::mesh::revoke_peer_pin(tx, "env-origin"))
        .await
        .expect("host")
        .expect("revoke");
    assert!(
        !ledger
            .mark_staged(&a2, tip, &TEST_PIN)
            .await
            .expect("stage"),
        "a revoked origin cannot stage"
    );
    drop(daemon);
    let _ = std::fs::remove_dir_all(&root);
}
