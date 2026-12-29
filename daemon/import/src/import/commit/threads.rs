// SPDX-License-Identifier: AGPL-3.0-only
//! Commits each eligible thread as a continuable mission with its agents, transcripts and plan.

use std::collections::{BTreeMap, HashMap, HashSet};

use akort_proto::v1;

use super::plan::{ChosenPrs, StoredPrs, put_work};
use super::tree::{
    NewAgent, Placed, Scrubber, agent_counts, direct_children, initial_mission_meta, put_agent,
    put_agents, put_transcript, root_note, tree_detail, written_outline,
};
use super::{CommitItems, ensure_fallback_project};
use crate::error::Rejection;
use crate::harness::session_store::MigratedThreadMeta;
use crate::import::MISSIONS;
use crate::import::consistency::{is_thread, mark_vanished, warn_vanished};
use crate::import::preview::find_existing_project_for_root;
use crate::import::snapshots::{MigrationThread, MigrationTurn};
use crate::import::source::{self, SourceKind};
use crate::import::store::ImportRow;
use crate::import::umcode::{AgentSlot, LoadedTree, SYSTEM_ROLE, TreeOutline};
use crate::storage::Tx;

/// One thread's tree with the choices made before its first write.
struct TreePart<'a> {
    tree: &'a LoadedTree,
    prs: ChosenPrs<'a>,
    outline: TreeOutline,
}

/// What an import left out, reported once per reason.
#[derive(Default)]
struct Left {
    vanished: u32,
    prs_taken: u32,
    prs_invalid: u32,
}

pub(super) fn commit_threads(
    tx: &mut Tx,
    row: &mut ImportRow,
    items: CommitItems<'_>,
    admitted_turns: &BTreeMap<String, source::LoadedThreadTurns>,
    project_ids: &HashMap<String, String>,
    created_projects: &mut Vec<v1::Ref>,
) -> Result<Vec<v1::Ref>, Rejection> {
    let mut created_missions: Vec<v1::Ref> = Vec::new();
    let mut fallback_project_id: Option<String> = None;
    let mut stored_prs = StoredPrs::load(tx);
    let mut scrub = Scrubber::default();
    let mut left = Left::default();
    if row.kind == SourceKind::T3Code {
        let scanned: HashSet<&str> = items
            .plan
            .threads
            .iter()
            .map(|thread| thread.source_path.as_str())
            .collect();
        for (idx, item) in row.record.items.iter_mut().enumerate() {
            let is_wanted = items.eligible_flags[idx] && is_thread(item);
            if is_wanted && !scanned.contains(item.source_path.as_str()) {
                mark_vanished(item);
                left.vanished += 1;
            }
        }
    }
    for (idx, thread) in items.eligible_threads() {
        let loaded = admitted_turns
            .get(&thread.source_path)
            .filter(|loaded| !loaded.turns.is_empty() || loaded.tree.is_some());
        let Some(loaded) = loaded else {
            left.vanished += 1;
            if row.kind == SourceKind::T3Code {
                mark_vanished(&mut row.record.items[idx]);
            }
            continue;
        };
        // The later read decides, so mission, transcript and tree come from one snapshot.
        let snapshot = loaded.snapshot.as_deref();
        let thread = snapshot.map_or(thread, |snapshot| &snapshot.thread);
        let part = loaded.tree.as_deref().map(|tree| {
            let prs = stored_prs.choose(tree);
            left.prs_taken += prs.already_linked;
            left.prs_invalid += prs.invalid;
            TreePart {
                tree,
                outline: written_outline(tree, prs.write.len()),
                prs,
            }
        });
        let note = part.as_ref().and_then(|part| {
            root_note(
                part.tree,
                &part.outline,
                part.prs.already_linked,
                loaded.truncated_earlier,
                &mut scrub,
            )
        });
        let root_system = part.iter().flat_map(|part| &part.tree.root_system);
        let root_turns: Vec<&MigrationTurn> = loaded
            .turns
            .iter()
            .chain(root_system)
            .chain(&note)
            .collect();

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
        let mission_ref = put_mission(
            tx,
            row,
            thread,
            project_id,
            &root_turns,
            part.as_ref(),
            &mut scrub,
        )?;

        created_missions.push(mission_ref.clone());
        let item = &mut row.record.items[idx];
        item.copy_ref = Some(mission_ref);
        item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
        if snapshot.is_some() {
            item.title = Some(thread.title.clone());
            item.detail = Some(thread.detail.clone());
            item.message_count = Some(thread.message_count);
        }
        if let Some(part) = &part {
            let messages = loaded.turns.iter().filter(|turn| turn.role != SYSTEM_ROLE);
            let messages = messages.count() as u32;
            item.message_count = Some(messages);
            item.detail = Some(tree_detail(&part.outline, messages, thread));
        }
    }
    if row.kind == SourceKind::T3Code {
        report(&left, scrub.redacted);
    }
    Ok(created_missions)
}

