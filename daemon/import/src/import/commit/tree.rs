// SPDX-License-Identifier: AGPL-3.0-only
//! Writes the agents and transcripts of a mission, and the checks and notes of an imported tree.

use akort_daemon_kernel::session::{MigratedThreadMeta, write_migrated_thread_meta};
use akort_proto::v1;

use crate::clock::ts;
use crate::error::{Rejection, invalid, unsupported};
use crate::import::snapshots::{
    MAX_DETAIL_BYTES, MAX_TITLE_BYTES, MigrationThread, MigrationTurn, clip_clean,
};
use crate::import::source::{SourceKind, scrub_session_text};
use crate::import::t3::{messages_text, shown, shown_count};
use crate::import::umcode::{
    AgentSlot, LoadedAgent, LoadedTree, SYSTEM_ROLE, Tally, TreeOutline, UnreadWork,
};
use crate::import::{AGENTS, TRANSCRIPT, UNSCRUBBED_MIGRATION_REDACTED};
use crate::state::{AgentMeta, MissionMeta, NodeMeta, agents};
use crate::storage::Tx;

/// Child agents, plan nodes and pull request lanes one import may add to `InternalState`.
pub(in crate::import) const MAX_STATE_ENTITIES: usize = 800;

/// Mission metadata as commit writes it; removal refuses a mission whose metadata differs.
pub(in crate::import) fn initial_mission_meta(env: &str) -> MissionMeta {
    MissionMeta {
        owner_epoch: 1,
        owner_environment_id: env.to_owned(),
        runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
        ..Default::default()
    }
}

fn imported_agent_run(
    mission_id: &str,
    agent_id: &str,
    turns: u64,
    ordinal: u64,
) -> agents::NewAgentRun {
    agents::NewAgentRun {
        mission_id: mission_id.to_owned(),
        turn_id: turn_id(agent_id, turns),
        settled: true,
        ordinal,
        ..Default::default()
    }
}

/// Agent metadata as commit writes it; `turns` is the agent's `imported_through_ordinal`.
pub(in crate::import) fn initial_agent_meta(
    mission_id: &str,
    agent_id: &str,
    turns: u64,
    ordinal: u64,
) -> AgentMeta {
    imported_agent_run(mission_id, agent_id, turns, ordinal).meta()
}

/// Plan node metadata as commit writes it, for plan nodes and pull request lanes alike.
pub(in crate::import) fn initial_node_meta(mission_id: &str, done: bool) -> NodeMeta {
    NodeMeta {
        mission_id: mission_id.to_owned(),
        done,
        ..Default::default()
    }
}

fn turn_id(agent_id: &str, ordinal: u64) -> String {
    format!("turn-{agent_id}-{ordinal}")
}

fn import_source_name(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::T3Code => "Umcode",
        SourceKind::ClaudeCode => "Claude Code",
        SourceKind::Codex => "Codex",
        SourceKind::Session => "Session",
        SourceKind::Repo => "Repo",
        SourceKind::Dir => "Folder",
    }
}

/// Rejects a malformed tree, or one run over the state budget with what it has `written`; returns what `trees` add.
pub(super) fn check_trees<'a>(
    kind: SourceKind,
    written: usize,
    trees: impl Iterator<Item = &'a LoadedTree>,
) -> Result<usize, Rejection> {
    let mut added = 0usize;
    for tree in trees {
        tree.check()?;
        added += tree.state_entities();
    }
    let entities = written + added;
    if entities > MAX_STATE_ENTITIES {
        let reason = if kind == SourceKind::T3Code {
            "umcode_state_budget"
        } else {
            "import_state_budget"
        };
        tracing::error!(reason, entities, limit = MAX_STATE_ENTITIES);
        return Err(invalid());
    }
    Ok(added)
}

/// The last scrub before a row is written; text that cannot be proven clean is replaced and counted.
#[derive(Default)]
pub(super) struct Scrubber {
    pub redacted: u32,
}

impl Scrubber {
    pub(super) fn text(&mut self, raw: &str) -> String {
        self.or_placeholder(raw, UNSCRUBBED_MIGRATION_REDACTED)
    }

    pub(super) fn title(&mut self, raw: &str) -> String {
        self.or_placeholder(raw, "[Redacted title]")
    }

    fn turn(&mut self, turn: &MigrationTurn) -> String {
        if !turn.fully_scrubbed {
            self.redacted += 1;
            return UNSCRUBBED_MIGRATION_REDACTED.to_owned();
        }
        self.text(&turn.text)
    }

