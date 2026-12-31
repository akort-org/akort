//! T59: a tool output is served to readers of its thread and unknown to everyone else.

use std::sync::Arc;

use akort_daemon_kernel::tool_outputs::{CallKey, call_identity, finish_call, open_call};
use tokio_stream::StreamExt;
use tonic::Code;

use super::*;
use crate::daemon::test_support::{TempDir, open_seeded};
use crate::fixture::ids;

const INTENT: &str = "send:tool-output";
const OUTPUT: &str = "secret build log";
const REMOVED: &str = "this tool output was removed to save space";

fn id(call: &str) -> String {
    call_identity(INTENT, 1, call)
}

/// Calls of the map view agent's thread: one stored, one whose body and one whose row was removed, one without output.
async fn seed_calls(daemon: &AkortDaemon) {
    daemon
        .host(|tx| {
            for (call, output) in [
                ("stored", OUTPUT),
                ("body-removed", OUTPUT),
                ("row-removed", OUTPUT),
                ("silent", ""),
            ] {
                let key = CallKey {
                    intent_key: INTENT,
                    turn_generation: 1,
                    call_id: call,
                };
                let item_id = format!("transcript-{call}");
                open_call(tx, key, &item_id, ids::THREAD_MAP_VIEW).expect("open");
                let newest = tx.transcripts().max_ordinal(ids::THREAD_MAP_VIEW);
                let summary = v1::ToolSummary {
                    tool_key: "bash".into(),
                    summary: "make".into(),
                    outcome: Some(v1::ToolOutcome::Pending as i32),
                    detail_ref: Some(tx.make_ref("tool_call", &id(call), 1)),
                };
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &item_id, 1)),
                    thread_id: ids::THREAD_MAP_VIEW.into(),
                    ordinal: newest.expect("newest") + 1,
                    body: Some(v1::transcript_item::Body::Tool(summary)),
                    ..Default::default()
                });
                finish_call(tx, key, true, output).expect("finish");
            }
            let removed = tx.sql.execute(
                "UPDATE tool_outputs SET body = NULL WHERE call_id = 'body-removed'",
                [],
            );
            assert_eq!(removed.expect("prune a body"), 1);
            let removed = tx
                .sql
                .execute("DELETE FROM tool_outputs WHERE call_id = 'row-removed'", []);
            assert_eq!(removed.expect("prune a row"), 1);
            Ok(())
        })
        .await
        .expect("host")
        .expect("seeded");
}

/// An authenticated agent with a live token and pin.
async fn agent(daemon: &AkortDaemon, agent_id: &'static str, mission: &'static str) -> Actor {
    daemon
        .host(move |tx| {
            let role = tx.get::<v1::Agent>(agent_id).expect("agent").role_key.clone();
            let epoch = tx.internal_ref().missions[mission].owner_epoch;
            let generation = match tx.get::<v1::Pin>(agent_id) {
                Some(pin) => pin.generation,
                None => {
                    let generation =
                        akort_daemon_authz::agent_tokens::next_pin_generation(tx, agent_id, 1)?;
                    let pin_ref = tx.make_ref("pins", agent_id, generation);
                    tx.put(v1::Pin {
                        r#ref: Some(pin_ref.clone()),
                        agent_id: agent_id.into(),
                        generation,
                        ..Default::default()
                    });
                    let mut row = tx.get::<v1::Agent>(agent_id).cloned().expect("agent");
                    row.pin_ref = Some(pin_ref);
                    tx.put(row);
                    generation
                }
            };
            let token = format!("tok-{agent_id}");
            let inserted = tx.sql.execute(
                "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                rusqlite::params![
                    token,
                    agent_id,
                    role,
                    mission,
                    epoch as i64,
                    generation as i64,
                    authz::token_digest_hex(&token)
                ],
            );
            assert_eq!(inserted.expect("token"), 1);
            Ok(Actor::agent(token, agent_id, role, mission, epoch, generation))
        })
        .await
        .expect("host")
        .expect("agent")
}

async fn fetch(daemon: &AkortDaemon, actor: &Actor, artifact_id: &str) -> Result<Vec<u8>, Status> {
    let request = v1::FetchArtifactRequest {
        artifact_id: artifact_id.into(),
        ..Default::default()
    };
    let mut stream = fetch_artifact(daemon, actor, &request).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend(chunk?.data);
    }
    Ok(bytes)
}

fn refusal(result: Result<Vec<u8>, Status>) -> (Code, String) {
    let status = result.expect_err("refused");
    (status.code(), status.message().to_owned())
}

async fn opened(label: &str) -> (TempDir, Arc<AkortDaemon>) {
    let dir = TempDir::new(label);
    let daemon = open_seeded(&dir);
    seed_calls(&daemon).await;
    (dir, daemon)
}

#[tokio::test]
async fn a_reader_of_the_thread_gets_the_output_or_why_it_is_gone() {
    let (_dir, daemon) = opened("tool-output-reader").await;
    let own = agent(&daemon, ids::AGENT_MAP_VIEW, ids::MISSION_LIVE).await;
    for actor in [Actor::owner(), own] {
        let stored = fetch(&daemon, &actor, &id("stored")).await;
        assert_eq!(stored.expect("served"), OUTPUT.as_bytes());
        for call in ["body-removed", "row-removed"] {
            assert_eq!(
                refusal(fetch(&daemon, &actor, &id(call)).await),
                (Code::NotFound, REMOVED.to_owned()),
                "{call}"
            );
        }
        let (code, reason) = refusal(fetch(&daemon, &actor, &id("silent")).await);
        assert_eq!(code, Code::NotFound);
        assert_ne!(reason, REMOVED, "nothing was ever stored");
    }
}

#[tokio::test]
async fn an_agent_outside_the_thread_cannot_tell_an_output_from_an_unknown_id() {
    let (_dir, daemon) = opened("tool-output-outsider").await;
    // Another lead of the same mission, and the coordinator of another one.
    let outsiders = [
        agent(&daemon, ids::AGENT_EVENTS, ids::MISSION_LIVE).await,
        agent(&daemon, "agent-sr-root", ids::MISSION_SEARCH).await,
    ];
    for outsider in outsiders {
        let unknown = refusal(fetch(&daemon, &outsider, &id("no-such-call")).await);
        assert_eq!(unknown.0, Code::NotFound);
        for call in ["stored", "body-removed", "row-removed", "silent"] {
            let refused = refusal(fetch(&daemon, &outsider, &id(call)).await);
            assert_eq!(refused, unknown, "{call}");
        }
    }
}
