use akort_proto::v1::{self, IssueCode};

use super::test_support::*;
use super::*;
use crate::daemon::Actor;
use crate::error::issue;
use crate::harness::update_role;
use crate::staging::{STAGED_BATCH_KIND, digest as staged_digest};
use crate::storage::Accepted;
use crate::tokens::MAX_SECTION_BYTES;

#[tokio::test]
async fn update_role_validates_key_bounds_and_capability_narrowing() {
    let (daemon, dir) = temp_daemon();
    let env = daemon.environment_id().to_owned();

    let bad_key = daemon
        .host({
            let env = env.clone();
            move |tx| {
                update_role(
                    tx,
                    &v1::UpdateRoleRequest {
                        meta: cmd_meta(&env, "not_a_real_role", 0),
                        config_ref: Some(v1::Ref {
                            kind: "role_configs".into(),
                            id: "not_a_real_role".into(),
                            ..Default::default()
                        }),
                    },
                )
            }
        })
        .await
        .expect("host");
    assert_eq!(
        bad_key.unwrap_err().code(),
        Some(IssueCode::InvalidArgument)
    );

    let stage_cfg = |batch_id: &str, cfg: &RoleConfigOverride| -> v1::StageBatchRequest {
        let bytes = serde_json::to_vec(cfg).expect("json");
        v1::StageBatchRequest {
            meta: cmd_meta(&env, "implementer", 0),
            batch_id: batch_id.to_owned(),
            purpose: Some(v1::StagePurpose::Config as i32),
            ordinal: 0,
            chunk: bytes.clone(),
            final_chunk: true,
            digest: staged_digest(&bytes),
        }
    };

    let widen_cfg = RoleConfigOverride {
        allowed_builtin_tools: Some(vec!["plan_compact".into()]),
        ..Default::default()
    };
    let widen_stage = daemon
        .submit(&Actor::owner(), stage_cfg("role-widen", &widen_cfg))
        .await
        .expect("stage widen");
    let widen_ref = widen_stage.result.expect("staged ref");
    let widen_res = daemon
        .host({
            let env = env.clone();
            move |tx| {
                tx.actor = "owner";
                update_role(
                    tx,
                    &v1::UpdateRoleRequest {
                        meta: cmd_meta(&env, "implementer", 0),
                        config_ref: Some(widen_ref),
                    },
                )
            }
        })
        .await
        .expect("host widen");
    assert_eq!(
        widen_res.unwrap_err().code(),
        Some(IssueCode::PermissionDenied)
    );

    let oversize_cfg = RoleConfigOverride {
        instruction_append: Some("x".repeat(MAX_SECTION_BYTES + 1)),
        ..Default::default()
    };
    let oversize_stage = daemon
        .submit(&Actor::owner(), stage_cfg("role-oversize", &oversize_cfg))
        .await
        .expect("stage oversize");
    let oversize_ref = oversize_stage.result.expect("oversize ref");
    let oversize_res = daemon
        .host({
            let env = env.clone();
            move |tx| {
                tx.actor = "owner";
                update_role(
                    tx,
                    &v1::UpdateRoleRequest {
                        meta: cmd_meta(&env, "implementer", 0),
                        config_ref: Some(oversize_ref),
                    },
                )
            }
        })
        .await
        .expect("host oversize");
    assert_eq!(
        oversize_res.unwrap_err().code(),
        Some(IssueCode::InvalidArgument)
    );

    let valid_cfg = RoleConfigOverride {
        label: Some("Implementer (Scoped)".into()),
        instruction_append: Some("Keep diffs minimal and focused.".into()),
        allowed_builtin_tools: Some(vec!["plan_read".into(), "stage_update".into()]),
        allowed_external_mcp_servers: Some(vec!["github".into()]),
        max_external_tools: Some(4),
        max_external_schema_tokens: Some(800),
        base_role: None,
    };
    let valid_stage = daemon
        .submit(&Actor::owner(), stage_cfg("role-valid", &valid_cfg))
        .await
        .expect("stage valid");
    let valid_ref = valid_stage.result.expect("valid ref");
    let applied = daemon
        .host({
            let env = env.clone();
            move |tx| {
                tx.actor = "owner";
                update_role(
                    tx,
                    &v1::UpdateRoleRequest {
                        meta: cmd_meta(&env, "implementer", 0),
                        config_ref: Some(valid_ref),
                    },
                )
            }
        })
        .await
        .expect("host valid")
        .expect("accepted");
    assert_eq!(applied.revision, 1);

    let role = daemon
        .read(|s| s.get::<v1::Role>("implementer").cloned())
        .expect("role row");
    assert_eq!(role.label, "Implementer (Scoped)");
    let stored = read_role_config(&daemon, "implementer")
        .await
        .expect("read role config");
    assert_eq!(stored, Some(valid_cfg));

    drop(daemon);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn stage_batch_receipts_redact_the_chunk_but_keep_idempotency() {
    let (daemon, dir) = temp_daemon();
    let body = b"hello staged body".to_vec();
    let request = v1::StageBatchRequest {
        meta: cmd_meta(daemon.environment_id(), "thread-x", 0),
        batch_id: "redact-retry".into(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        chunk: body.clone(),
        final_chunk: true,
        digest: staged_digest(&body),
    };
    let request_id = request
        .meta
        .as_ref()
        .expect("meta")
        .client_request_id
        .clone();
    let first = daemon
        .submit(&Actor::owner(), request.clone())
        .await
        .expect("first stage");
    assert_eq!(first.phase, Some(v1::ReceiptPhase::Completed as i32));
    let retry = daemon
        .submit(&Actor::owner(), request.clone())
        .await
        .expect("identical retry");
    assert_eq!(
        retry, first,
        "an identical retry replays the stored receipt"
    );

    let raw_in_receipts: i64 = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM receipts WHERE instr(request, CAST('hello staged body' AS BLOB)) > 0",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("query receipts");
    assert_eq!(
        raw_in_receipts, 0,
        "receipts.request stores only the chunk digest"
    );

    let original = prost::Message::encode_to_vec(&request);
    let (digest, command_digest): (String, Vec<u8>) = daemon
        .query_ledger({
            let request_id = request_id.clone();
            move |conn| {
                Ok(conn.query_row(
                    "SELECT digest, command_digest FROM receipts WHERE client_request_id = ?1",
                    [request_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            }
        })
        .await
        .expect("read digests");
    assert_eq!(
        digest,
        crate::clock::digest_hex(&[b"StageBatchRequest", &original]),
        "digest covers the original request bytes, as before redaction existed"
    );
    assert_eq!(
        command_digest,
        crate::storage::command_digest("StageBatchRequest", &original)
    );

    daemon
        .host({
            let request_id = request_id.clone();
            move |tx| {
                tx.sql
                    .execute(
                        "UPDATE receipts SET request = ?1 WHERE client_request_id = ?2",
                        rusqlite::params![original, request_id],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                Ok(())
            }
        })
        .await
        .expect("host")
        .expect("rewrite as a pre-redaction receipt");
    let after_upgrade = daemon
        .submit(&Actor::owner(), request.clone())
        .await
        .expect("retry against a pre-upgrade receipt");
    assert_eq!(
        after_upgrade, first,
        "a pre-upgrade receipt replays, never IDEMPOTENCY_CONFLICT"
    );

    let mut changed = request;
    changed.chunk = b"different staged body".to_vec();
    changed.digest = staged_digest(&changed.chunk);
    let conflict = daemon
        .submit(&Actor::owner(), changed)
        .await
        .expect("changed retry");
    assert_eq!(
        conflict.issue.and_then(|issue| issue.code),
        Some(IssueCode::IdempotencyConflict as i32)
    );

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn update_role_accepts_a_multi_chunk_staged_config() {
    let (daemon, dir) = temp_daemon();
    let env = daemon.environment_id().to_owned();
    let cfg = RoleConfigOverride {
        label: Some("Implementer (Chunked)".into()),
        instruction_append: Some("Split across two staged chunks.".into()),
        ..Default::default()
    };
    let bytes = serde_json::to_vec(&cfg).expect("json");
    let (head, tail) = bytes.split_at(bytes.len() / 2);
    let mut staged = None;
    for (ordinal, chunk) in [head, tail].into_iter().enumerate() {
        let receipt = daemon
            .submit(
                &Actor::owner(),
                v1::StageBatchRequest {
                    meta: cmd_meta(&env, "implementer", 0),
                    batch_id: "role-chunked".into(),
                    purpose: Some(v1::StagePurpose::Config as i32),
                    ordinal: ordinal as u64,
                    chunk: chunk.to_vec(),
                    final_chunk: ordinal == 1,
                    digest: staged_digest(&bytes),
                },
            )
            .await
            .expect("stage chunk");
        assert_ne!(
            receipt.phase,
            Some(v1::ReceiptPhase::Rejected as i32),
            "{receipt:?}"
        );
        staged = receipt.result;
    }
    let applied = daemon
        .submit(
            &Actor::owner(),
            v1::UpdateRoleRequest {
                meta: cmd_meta(&env, "implementer", 0),
                config_ref: staged,
            },
        )
        .await
        .expect("update role");
    assert_eq!(
        applied.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{applied:?}"
    );
    assert_eq!(
        read_role_config(&daemon, "implementer")
            .await
            .expect("read"),
        Some(cfg)
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn pre_upgrade_set_mcp_server_receipt_replays_on_identical_retry() {
    use crate::daemon::Command;
    use v1::McpServerAction as A;

    let (daemon, dir) = temp_daemon();
    let env = daemon.environment_id().to_owned();
    let legacy = v1::SetMcpServerRequest {
        config_ref: Some(v1::Ref {
            kind: STAGED_BATCH_KIND.into(),
            id: "mcp-legacy-batch".into(),
            ..Default::default()
        }),
        ..set_request(&env, "legacy", A::Add, None)
    };
    let meta = legacy.meta.clone().expect("meta");
    let owner = Actor::owner();
    let envelope = crate::storage::CommandEnvelope {
        method: v1::SetMcpServerRequest::METHOD,
        actor: owner.principal.clone(),
        device: owner.device.clone(),
        request_id: meta.client_request_id.clone(),
        target: meta.target.clone(),
        request: legacy.idempotency_bytes(),
        redacted_request: None,
    };
    let committed = daemon
        .store
        .run(move |writer| {
            writer.command(&envelope, |tx| {
                let result = Some(tx.make_ref("mcp_servers", "legacy", 1));
                Ok(Accepted::completed(1, result))
            })
        })
        .await
        .expect("run")
        .expect("pre-upgrade commit");
    assert_eq!(committed.phase, Some(v1::ReceiptPhase::Completed as i32));

    let retried = daemon
        .submit(&owner, legacy.clone())
        .await
        .expect("a pre-upgrade retry returns its stored receipt, not INVALID_ARGUMENT");
    assert_eq!(retried, committed);

    let fresh = v1::SetMcpServerRequest {
        meta: cmd_meta(&env, "legacy", 0),
        ..legacy
    };
    let refused = daemon
        .submit(&owner, fresh)
        .await
        .expect_err("a fresh config_ref mutation is still refused");
    assert!(refused.message().starts_with("config_ref:"), "{refused:?}");

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
