// SPDX-License-Identifier: AGPL-3.0-only
//! Commits each eligible thread as a continuable mission with its root agent and transcript.

use std::collections::{BTreeMap, HashMap};

use akort_proto::v1;

use super::{CommitItems, ensure_fallback_project};
use crate::clock::ts;
use crate::error::{Rejection, unsupported};
use crate::harness::session_store::{MigratedThreadMeta, write_migrated_thread_meta};
use crate::import::preview::find_existing_project_for_root;
use crate::import::source;
use crate::import::store::ImportRow;
use crate::import::{AGENTS, MISSIONS, TRANSCRIPT, UNSCRUBBED_MIGRATION_REDACTED};
use crate::state::{AgentMeta, MissionMeta};
use crate::storage::Tx;

fn parse_turn_timestamp(
    raw: Option<&str>,
    fallback: chrono::DateTime<chrono::Utc>,
) -> prost_types::Timestamp {
    raw.and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|parsed| ts(parsed.with_timezone(&chrono::Utc)))
        .unwrap_or_else(|| ts(fallback))
}

pub(super) fn commit_threads(
    tx: &mut Tx,
    row: &mut ImportRow,
    items: CommitItems<'_>,
    admitted_turns: &BTreeMap<String, source::LoadedThreadTurns>,
    project_ids: &HashMap<String, String>,
    created_projects: &mut Vec<v1::Ref>,
) -> Result<Vec<v1::Ref>, Rejection> {
    let CommitItems {
        plan,
        item_index_by_path,
        eligible_flags,
        ..
    } = items;
    let mut created_missions: Vec<v1::Ref> = Vec::new();
    let mut fallback_project_id: Option<String> = None;
    for thread in &plan.threads {
        let Some(&idx) = item_index_by_path.get(&thread.source_path) else {
            continue;
        };
        if !eligible_flags[idx] {
            continue;
        }
        let Some(loaded) = admitted_turns.get(&thread.source_path) else {
            continue;
        };
        if loaded.turns.is_empty() {
            continue;
        }
        let project_id = if let Some(pid) = thread
            .project_key
            .as_deref()
            .and_then(|key| project_ids.get(key))
            .cloned()
        {
            pid
        } else if let Some(root) = thread.workspace_root.as_deref()
            && let Some((existing_id, _)) = find_existing_project_for_root(tx, root)?
        {
            existing_id
        } else {
            ensure_fallback_project(
                tx,
                row.kind,
                &mut fallback_project_id,
                &mut row.record.created,
                created_projects,
            )
        };

        let mission_id = tx.next_id("mission");
        let root_id = tx.next_id("agent");
        let root_thread_id = format!("thread-{root_id}");
        let stages = tx.make_ref("stages", "guided", 1);
        let owner_env = tx.env.to_owned();
        tx.internal().missions.insert(
            mission_id.clone(),
            MissionMeta {
                owner_epoch: 1,
                owner_environment_id: owner_env,
                checkpoint: None,
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                target_folders: Vec::new(),
                ..Default::default()
            },
        );
        write_migrated_thread_meta(
            tx.sql(),
            &root_id,
            &MigratedThreadMeta {
                source_flavor: row.kind.as_str().to_owned(),
                source_thread_id: thread.thread_id.clone(),
                source_provider: thread.provider.clone(),
                source_model: thread.model.clone(),
                native_session_id: thread.native_session_id.clone(),
                imported_through_ordinal: loaded.turns.len() as u64,
            },
        )
        .map_err(|_| unsupported())?;

        let title_scrub = source::scrub_session_text(&thread.title);
        let scrubbed_title = if !title_scrub.fully_scrubbed {
            "[Redacted title]".to_owned()
        } else if title_scrub.text.trim().is_empty() {
            thread.thread_id.clone()
        } else {
            title_scrub.text
        };
        let counts = v1::AgentCounts {
            waiting: 1,
            ..Default::default()
        };
        let mission_ref = tx.make_ref(MISSIONS, &mission_id, 1);
        // Emit the mission before its child agent and transcript so event_scope resolves project_id on them.
        tx.put(v1::Mission {
            r#ref: Some(mission_ref.clone()),
            project_id,
            root_id: root_id.clone(),
            title: scrubbed_title,
            stage_ref: Some(stages.clone()),
            pause_phase: Some(v1::PausePhase::Live as i32),
            counts: Some(counts),
            request_count: 0,
            archived: thread.archived,
            ..Default::default()
        });

        tx.internal().agents.insert(
            root_id.clone(),
            AgentMeta {
                mission_id: mission_id.clone(),
                turn_id: format!("turn-{root_id}-{}", loaded.turns.len()),
                turn_settled: true,
                ..Default::default()
            },
        );
        let agent_ref = tx.make_ref(AGENTS, &root_id, 1);
        tx.put(v1::Agent {
            r#ref: Some(agent_ref.clone()),
            parent_id: None,
            thread_id: root_thread_id.clone(),
            title: "Coordinator".to_owned(),
            role_key: "coordinator".to_owned(),
            state: Some(v1::AgentState::Waiting as i32),
            stage_ref: Some(stages),
            execution_environment_id: tx.env.to_owned(),
            ..Default::default()
        });

        for (turn_idx, turn) in loaded.turns.iter().enumerate() {
            let ordinal = turn_idx as u64 + 1;
            let item_id = tx.next_id(TRANSCRIPT);
            let item_ref = tx.make_ref(TRANSCRIPT, &item_id, 1);
            let safe_text = if !turn.fully_scrubbed {
                UNSCRUBBED_MIGRATION_REDACTED.to_owned()
            } else {
                let rescrub = source::scrub_session_text(&turn.text);
                if rescrub.fully_scrubbed {
                    rescrub.text
                } else {
                    UNSCRUBBED_MIGRATION_REDACTED.to_owned()
                }
            };
            let (role, author_id, author_label) = if turn.role == "user" {
                (
                    v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                    "owner".to_owned(),
                    "Owner",
                )
            } else {
                (
                    v1::TranscriptSpeakerRole::TranscriptSpeakerAgent,
                    root_id.clone(),
                    "Assistant",
                )
            };
            tx.put(v1::TranscriptItem {
                r#ref: Some(item_ref.clone()),
                thread_id: root_thread_id.clone(),
                turn_id: format!("turn-{root_id}-{ordinal}"),
                ordinal,
                occurred_at: Some(parse_turn_timestamp(turn.created_at.as_deref(), tx.now)),
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id,
                    text: safe_text,
                    continuation_ref: None,
                    author_role: Some(role as i32),
                    author_label: Some(author_label.to_owned()),
                })),
                ..Default::default()
            });
            row.record.created.push(item_ref);
        }

        row.record.created.push(agent_ref);
        row.record.created.push(mission_ref.clone());
        created_missions.push(mission_ref.clone());
        row.record.items[idx].copy_ref = Some(mission_ref);
        row.record.items[idx].disposition = Some(v1::ImportItemDisposition::Imported as i32);
    }
    Ok(created_missions)
}
