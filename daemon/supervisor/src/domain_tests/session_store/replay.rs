use akort_daemon_kernel::imported_threads::{CopiedSession, CopiedThread, write_origin};
use akort_daemon_mission::harness::session_store::test_support::{
    MIGRATION_REPLAY_MAX_BYTES, MIGRATION_REPLAY_MAX_TOKENS,
};
use akort_daemon_mission::harness::session_store::*;
use akort_proto::v1;
use akort_providers::pool::{ReplayRole, SessionKey, TurnAttempt};
use rusqlite::params;

use super::{apply, delivery_rig};
use crate::daemon::AkortDaemon;
use crate::daemon::test_support::*;
use crate::domain_tests::open_at as open;
use crate::handoff::{self, TRANSCRIPT_ARTIFACT_PREFIX};
use crate::session::require;
use crate::storage::Tx;

/// Seeds an owner-staged long message the transcript truncated, plus a pending handoff packet for `k`.
async fn seed_long_owner_message(daemon: &AkortDaemon, k: &SessionKey, body: String) {
    let k = k.clone();
    apply(daemon, move |tx| {
        let thread_id = "thread-a1".to_owned();
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", &k.agent_id, 1)),
            thread_id: thread_id.clone(),
            ..Default::default()
        });
        let target = v1::Target {
            environment_id: tx.env.to_owned(),
            thread_id: Some(thread_id.clone()),
            entity_id: Some(k.agent_id.clone()),
            ..Default::default()
        };
        let staged = crate::state::StagedBinding {
            principal_id: "owner-device".into(),
            environment_id: tx.env.to_owned(),
            target_key: akort_daemon_kernel::staging::target_key(&target),
        };
        tx.internal()
            .staged_bindings
            .insert("batch-1".into(), staged);
        tx.sql.execute(
            "INSERT INTO staged_batches (batch_id, purpose, digest, body, sealed_cursor, sealed_at_ms) VALUES ('batch-1', ?1, ?2, ?3, 1, 1)",
            params![
                v1::StagePurpose::MessageBody as i32,
                akort_daemon_kernel::staging::digest(body.as_bytes()),
                body.as_bytes()
            ],
        )?;
        let continuation = tx.make_ref(akort_daemon_kernel::staging::STAGED_BATCH_KIND, "batch-1", 1);
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "item-1", 1)),
            thread_id: thread_id.clone(),
            ordinal: 1,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                text: body[..64].to_owned(),
                continuation_ref: Some(continuation),
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                ..Default::default()
            })),
            ..Default::default()
        });
        tx.sql.execute(
            "INSERT INTO handoff_packets (packet_id, thread_id, from_generation, to_generation, covered_from, covered_to, artifact_ref) VALUES (?1, ?2, 1, 2, 1, 1, ?3)",
            params![
                format!("{}1", handoff::packet_prefix(&k)),
                thread_id,
                format!("{TRANSCRIPT_ARTIFACT_PREFIX}{thread_id}")
            ],
        )?;
        put_handle(tx, &handle(&k, HandleState::Warm))
    })
    .await
    .unwrap();
}

fn next_turn() -> TurnAttempt {
    TurnAttempt {
        intent_key: "i".into(),
        turn_id: "turn-next".into(),
        turn_generation: 1,
    }
}

#[tokio::test]
async fn replay_reads_an_owner_staged_body_above_the_inline_limit_as_host() {
    let dir = TempDir::new("store-replay-long");
    let daemon = open(&dir, clock());
    let k = key("a1", "claude", "acct");
    let body = "x".repeat(64 * 1024 + 10);
    seed_long_owner_message(&daemon, &k, body.clone()).await;
    let kk = k.clone();
    let replay = apply(&daemon, move |tx| pending_replay(tx, &kk, &next_turn()))
        .await
        .unwrap()
        .expect("pending");
    assert_eq!(replay.messages.len(), 1);
    assert_eq!(replay.messages[0].text, body);
    assert_eq!(replay.messages[0].role, ReplayRole::Owner);

    apply(&daemon, |tx| {
        tx.sql
            .execute("UPDATE staged_batches SET body = X'00'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(matches!(
        apply(&daemon, move |tx| pending_replay(tx, &k, &next_turn())).await,
        Err(StoreError::Corrupt(_))
    ));
}

fn text_item(
    thread_id: &str,
    ordinal: u64,
    turn_id: &str,
    role: v1::TranscriptSpeakerRole,
    text: &str,
) -> v1::TranscriptItem {
    v1::TranscriptItem {
        thread_id: thread_id.into(),
        ordinal,
        turn_id: turn_id.into(),
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            text: text.into(),
            author_role: Some(role as i32),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[tokio::test]
async fn transcript_replay_honours_bounds_and_skips_undelivered_wakes() {
    let dir = TempDir::new("store-transcript-replay");
    let daemon = open(&dir, clock());
    let k = key("a1", "claude", "acct");
    apply(&daemon, |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "a1", 1)),
            thread_id: "th".into(),
            ..Default::default()
        });
        use v1::TranscriptSpeakerRole::*;
        let items = [
            text_item("th", 1, "t1", TranscriptSpeakerOwner, "before"),
            text_item("th", 2, "t1", TranscriptSpeakerAgent, "first"),
            text_item("th", 3, "", TranscriptSpeakerSystem, "undelivered wake"),
            text_item("th", 4, "t2", TranscriptSpeakerSystem, "delivered notice"),
            text_item("th", 5, "t2", TranscriptSpeakerOwner, "last"),
            text_item("th", 6, "t3", TranscriptSpeakerAgent, "after"),
            text_item("other", 3, "t1", TranscriptSpeakerAgent, "other thread"),
        ];
        for (i, mut item) in items.into_iter().enumerate() {
            item.r#ref = Some(tx.make_ref("transcript", &format!("item-{i}"), 1));
            tx.put(item);
        }
        Ok(())
    })
    .await
    .unwrap();
    let replay = apply(&daemon, move |tx| transcript_replay(tx, &k, 2, 5))
        .await
        .unwrap();
    let got: Vec<(i64, &str)> = replay
        .iter()
        .map(|m| (m.ordinal, m.text.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![(2, "first"), (4, "delivered notice"), (5, "last")]
    );
    assert_eq!(replay[2].role, ReplayRole::Owner);
}

