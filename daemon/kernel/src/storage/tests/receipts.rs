use super::*;

#[test]
fn command_digest_matches_sha256_method_nul_request() {
    use sha2::Digest;

    let got = command_digest("QueueRequest", b"payload-bytes");
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"QueueRequest\x00payload-bytes");
    assert_eq!(got, hasher.finalize().to_vec());
    assert_ne!(got, command_digest("QueueReques", b"tpayload-bytes"));
}

#[test]
fn receipts_v6_constraints_and_unknown_prov_index_plan() {
    let mut conn = Connection::open_in_memory().expect("open memory db");
    migrate(&mut conn).expect("apply migrations 1..=7");

    let plan: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT 1 FROM receipts
                 WHERE actor = 'principal-a' AND environment_id = 'env-1' AND client_request_id = 'req-1' AND provenance_unknown = 1
                 LIMIT 1",
            )
            .expect("prepare explain");
        stmt.query_map([], |row| row.get::<_, String>(3))
            .expect("query explain")
            .collect::<Result<_, _>>()
            .expect("collect explain")
    };
    assert!(
        plan.iter()
            .any(|detail| detail.contains("receipts_unknown_prov_idx")),
        "expected query plan to use receipts_unknown_prov_idx, got: {plan:?}"
    );

    let zero_epoch = conn.execute(
        "INSERT INTO receipts (
            actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
            committed_cursor, format_version, owner_epoch, command_digest, legacy_target_id,
            is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
         ) VALUES ('a', 'e', 'r1', 'd1', 'M', '0', X'', X'', 1, 1, 0, X'01', NULL, 0, 0, 0)",
        [],
    );
    assert!(zero_epoch.is_err(), "owner_epoch = 0 must violate CHECK");

    let null_digest_new = conn.execute(
        "INSERT INTO receipts (
            actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
            committed_cursor, format_version, owner_epoch, command_digest, legacy_target_id,
            is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
         ) VALUES ('a', 'e', 'r2', 'd1', 'M', '0', X'', X'', 1, 1, 1, NULL, NULL, 0, 0, 0)",
        [],
    );
    assert!(
        null_digest_new.is_err(),
        "is_legacy_pre_0006 = 0 with NULL command_digest must violate CHECK"
    );

    let bad_raw_epoch = conn.execute(
        "INSERT INTO receipts (
            actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
            committed_cursor, format_version, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id,
            is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
         ) VALUES ('a', 'e', 'r3', 'd1', 'M', '0', X'', X'', 1, 1, 1, 'not-a-u64', X'01', NULL, 0, 0, 0)",
        [],
    );
    assert!(
        bad_raw_epoch.is_err(),
        "non-decimal owner_epoch_raw must violate CHECK"
    );
}

#[test]
fn canonical_legacy_target_distinguishes_target_key_collisions() {
    let injected = v1::Target {
        environment_id: "env-1".into(),
        mission_id: Some("m1;entity=a1".into()),
        entity_id: None,
        owner_epoch: 1,
        ..Default::default()
    };
    let separate = v1::Target {
        environment_id: "env-1".into(),
        mission_id: Some("m1".into()),
        entity_id: Some("a1".into()),
        owner_epoch: 1,
        ..Default::default()
    };
    assert_eq!(
        crate::staging::target_key(&injected),
        crate::staging::target_key(&separate),
        "target_key collides delimiter-injected mission_id with separate fields"
    );
    assert_ne!(
        canonical_legacy_target(Some(&injected)),
        canonical_legacy_target(Some(&separate))
    );

    let empty_mission = v1::Target {
        environment_id: "env-1".into(),
        mission_id: Some(String::new()),
        entity_id: Some("a1".into()),
        owner_epoch: 0,
        ..Default::default()
    };
    let unset_mission = v1::Target {
        environment_id: "env-1".into(),
        mission_id: None,
        entity_id: Some("a1".into()),
        owner_epoch: 0,
        ..Default::default()
    };
    assert_eq!(
        crate::staging::target_key(&empty_mission),
        crate::staging::target_key(&unset_mission)
    );
    assert_ne!(
        canonical_legacy_target(Some(&empty_mission)),
        canonical_legacy_target(Some(&unset_mission))
    );

    let other_env = v1::Target {
        environment_id: "env-2".into(),
        entity_id: Some("a1".into()),
        owner_epoch: 0,
        ..Default::default()
    };
    assert_eq!(
        crate::staging::target_key(&unset_mission),
        crate::staging::target_key(&other_env)
    );
    assert_ne!(
        canonical_legacy_target(Some(&unset_mission)),
        canonical_legacy_target(Some(&other_env))
    );

    assert_ne!(
        canonical_legacy_target(None),
        canonical_legacy_target(Some(&v1::Target::default()))
    );

    let epoch_max = v1::Target {
        owner_epoch: u64::MAX,
        ..separate.clone()
    };
    assert_eq!(
        canonical_legacy_target(Some(&separate)),
        canonical_legacy_target(Some(&epoch_max)),
        "canonical_legacy_target zeroes owner_epoch before encoding"
    );
}