    fn or_placeholder(&mut self, raw: &str, placeholder: &str) -> String {
        let scrubbed = scrub_session_text(raw);
        if scrubbed.fully_scrubbed {
            return scrubbed.text;
        }
        self.redacted += 1;
        placeholder.to_owned()
    }
}

/// Ids of the rows a tree hangs on; `child_ids` follows `LoadedTree::agents`.
pub(super) struct Placed {
    pub mission_id: String,
    pub root_id: String,
    pub child_ids: Vec<String>,
}

impl Placed {
    pub(super) fn agent(&self, slot: AgentSlot) -> &str {
        match slot {
            AgentSlot::Root => &self.root_id,
            AgentSlot::Child(index) => &self.child_ids[index],
        }
    }
}

pub(super) struct NewAgent<'a> {
    pub id: &'a str,
    pub parent_id: Option<&'a str>,
    pub title: String,
    pub role_key: &'a str,
    pub state: v1::AgentState,
    pub child_count: u64,
    pub ordinal: u64,
    pub origin: MigratedThreadMeta,
}

pub(super) fn put_agent(
    tx: &mut Tx,
    mission_id: &str,
    agent: NewAgent<'_>,
    created: &mut Vec<v1::Ref>,
) -> Result<(), Rejection> {
    let id = agent.id;
    write_migrated_thread_meta(tx.sql(), id, &agent.origin).map_err(|_| unsupported())?;
    let turns = agent.origin.imported_through_ordinal;
    let agent_ref = tx.make_ref(AGENTS, id, 1);
    let record = v1::Agent {
        r#ref: Some(agent_ref.clone()),
        parent_id: agent.parent_id.map(str::to_owned),
        thread_id: thread_id(id),
        title: agent.title,
        role_key: agent.role_key.to_owned(),
        state: Some(agent.state as i32),
        stage_ref: Some(tx.make_ref("stages", "guided", 1)),
        child_count: agent.child_count,
        execution_environment_id: tx.env.to_owned(),
        ..Default::default()
    };
    agents::create(
        tx,
        record,
        imported_agent_run(mission_id, id, turns, agent.ordinal),
    );
    created.push(agent_ref);
    Ok(())
}

pub(super) fn thread_id(agent_id: &str) -> String {
    format!("thread-{agent_id}")
}

pub(super) fn direct_children(tree: &LoadedTree, parent: AgentSlot) -> u64 {
    let children = tree.agents.iter().filter(|agent| agent.parent == parent);
    children.count() as u64
}

fn child_state(agent: &LoadedAgent) -> v1::AgentState {
    if agent.failed {
        v1::AgentState::Failed
    } else {
        v1::AgentState::Done
    }
}

/// Counts of the root, which waits, and of every child agent.
pub(super) fn agent_counts(tree: Option<&LoadedTree>) -> v1::AgentCounts {
    let mut counts = v1::AgentCounts {
        waiting: 1,
        ..Default::default()
    };
    for agent in tree.into_iter().flat_map(|tree| &tree.agents) {
        match child_state(agent) {
            v1::AgentState::Failed => counts.failed += 1,
            _ => counts.done += 1,
        }
    }
    counts
}

/// Writes the child agents, parents first; the root must already be written.
pub(super) fn put_agents(
    tx: &mut Tx,
    kind: SourceKind,
    at: &Placed,
    tree: &LoadedTree,
    scrub: &mut Scrubber,
    created: &mut Vec<v1::Ref>,
) -> Result<(), Rejection> {
    for (index, agent) in tree.agents.iter().enumerate() {
        tx.internal().agent_ordinal += 1;
        let ordinal = tx.internal_ref().agent_ordinal;
        let child = NewAgent {
            id: &at.child_ids[index],
            parent_id: Some(at.agent(agent.parent)),
            title: scrub.title(&agent.title),
            role_key: agent.role_key,
            state: child_state(agent),
            child_count: direct_children(tree, AgentSlot::Child(index)),
            ordinal,
            origin: MigratedThreadMeta {
                source_flavor: kind.as_str().to_owned(),
                source_thread_id: agent.source_id.clone(),
                source_provider: agent.provider.clone(),
                source_model: agent.model.clone(),
                native_session_id: agent.native_session_id.clone(),
                imported_through_ordinal: agent.turns.len() as u64,
            },
        };
        put_agent(tx, &at.mission_id, child, created)?;
    }
    Ok(())
}

fn parse_turn_timestamp(
    raw: Option<&str>,
    fallback: chrono::DateTime<chrono::Utc>,
) -> prost_types::Timestamp {
    raw.and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|parsed| ts(parsed.with_timezone(&chrono::Utc)))
        .unwrap_or_else(|| ts(fallback))
}