fn report(left: &Left, redacted: u32) {
    warn_vanished(left.vanished);
    let counts = [
        ("umcode_pr_taken", left.prs_taken),
        ("umcode_pr_invalid", left.prs_invalid),
        ("umcode_text_redacted", redacted),
    ];
    for (reason, count) in counts {
        if count > 0 {
            tracing::warn!(reason, count, "part of an Umcode import was left out");
        }
    }
}

/// Each row is written after the rows its event scope is read from.
fn put_mission(
    tx: &mut Tx,
    row: &mut ImportRow,
    thread: &MigrationThread,
    project_id: String,
    root_turns: &[&MigrationTurn],
    part: Option<&TreePart<'_>>,
    scrub: &mut Scrubber,
) -> Result<v1::Ref, Rejection> {
    let tree = part.map(|part| part.tree);
    let mission_id = tx.next_id("mission");
    let root_id = tx.next_id("agent");
    let children = tree.map_or(0, |tree| tree.agents.len());
    let at = Placed {
        mission_id,
        root_id,
        child_ids: (0..children).map(|_| tx.next_id("agent")).collect(),
    };

    let meta = initial_mission_meta(tx.env);
    tx.internal().missions.insert(at.mission_id.clone(), meta);
    let title = scrub.title(&thread.title);
    let mission_ref = tx.make_ref(MISSIONS, &at.mission_id, 1);
    tx.put(v1::Mission {
        r#ref: Some(mission_ref.clone()),
        project_id,
        root_id: at.root_id.clone(),
        title: if title.trim().is_empty() {
            thread.thread_id.clone()
        } else {
            title
        },
        stage_ref: Some(tx.make_ref("stages", "guided", 1)),
        pause_phase: Some(v1::PausePhase::Live as i32),
        counts: Some(agent_counts(tree)),
        request_count: 0,
        archived: thread.archived,
        ..Default::default()
    });

    let mut agent_refs = Vec::with_capacity(children + 1);
    let root = NewAgent {
        id: &at.root_id,
        parent_id: None,
        title: "Coordinator".to_owned(),
        role_key: "coordinator",
        state: v1::AgentState::Waiting,
        child_count: tree.map_or(0, |tree| direct_children(tree, AgentSlot::Root)),
        ordinal: 0,
        origin: MigratedThreadMeta {
            source_flavor: row.kind.as_str().to_owned(),
            source_thread_id: thread.thread_id.clone(),
            source_provider: thread.provider.clone(),
            source_model: thread.model.clone(),
            native_session_id: thread.native_session_id.clone(),
            imported_through_ordinal: root_turns.len() as u64,
        },
    };
    put_agent(tx, &at.mission_id, root, &mut agent_refs)?;
    if let Some(tree) = tree {
        put_agents(tx, &at, tree, scrub, &mut agent_refs)?;
    }

    let created = &mut row.record.created;
    put_transcript(tx, &at.root_id, root_turns.iter().copied(), scrub, created);
    for (agent, id) in tree.iter().flat_map(|tree| &tree.agents).zip(&at.child_ids) {
        put_transcript(tx, id, &agent.turns, scrub, created);
    }
    created.append(&mut agent_refs);
    created.push(mission_ref.clone());
    if let Some(part) = part {
        put_work(tx, &at, part.tree, &part.prs.write, scrub, created);
    }
    Ok(mission_ref)
}
