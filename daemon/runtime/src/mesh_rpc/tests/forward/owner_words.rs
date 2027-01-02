//! A relayed message counts as the words of the owner, who signed it on their paired device.

use akort_daemon_kernel::staging::{digest, stage_batch};

use super::*;
use crate::state::{AgentMeta, MissionMeta};

fn target() -> v1::Target {
    v1::Target {
        environment_id: "dest".into(),
        mission_id: Some("m1".into()),
        thread_id: Some("thread-1".into()),
        entity_id: Some("a1".into()),
        ..Default::default()
    }
}

/// A mission whose agent waits for a message, and the body the phone staged for it.
async fn seed(dest: &Arc<AkortDaemon>, text: &'static [u8]) -> v1::Ref {
    dest.host(move |tx| {
        let missions = &mut tx.internal().missions;
        missions.insert("m1".into(), MissionMeta::default());
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m1", 1)),
            root_id: "a1".into(),
            pause_phase: Some(v1::PausePhase::Live as i32),
            ..Default::default()
        });
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "a1", 1)),
            thread_id: "thread-1".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        let meta = AgentMeta {
            mission_id: "m1".into(),
            turn_settled: true,
            ..Default::default()
        };
        tx.internal().agents.insert("a1".into(), meta);
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", "a1", 1)),
            agent_id: "a1".into(),
            account_key: "acct-1".into(),
            generation: 1,
            ..Default::default()
        });
        let host = std::mem::replace(&mut tx.actor, "owner");
        let staged = stage_batch(
            tx,
            &v1::StageBatchRequest {
                meta: Some(v1::CommandMeta {
                    target: Some(target()),
                    ..Default::default()
                }),
                batch_id: "b1".into(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: digest(text),
                chunk: text.to_vec(),
                final_chunk: true,
            },
        );
        tx.actor = host;
        Ok(staged?.result)
    })
    .await
    .expect("host")
    .expect("seeded")
    .expect("staged body")
}

#[tokio::test]
async fn a_message_relayed_for_a_paired_device_leaves_one_row() {
    let dir = TempDir::new("forward-words");
    let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
    let message_ref = seed(&dest, b"build the login page").await;
    let request = v1::SendRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: R1.into(),
            target: Some(target()),
            device_id: "phone".into(),
            ..Default::default()
        }),
        message_ref: Some(message_ref),
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        ..Default::default()
    };
    let payload = request.encode_to_vec();
    let mut unsigned = envelope("dest", &archive("dest", R1));
    unsigned.meta = request.meta.clone();
    unsigned.method = method_path("SendRequest").expect("forwardable").into();
    unsigned.canonical_command_sha256 = canon::sha256(&payload).to_vec();
    unsigned.command_payload = payload;
    let signed = sign_with(unsigned, &device_key());

    let first = relay(&dest, signed.clone()).await.expect("relayed");
    assert_eq!(first.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(relay(&dest, signed).await.expect("replayed"), first);
    let rows = dest
        .host(|tx| {
            let mut stmt = tx
                .sql()
                .prepare("SELECT mission_id, body FROM asked_messages")
                .expect("prepare");
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
            let rows = rows
                .expect("query")
                .collect::<Result<Vec<(String, String)>, _>>();
            Ok(rows.expect("rows"))
        })
        .await
        .expect("host")
        .expect("read");
    assert_eq!(rows, [("m1".to_owned(), "build the login page".to_owned())]);
}