/// Writes one agent's turns as ordinals `1..=n`.
pub(super) fn put_transcript<'a>(
    tx: &mut Tx,
    kind: SourceKind,
    agent_id: &str,
    turns: impl IntoIterator<Item = &'a MigrationTurn>,
    scrub: &mut Scrubber,
    created: &mut Vec<v1::Ref>,
) {
    use v1::TranscriptSpeakerRole::{
        TranscriptSpeakerAgent, TranscriptSpeakerOwner, TranscriptSpeakerSystem,
    };
    for (index, turn) in turns.into_iter().enumerate() {
        let ordinal = index as u64 + 1;
        let item_id = tx.next_id(TRANSCRIPT);
        let item_ref = tx.make_ref(TRANSCRIPT, &item_id, 1);
        let (role, author_id, author_label) = match turn.role.as_str() {
            "user" => (TranscriptSpeakerOwner, "owner", "Owner".to_owned()),
            SYSTEM_ROLE => (
                TranscriptSpeakerSystem,
                "system",
                format!("{} import", import_source_name(kind)),
            ),
            _ => (TranscriptSpeakerAgent, agent_id, "Assistant".to_owned()),
        };
        tx.put(v1::TranscriptItem {
            r#ref: Some(item_ref.clone()),
            thread_id: thread_id(agent_id),
            turn_id: turn_id(agent_id, ordinal),
            ordinal,
            occurred_at: Some(parse_turn_timestamp(turn.created_at.as_deref(), tx.now)),
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: author_id.to_owned(),
                text: scrub.turn(turn),
                continuation_ref: None,
                author_role: Some(role as i32),
                author_label: Some(author_label),
            })),
            ..Default::default()
        });
        created.push(item_ref);
    }
}

/// The outline with the counts commit writes; `plan_nodes` keeps the reader's, which leaves out the findings node.
pub(super) fn written_outline(tree: &LoadedTree, prs: usize) -> TreeOutline {
    let mut outline = tree.outline.clone();
    outline.agents.kept = tree.agents.len() as u32;
    outline.findings.kept = tree.findings.len() as u32;
    outline.todos.kept = tree.todos.len() as u32;
    outline.prs.kept = prs as u32;
    outline
}

/// Item detail of a thread with a tree: counts, then the lost worktree, so clipping first loses provider and model.
pub(in crate::import) fn tree_detail(
    outline: &TreeOutline,
    messages: u32,
    thread: &MigrationThread,
) -> String {
    let mut parts = vec![messages_text(messages)];
    parts.extend(outline.detail_parts());
    parts.extend(thread.outline.worktree.clone());
    let names = [&thread.provider, &thread.model].into_iter().flatten();
    parts.extend(names.map(|name| shown(name, MAX_DETAIL_BYTES)));
    clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES)
}

fn plural(count: u64, noun: &str) -> String {
    let ending = if count == 1 { "" } else { "s" };
    let count = u32::try_from(count).unwrap_or(u32::MAX);
    format!("{} {noun}{ending}", shown_count(count))
}