#[tokio::test]
async fn migrated_thread_meta_round_trips_and_deletes() {
    let dir = TempDir::new("store-migrated-meta");
    let daemon = open(&dir, clock());
    let meta = MigratedThreadMeta {
        source_flavor: "t3code".into(),
        source_thread_id: "thread-abc".into(),
        source_provider: Some("claudeAgent".into()),
        source_model: Some("claude-sonnet".into()),
        native_session_id: Some("sess-42".into()),
        imported_through_ordinal: 12,
    };
    let meta_write = meta.clone();
    apply(&daemon, move |tx| {
        assert_eq!(read_migrated_thread_meta(tx.sql(), "agent-9"), None);
        write_migrated_thread_meta(tx.sql(), "agent-9", &meta_write)?;
        assert_eq!(
            read_migrated_thread_meta(tx.sql(), "agent-9"),
            Some(MigratedThreadMeta {
                source_provider: Some("claude".into()),
                ..meta_write
            })
        );
        delete_migrated_thread_meta(tx.sql(), "agent-9")?;
        assert_eq!(read_migrated_thread_meta(tx.sql(), "agent-9"), None);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ordinal_zero_is_the_session_the_replay_header_names() {
    let dir = TempDir::new("store-migrated-sessions");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    delivery_rig(&daemon, &k).await;
    apply(&daemon, move |tx| {
        for (ordinal, turn_id) in [(1, "mig-1"), (2, "turn-new-1")] {
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &format!("tx-{ordinal}"), 1)),
                thread_id: "th".into(),
                turn_id: turn_id.into(),
                ordinal,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "u".into(),
                    text: "Carry on".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
        }
        let session = |session_id| CopiedSession {
            provider: Some("codex"),
            session_id,
        };
        let thread = CopiedThread {
            source: "t3_code",
            thread_id: "src-thread-1",
            provider: Some("codex"),
            model: None,
            imported_through: 1,
            sessions: &[session("session-in-use"), session("session-before")],
        };
        write_origin(tx.sql(), "a1", &thread)?;
        Ok(())
    })
    .await
    .unwrap();
    let attempt = TurnAttempt {
        intent_key: "send-1".into(),
        turn_id: "turn-new-1".into(),
        turn_generation: 1,
    };
    let delivery = apply(&daemon, move |tx| prepare_delivery(tx, &k, &attempt))
        .await
        .unwrap();
    let replay = delivery.replay.expect("replay");
    let header = replay.summary.expect("header");
    assert!(header.contains("native session session-in-use"), "{header}");
    assert!(!header.contains("session-before"), "{header}");
}

#[tokio::test]
async fn migrated_continuation_replays_once_on_first_delivery_and_stays_bounded() {
    let dir = TempDir::new("store-migrated-replay");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    delivery_rig(&daemon, &k).await;

    let put_text =
        |tx: &mut Tx, ordinal: u64, turn_id: &str, role: v1::TranscriptSpeakerRole, text: &str| {
            let id = format!("tx-{ordinal}");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &id, 1)),
                thread_id: "th".into(),
                turn_id: turn_id.into(),
                ordinal,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "u".into(),
                    text: text.into(),
                    author_role: Some(role as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
        };

    apply(&daemon, move |tx| {
        put_text(
            tx,
            1,
            "mig-1",
            v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
            "Please refactor the parser",
        );
        put_text(
            tx,
            2,
            "mig-1",
            v1::TranscriptSpeakerRole::TranscriptSpeakerAgent,
            "Refactored tokenizer and AST nodes.",
        );
        put_text(
            tx,
            3,
            "turn-new-1",
            v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
            "Now add unit tests",
        );
        write_migrated_thread_meta(
            tx.sql(),
            "a1",
            &MigratedThreadMeta {
                source_flavor: "t3code".into(),
                source_thread_id: "src-thread-1".into(),
                source_provider: Some("codex".into()),
                source_model: Some("gpt-5".into()),
                native_session_id: Some("native-99".into()),
                imported_through_ordinal: 2,
            },
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let attempt1 = TurnAttempt {
        intent_key: "send-1".into(),
        turn_id: "turn-new-1".into(),
        turn_generation: 1,
    };
    let first = apply(&daemon, {
        let k = k.clone();
        let attempt1 = attempt1.clone();
        move |tx| prepare_delivery(tx, &k, &attempt1)
    })
    .await
    .unwrap();
    assert!(first.is_migration_continuation);
    assert_eq!(first.delivered_through, 3);
    let replay = first.replay.expect("migrated continuation replay");
    assert_eq!(replay.covered_from, 1);
    assert_eq!(replay.covered_to, 2);
    let summary = replay.summary.as_deref().expect("provenance header");
    assert!(summary.contains("Migrated from t3code (thread src-thread-1)"));
    assert!(summary.contains("native-99"));
    assert_eq!(replay.messages.len(), 2);
    assert_eq!(replay.messages[0].text, "Please refactor the parser");
    assert_eq!(
        replay.messages[1].text,
        "Refactored tokenizer and AST nodes."
    );

    apply(&daemon, {
        let k = k.clone();
        move |tx| {
            let handle = require(tx.sql, &k)?;
            commit_turn_accepted(tx, &k, handle.session_gen, first.delivered_through)?;
            put_text(
                tx,
                4,
                "turn-new-2",
                v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                "Follow-up turn",
            );
            Ok(())
        }
    })
    .await
    .unwrap();

    let attempt2 = TurnAttempt {
        intent_key: "send-2".into(),
        turn_id: "turn-new-2".into(),
        turn_generation: 2,
    };
    let second = apply(&daemon, {
        let k = k.clone();
        move |tx| prepare_delivery(tx, &k, &attempt2)
    })
    .await
    .unwrap();
    assert!(!second.is_migration_continuation);
    assert_eq!(second.replay, None);
}

#[tokio::test]
async fn migrated_continuation_caps_large_transcripts_to_token_and_byte_budgets() {
    let dir = TempDir::new("store-migrated-budget");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    delivery_rig(&daemon, &k).await;

    apply(&daemon, |tx| {
        for idx in 1..=80u64 {
            let role = if idx % 2 == 1 {
                v1::TranscriptSpeakerRole::TranscriptSpeakerOwner
            } else {
                v1::TranscriptSpeakerRole::TranscriptSpeakerAgent
            };
            let body = format!(
                "Message {idx}: {} with symbols !@#$%^&*() and utf8 café 日本語",
                "word ".repeat(80)
            );
            let id = format!("big-{idx}");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &id, 1)),
                thread_id: "th".into(),
                turn_id: format!("mig-{idx}"),
                ordinal: idx,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "u".into(),
                    text: body,
                    author_role: Some(role as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
        }
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "big-81", 1)),
            thread_id: "th".into(),
            turn_id: "turn-resume".into(),
            ordinal: 81,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: "u".into(),
                text: "Resume here".into(),
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                ..Default::default()
            })),
            ..Default::default()
        });
        write_migrated_thread_meta(
            tx.sql(),
            "a1",
            &MigratedThreadMeta {
                source_flavor: "claude-code".into(),
                source_thread_id: "big-thread".into(),
                source_provider: Some("claude".into()),
                source_model: Some("claude-opus".into()),
                native_session_id: None,
                imported_through_ordinal: 80,
            },
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let prepared = apply(&daemon, {
        let k = k.clone();
        move |tx| {
            prepare_delivery(
                tx,
                &k,
                &TurnAttempt {
                    intent_key: "send-resume".into(),
                    turn_id: "turn-resume".into(),
                    turn_generation: 1,
                },
            )
        }
    })
    .await
    .unwrap();
    assert!(prepared.is_migration_continuation);
    let replay = prepared.replay.expect("bounded continuation replay");
    assert_eq!(replay.covered_from, 1);
    assert_eq!(replay.covered_to, 80);
    assert!(!replay.messages.is_empty());
    assert_eq!(replay.messages.last().unwrap().ordinal, 80);
    assert!(
        replay
            .messages
            .windows(2)
            .all(|w| w[0].ordinal < w[1].ordinal)
    );

    let rendered = akort_providers::replay::render_replay(&replay);
    assert!(
        rendered.len() <= MIGRATION_REPLAY_MAX_BYTES,
        "rendered bytes {} > {MIGRATION_REPLAY_MAX_BYTES}",
        rendered.len()
    );
    let tokens = crate::mcp::preamble::estimate_tokens(&rendered);
    assert!(
        tokens <= MIGRATION_REPLAY_MAX_TOKENS,
        "rendered tokens {tokens} > {MIGRATION_REPLAY_MAX_TOKENS}"
    );
}
