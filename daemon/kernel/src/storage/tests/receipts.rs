use rusqlite::types::Value;

use super::*;

#[test]
fn command_digest_matches_sha256_method_nul_request() {
    use sha2::Digest;

    let got = command_digest("SendRequest", b"payload-bytes");
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"SendRequest\x00payload-bytes");
    assert_eq!(got, hasher.finalize().to_vec());
    assert_ne!(got, command_digest("SendReques", b"tpayload-bytes"));
}

#[test]
fn receipts_require_a_decimal_owner_epoch_and_a_command_digest() {
    let mut conn = Connection::open_in_memory().expect("open memory db");
    migrate_schema(&mut conn).expect("migrate");
    let insert = |request_id: &str, owner_epoch: Value, digest: Option<&[u8]>| {
        conn.execute(
            "INSERT INTO receipts (
                actor, device_id, environment_id, client_request_id, method, request, receipt,
                committed_cursor, owner_epoch, command_digest
             ) VALUES ('a', 'd', 'e', ?1, 'M', X'', X'', 1, ?2, ?3)",
            params![request_id, owner_epoch, digest],
        )
    };
    let digest = Some(b"\x01".as_slice());
    for epoch in ["0", "1", "18446744073709551615"] {
        insert(epoch, Value::Text(epoch.into()), digest).expect("a decimal epoch is stored");
    }
    let bad = [
        "",
        "-1",
        "not-a-u64",
        "01",
        "00",
        "1\0",
        "1\0x",
        "\0",
        "18446744073709551616",
        "99999999999999999999",
        "100000000000000000000",
    ]
    .map(|epoch| Value::Text(epoch.into()));
    for epoch in bad
        .into_iter()
        .chain([Value::Null, Value::Blob(b"12".to_vec())])
    {
        let shown = format!("{epoch:?}");
        let error = insert("bad-epoch", epoch, digest).expect_err(&shown);
        assert!(
            error.to_string().contains("owner_epoch"),
            "{shown}: {error}"
        );
    }
    let error = insert("no-digest", Value::Text("1".into()), None)
        .expect_err("a missing digest is refused");
    assert!(error.to_string().contains("command_digest"), "{error}");
}

#[tokio::test]
async fn a_replay_compares_the_command_digest_and_fails_on_an_epoch_past_u64() {
    let dir = std::env::temp_dir().join(format!("akort-replay-digest-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let store = Store::open(
        OpenOptions {
            state_dir: &dir,
            environment_id: Some("env-digest"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
    .expect("open store");
    store
        .run(|w| {
            let first = CommandEnvelope {
                method: "SendRequest",
                actor: "principal-a".into(),
                sender: crate::identity::ActorKind::Owner,
                device: "device-a".into(),
                request_id: akort_proto::new_request_id(),
                target: Some(v1::Target {
                    environment_id: "env-digest".into(),
                    owner_epoch: 1,
                    ..Default::default()
                }),
                request: b"payload".to_vec(),
                redacted_request: None,
            };
            w.command(&first, |_| Ok(Accepted::completed(1, None)))?;
            let other_request = CommandEnvelope {
                request: b"other payload".to_vec(),
                ..first.clone()
            };
            let other_method = CommandEnvelope {
                method: "SteerRequest",
                ..first.clone()
            };
            for changed in [other_request, other_method] {
                let refused = w.command(&changed, |_| panic!("must not decide again"))?;
                assert_eq!(refused.phase, Some(v1::ReceiptPhase::Rejected as i32));
                assert_eq!(
                    refused.issue.and_then(|issue| issue.code),
                    Some(v1::IssueCode::IdempotencyConflict as i32)
                );
            }
            w.conn.pragma_update(None, "ignore_check_constraints", true)?;
            w.conn.execute(
                "UPDATE receipts SET owner_epoch = '18446744073709551616' WHERE client_request_id = ?1",
                params![first.request_id],
            )?;
            w.conn.pragma_update(None, "ignore_check_constraints", false)?;
            let error = w
                .command(&first, |_| panic!("must not decide again"))
                .expect_err("an epoch past u64 fails the replay");
            assert!(error.to_string().contains("invalid owner_epoch"), "{error}");
            Ok::<_, DaemonError>(())
        })
        .await
        .expect("run")
        .expect("commands");

    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_replay_compares_the_exact_owner_epoch() {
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
        method: "SendRequest",
        actor: "principal-a".into(),
        sender: crate::identity::ActorKind::Owner,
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
        method: "SendRequest",
        actor: "principal-a".into(),
        sender: crate::identity::ActorKind::Owner,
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
        method: "SendRequest",
        actor: "principal-a".into(),
        sender: crate::identity::ActorKind::Owner,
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
        sender: crate::identity::ActorKind::Owner,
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
            method: "SendRequest",
            actor: "principal-shared".into(),
            sender: crate::identity::ActorKind::Owner,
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
        method: "SendRequest",
        actor: "agent-1".into(),
        sender: crate::identity::Actor::agent("token", "agent-1", "coordinator", "m1", 1, 1).kind,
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