/// The closing system note of the root, or `None` when the import left nothing to explain.
pub(super) fn root_note(
    kind: SourceKind,
    tree: &LoadedTree,
    outline: &TreeOutline,
    already_linked: u32,
    earlier_messages: usize,
    scrub: &mut Scrubber,
) -> Option<MigrationTurn> {
    if outline.is_empty() && earlier_messages == 0 {
        return None;
    }
    let counted = |tally: Tally, found: String, extra: Option<String>| {
        let cut = (tally.kept < tally.found).then(|| format!("{} imported", tally.kept));
        let notes: Vec<String> = cut.into_iter().chain(extra).collect();
        if notes.is_empty() {
            return found;
        }
        format!("{found} ({})", notes.join(", "))
    };
    let total = |tally: Tally, extra| counted(tally, shown_count(tally.found), extra);
    let mut parts = vec![format!(
        "Imported from {}; nothing was resumed.",
        import_source_name(kind)
    )];
    if outline.fork {
        parts.push("This thread is a fork; messages from before the fork are not here.".into());
    }
    if outline.agents_unread {
        parts.push("Agents could not be read.".into());
    } else if outline.agents.found > 0 {
        parts.push(format!("Agents: {}.", total(outline.agents, None)));
    }
    let has_plan = outline.plan_nodes.found > 0;
    if has_plan {
        let title = scrub.title(tree.plan_title.as_deref().unwrap_or_default());
        let title = match clip_clean(&title, MAX_TITLE_BYTES) {
            title if title.is_empty() => String::new(),
            title => format!(" \"{title}\""),
        };
        let unfinished = tree.plan_nodes.iter().filter(|node| !node.done).count();
        let found = plural(outline.plan_nodes.found.into(), "node");
        let nodes = counted(outline.plan_nodes, found, None);
        parts.push(format!("Plan{title}: {nodes}, {unfinished} unfinished."));
    }
    if outline.proposed_plan {
        parts.push("Its proposed plan is above.".into());
    }
    if outline.plan_damaged {
        parts.push("The plan was damaged; nodes were left out.".into());
    }
    if outline.findings_unread {
        parts.push("Its findings were neither read nor counted.".into());
    }
    if outline.findings.found > 0 {
        let open = tree
            .findings
            .iter()
            .filter(|finding| finding.state == v1::FindingState::Open)
            .count();
        let findings = total(outline.findings, None);
        parts.push(format!("Findings: {findings}, {open} open."));
    }
    if outline.todos.found > 0 {
        parts.push(format!("Todos: {}.", total(outline.todos, None)));
    }
    if outline.prs.found > 0 {
        let linked =
            (already_linked > 0).then(|| format!("{already_linked} already linked in Akort"));
        parts.push(format!("PRs: {}.", total(outline.prs, linked)));
    }
    let UnreadWork {
        plan,
        proposed_plan,
        todos,
        prs,
    } = outline.unread;
    for (is_unread, part) in [
        (plan, "plan"),
        (proposed_plan, "proposed plan"),
        (todos, "todos"),
        (prs, "PRs"),
    ] {
        if is_unread {
            parts.push(format!("Not all of its {part} could be read."));
        }
    }
    if outline.side_chats > 0 {
        parts.push(format!(
            "{} not imported.",
            plural(outline.side_chats.into(), "side chat")
        ));
    }
    if earlier_messages > 0 {
        parts.push(format!(
            "{} not imported.",
            plural(earlier_messages as u64, "earlier message")
        ));
    }
    if has_plan {
        parts.push("Ask the owner before running this plan.".into());
    }
    Some(MigrationTurn {
        role: SYSTEM_ROLE.to_owned(),
        text: parts.join(" "),
        fully_scrubbed: true,
        created_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DaemonState;
    use crate::storage::run_detached;

    #[test]
    fn an_imported_agent_created_here_passes_the_undo_comparison() {
        let mut state = DaemonState::default();
        let mut created = Vec::new();
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            put_agent(
                tx,
                "mission-1",
                NewAgent {
                    id: "agent-imp",
                    parent_id: None,
                    title: "Imported".into(),
                    role_key: "coordinator",
                    state: v1::AgentState::Waiting,
                    child_count: 0,
                    ordinal: 3,
                    origin: MigratedThreadMeta {
                        source_flavor: "t3_code".into(),
                        source_thread_id: "src-1".into(),
                        source_provider: None,
                        source_model: None,
                        native_session_id: None,
                        imported_through_ordinal: 5,
                    },
                },
                &mut created,
            )?;
            let meta = tx
                .internal_ref()
                .agents
                .get("agent-imp")
                .expect("stored agent meta");
            assert_eq!(
                *meta,
                initial_agent_meta(&meta.mission_id, "agent-imp", 5, meta.ordinal)
            );
            assert!(tx.get::<v1::Agent>("agent-imp").is_some());
            Ok(())
        })
        .expect("no storage error")
        .expect("put_agent accepted");
        assert_eq!(created.len(), 1);
    }

    #[test]
    fn each_caller_stores_the_same_meta_as_before() {
        let mut state = DaemonState::default();
        let mut created = Vec::new();
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            put_agent(
                tx,
                "mission-1",
                NewAgent {
                    id: "agent-imp",
                    parent_id: None,
                    title: "Imported".into(),
                    role_key: "coordinator",
                    state: v1::AgentState::Waiting,
                    child_count: 0,
                    ordinal: 3,
                    origin: MigratedThreadMeta {
                        source_flavor: "t3_code".into(),
                        source_thread_id: "src-1".into(),
                        source_provider: None,
                        source_model: None,
                        native_session_id: None,
                        imported_through_ordinal: 5,
                    },
                },
                &mut created,
            )?;
            let expected = AgentMeta {
                mission_id: "mission-1".into(),
                turn_id: "turn-agent-imp-5".into(),
                turn_settled: true,
                ordinal: 3,
                ..Default::default()
            };
            assert_eq!(tx.internal_ref().agents.get("agent-imp"), Some(&expected));
            Ok(())
        })
        .expect("no storage error")
        .expect("put_agent accepted");
    }
}