#[tokio::test]
async fn post_0006_replay_enforces_exact_raw_epoch_without_zero_to_one_normalization() {
    let dir = std::env::temp_dir().join(format!("akort-epoch-exact-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-epoch"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");

    let rid_one = akort_proto::new_request_id();
    let target_one = v1::Target {
        environment_id: "env-epoch".into(),
        entity_id: Some("agent-1".into()),
        owner_epoch: 1,
        ..Default::default()
    };
    let env_one = CommandEnvelope {
        method: "QueueRequest",
        actor: "principal-a".into(),
        device: "device-a".into(),
        request_id: rid_one.clone(),
        target: Some(target_one.clone()),
        request: b"payload-epoch-1".to_vec(),
        redacted_request: None,
    };
    let committed_one = store
        .run({
            let env = env_one.clone();
            move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
        })
        .await
        .expect("run")
        .expect("commit epoch 1");
    let replay_one = store
        .run({
            let env = env_one.clone();
            move |w| w.command(&env, |_| panic!("must replay"))
        })
        .await
        .expect("run")
        .expect("replay epoch 1");
    assert_eq!(replay_one, committed_one);

    let retry_zero_on_one = CommandEnvelope {
        target: Some(v1::Target {
            owner_epoch: 0,
            ..target_one.clone()
        }),
        request: b"different-request-bytes-because-target-changed".to_vec(),
        ..env_one.clone()
    };
    let rejected_zero = store
        .run(move |w| w.command(&retry_zero_on_one, |_| panic!("must reject")))
        .await
        .expect("run")
        .expect("reject epoch 0 on epoch 1 row");
    assert_eq!(rejected_zero.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        rejected_zero.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    assert_eq!(
        rejected_zero
            .issue
            .as_ref()
            .and_then(|i| i.current_revision),
        Some(1)
    );

    let rid_zero = akort_proto::new_request_id();
    let target_zero = v1::Target {
        environment_id: "env-epoch".into(),
        entity_id: Some("agent-1".into()),
        owner_epoch: 0,
        ..Default::default()
    };
    let env_zero = CommandEnvelope {
        method: "QueueRequest",
        actor: "principal-a".into(),
        device: "device-a".into(),
        request_id: rid_zero.clone(),
        target: Some(target_zero.clone()),
        request: b"payload-epoch-0".to_vec(),
        redacted_request: None,
    };
    let committed_zero = store
        .run({
            let env = env_zero.clone();
            move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
        })
        .await
        .expect("run")
        .expect("commit epoch 0");
    let replay_zero = store
        .run({
            let env = env_zero.clone();
            move |w| w.command(&env, |_| panic!("must replay"))
        })
        .await
        .expect("run")
        .expect("replay epoch 0");
    assert_eq!(replay_zero, committed_zero);

    let retry_one_on_zero = CommandEnvelope {
        target: Some(v1::Target {
            owner_epoch: 1,
            ..target_zero.clone()
        }),
        ..env_zero.clone()
    };
    let rejected_one = store
        .run(move |w| w.command(&retry_one_on_zero, |_| panic!("must reject")))
        .await
        .expect("run")
        .expect("reject epoch 1 on epoch 0 row");
    assert_eq!(rejected_one.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        rejected_one.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    assert_eq!(
        rejected_one.issue.as_ref().and_then(|i| i.current_revision),
        Some(0)
    );

    let rid_max = akort_proto::new_request_id();
    let target_max = v1::Target {
        environment_id: "env-epoch".into(),
        entity_id: Some("agent-1".into()),
        owner_epoch: u64::MAX,
        ..Default::default()
    };
    let env_max = CommandEnvelope {
        method: "QueueRequest",
        actor: "principal-a".into(),
        device: "device-a".into(),
        request_id: rid_max,
        target: Some(target_max.clone()),
        request: b"payload-epoch-max".to_vec(),
        redacted_request: None,
    };
    let committed_max = store
        .run({
            let env = env_max.clone();
            move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
        })
        .await
        .expect("run")
        .expect("commit u64::MAX");
    let replay_max = store
        .run({
            let env = env_max.clone();
            move |w| w.command(&env, |_| panic!("must replay"))
        })
        .await
        .expect("run")
        .expect("replay u64::MAX");
    assert_eq!(replay_max, committed_max);

    let retry_clamped = CommandEnvelope {
        target: Some(v1::Target {
            owner_epoch: i64::MAX as u64,
            ..target_max
        }),
        ..env_max
    };
    let rejected_clamped = store
        .run(move |w| w.command(&retry_clamped, |_| panic!("must reject")))
        .await
        .expect("run")
        .expect("reject i64::MAX on u64::MAX row");
    assert_eq!(
        rejected_clamped.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(
        rejected_clamped.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    assert_eq!(
        rejected_clamped
            .issue
            .as_ref()
            .and_then(|i| i.current_revision),
        Some(u64::MAX)
    );

    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_accepted_receipt_replays_with_its_issue() {
    let dir = std::env::temp_dir().join(format!("akort-accepted-issue-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-issue"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");

    let request_id = akort_proto::new_request_id();
    let envelope = || CommandEnvelope {
        method: "RunReadyRequest",
        actor: "principal".into(),
        device: "device".into(),
        request_id: request_id.clone(),
        target: Some(v1::Target {
            environment_id: "env-issue".into(),
            owner_epoch: 1,
            ..Default::default()
        }),
        request: b"payload".to_vec(),
        redacted_request: None,
    };
    let blockers = v1::Ref {
        kind: "design_verification_budget".into(),
        id: "n1,n2".into(),
        ..Default::default()
    };
    let issue = crate::error::gate_blocked(blockers, 2).into_issue();
    let accepted = Accepted::intent(3, None).with_issue(issue.clone());
    let first_envelope = envelope();
    let first = store
        .run(move |w| w.command(&first_envelope, |_| Ok(accepted)))
        .await
        .expect("run")
        .expect("command");
    assert_eq!(first.phase, Some(v1::ReceiptPhase::Accepted as i32));
    assert_eq!(first.revision, 3);
    assert_eq!(first.issue, Some(issue));

    let again = envelope();
    let replayed = store
        .run(move |w| w.command(&again, |_| panic!("a replay must not decide again")))
        .await
        .expect("run")
        .expect("command");
    assert_eq!(replayed, first);

    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn settle_receipt_scopes_updates_to_device_pk() {
    let dir = std::env::temp_dir().join(format!("akort-settle-device-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-settle"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");

    let req_id = akort_proto::new_request_id();
    let target = v1::Target {
        environment_id: "env-settle".into(),
        owner_epoch: 1,
        ..Default::default()
    };
    for dev in ["device-a", "device-b"] {
        let env = CommandEnvelope {
            method: "QueueRequest",
            actor: "principal-shared".into(),
            device: dev.into(),
            request_id: req_id.clone(),
            target: Some(target.clone()),
            request: format!("payload-{dev}").into_bytes(),
            redacted_request: None,
        };
        let receipt = store
            .run(move |w| w.command(&env, |_| Ok(Accepted::intent(1, None))))
            .await
            .expect("run")
            .expect("command");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Accepted as i32));
    }

    let settle_rid = req_id.clone();
    let settle_target = target.clone();
    store
        .run(move |w| {
            w.internal(move |tx| {
                tx.settle_receipt(
                    "principal-shared",
                    "",
                    v1::Receipt {
                        client_request_id: settle_rid.clone(),
                        target: Some(settle_target.clone()),
                        phase: Some(v1::ReceiptPhase::Failed as i32),
                        ..Default::default()
                    },
                );
                tx.settle_receipt(
                    "",
                    "device-b",
                    v1::Receipt {
                        client_request_id: settle_rid.clone(),
                        target: Some(settle_target.clone()),
                        phase: Some(v1::ReceiptPhase::Failed as i32),
                        ..Default::default()
                    },
                );
                tx.settle_receipt(
                    "principal-shared",
                    "device-a",
                    v1::Receipt {
                        client_request_id: settle_rid,
                        target: Some(settle_target),
                        phase: Some(v1::ReceiptPhase::Completed as i32),
                        revision: 2,
                        ..Default::default()
                    },
                );
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("internal")
        .expect("ok");

    let rid_a = req_id.clone();
    let rec_a = store
        .read_sql(move |c| lookup_receipt(c, "principal-shared", "device-a", "env-settle", &rid_a))
        .await
        .expect("lookup a")
        .expect("present a");
    let rid_b = req_id.clone();
    let rec_b = store
        .read_sql(move |c| lookup_receipt(c, "principal-shared", "device-b", "env-settle", &rid_b))
        .await
        .expect("lookup b")
        .expect("present b");
    assert_eq!(rec_a.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(rec_b.phase, Some(v1::ReceiptPhase::Accepted as i32));

    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resolve_legacy_receipt_device_enforces_unique_known_legacy_row() {
    let dir = std::env::temp_dir().join(format!("akort-resolve-legacy-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-legacy"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");

    let insert_row = |tx: &Tx,
                      actor: &str,
                      device_id: &str,
                      req_id: &str,
                      is_legacy: i64,
                      prov_unknown: i64| {
        let cmd_digest = (is_legacy == 0).then(|| vec![1u8; 32]);
        tx.sql
            .execute(
                "INSERT INTO receipts (
                    actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                    committed_cursor, format_version, owner_epoch, owner_epoch_raw, command_digest,
                    legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
                 ) VALUES (?1, 'env-legacy', ?2, ?3, 'SteerRequest', 'd', X'', X'', 1, 1, 1, '1', ?4, 'none', ?5, 0, ?6)",
                params![actor, req_id, device_id, cmd_digest, is_legacy, prov_unknown],
            )
            .expect("insert receipt row");
    };

    store
        .run(move |w| {
            w.internal(move |tx| {
                insert_row(tx, "principal-a", "device-legacy", "rid-unique", 1, 0);
                insert_row(tx, "principal-a", "device-post", "rid-unique", 0, 0);
                insert_row(tx, "principal-a", "device-post-only", "rid-post-only", 0, 0);
                insert_row(tx, "principal-a", "", "rid-unknown", 1, 1);
                insert_row(
                    tx,
                    "principal-a",
                    "device-marked-unknown",
                    "rid-unknown-nonempty",
                    1,
                    1,
                );
                insert_row(tx, "principal-a", "device-1", "rid-ambiguous", 1, 0);
                insert_row(tx, "principal-a", "device-2", "rid-ambiguous", 1, 0);

                assert_eq!(
                    tx.resolve_legacy_receipt_device("principal-a", "rid-unique")
                        .expect("resolve unique"),
                    Some("device-legacy".to_owned())
                );
                assert_eq!(
                    tx.resolve_legacy_receipt_device("principal-a", "rid-post-only")
                        .expect("post-0006 must not match"),
                    None
                );
                assert_eq!(
                    tx.resolve_legacy_receipt_device("principal-a", "rid-unknown")
                        .expect("unknown provenance empty must not match"),
                    None
                );
                assert_eq!(
                    tx.resolve_legacy_receipt_device("principal-a", "rid-unknown-nonempty")
                        .expect("unknown provenance non-empty must not match"),
                    None
                );
                assert_eq!(
                    tx.resolve_legacy_receipt_device("principal-a", "rid-ambiguous")
                        .expect("ambiguous multi-row must not match"),
                    None
                );
                assert_eq!(
                    tx.resolve_legacy_receipt_device("", "rid-unique")
                        .expect("empty actor"),
                    None
                );
                assert_eq!(
                    tx.resolve_legacy_receipt_device("principal-a", "")
                        .expect("empty request id"),
                    None
                );
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("internal")
        .expect("ok");

    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn command_with_guard_runs_before_replay_and_rolls_back_on_error() {
    let dir = std::env::temp_dir().join(format!("akort-pre-replay-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-guard"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");

    let req_id = akort_proto::new_request_id();
    let env = CommandEnvelope {
        method: "QueueRequest",
        actor: "agent-1".into(),
        device: "agent:agent-1".into(),
        request_id: req_id.clone(),
        target: Some(v1::Target {
            environment_id: "env-guard".into(),
            owner_epoch: 1,
            ..Default::default()
        }),
        request: b"guarded-payload".to_vec(),
        redacted_request: None,
    };
    let committed = store
        .run({
            let env = env.clone();
            move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
        })
        .await
        .expect("run")
        .expect("commit");
    let head_after_commit = store.head();

    let denied_replay = store
        .run({
            let env = env.clone();
            move |w| {
                w.command_with_guard(
                    &env,
                    Some(Box::new(|_conn, _state| {
                        Err(tonic::Status::permission_denied("token revoked"))
                    })),
                    |_| panic!("decide must not run when guard fails"),
                )
            }
        })
        .await
        .expect("run")
        .expect("storage ok");
    assert_eq!(
        denied_replay
            .expect_err("guard must block replay of existing receipt")
            .code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(store.head(), head_after_commit);

    let allowed_replay = store
        .run({
            let env = env.clone();
            let rid_check = req_id.clone();
            move |w| {
                w.command_with_guard(
                    &env,
                    Some(Box::new(move |conn, state| {
                        let seen: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM receipts WHERE client_request_id = ?1",
                                params![rid_check],
                                |row| row.get(0),
                            )
                            .expect("query inside immediate tx");
                        assert_eq!(seen, 1);
                        assert_eq!(state.tables.agents.len(), 0);
                        Ok(())
                    })),
                    |_| panic!("decide must not run on replay"),
                )
            }
        })
        .await
        .expect("run")
        .expect("storage ok")
        .expect("guard ok");
    assert_eq!(allowed_replay, committed);
    assert_eq!(store.head(), head_after_commit);

    let fresh_rid = akort_proto::new_request_id();
    let fresh_env = CommandEnvelope {
        request_id: fresh_rid.clone(),
        ..env
    };
    let denied_fresh = store
        .run(move |w| {
            w.command_with_guard(
                &fresh_env,
                Some(Box::new(|_conn, _state| {
                    Err(tonic::Status::permission_denied("fence stale"))
                })),
                |_| panic!("decide must not run on fresh denied command"),
            )
        })
        .await
        .expect("run")
        .expect("storage ok");
    assert_eq!(
        denied_fresh.expect_err("fresh command denied").code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(store.head(), head_after_commit);
    let absent = store
        .read_sql(move |c| lookup_receipt(c, "agent-1", "agent:agent-1", "env-guard", &fresh_rid))
        .await
        .expect("lookup");
    assert_eq!(absent, None);

    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
