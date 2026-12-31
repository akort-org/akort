// SPDX-License-Identifier: AGPL-3.0-only
//! Hand-built trees, a one-project import around them, and readers of what it wrote.

use std::sync::{Arc, Mutex};

use akort_daemon_kernel::session::MIGRATED_THREAD_META_PREFIX;
use prost::Message;

use super::*;
use crate::error::DaemonError;
use crate::import::snapshots::{MigrationItemMeta, MigrationProject};
use crate::import::source::Fingerprint;
use crate::import::store::ImportRecord;
use crate::import::umcode::{LoadedAgent, LoadedFinding, LoadedNode, LoadedPr, LoadedTodo, Tally};
use crate::state::DaemonState;
use crate::storage::run_detached;

pub(super) fn turn(role: &str, text: &str) -> MigrationTurn {
    MigrationTurn {
        role: role.into(),
        text: text.into(),
        fully_scrubbed: true,
        created_at: None,
    }
}

pub(super) fn agent(name: &str, parent: AgentSlot, failed: bool) -> LoadedAgent {
    LoadedAgent {
        source_id: format!("src-{name}"),
        parent,
        title: name.into(),
        role_key: "implementer",
        failed,
        provider: Some("codex".into()),
        model: None,
        native_session_id: None,
        turns: vec![turn("user", "do it"), turn("system", "note")],
    }
}

pub(super) fn node(title: &str, done: bool, owner: Option<AgentSlot>) -> LoadedNode {
    LoadedNode {
        title: title.into(),
        kind: v1::PlanNodeKind::Lane,
        done,
        owner,
    }
}

pub(super) fn finding(node: usize) -> LoadedFinding {
    LoadedFinding {
        node,
        summary: "leak".into(),
        severity: Some(v1::Severity::P1),
        state: v1::FindingState::Open,
        disposition: None,
        reason: None,
        revisit_when: None,
    }
}

pub(super) fn todo(agent: AgentSlot, title: &str) -> LoadedTodo {
    LoadedTodo {
        agent,
        title: title.into(),
        state: v1::TodoState::Pending,
        reason: None,
        unblock_when: None,
    }
}

pub(super) fn pr(repo_id: &str, number: u64, owner: AgentSlot) -> LoadedPr {
    LoadedPr {
        owner,
        lane_title: format!("#{number} Fix login · merged"),
        forge_key: "github".into(),
        repo_id: repo_id.into(),
        number,
        base: "main".into(),
        branch: "fix/login".into(),
        merged: number == 12,
    }
}

pub(super) fn tally(found: u32, kept: u32) -> Tally {
    Tally { found, kept }
}

pub(super) fn full_tree() -> LoadedTree {
    let (first, second) = (AgentSlot::Child(0), AgentSlot::Child(1));
    LoadedTree {
        outline: TreeOutline {
            agents: tally(5, 3),
            plan_nodes: tally(2, 2),
            findings: tally(1, 1),
            todos: tally(3, 3),
            prs: tally(2, 2),
            side_chats: 1,
            ..Default::default()
        },
        agents: vec![
            agent("lead", AgentSlot::Root, false),
            agent("worker", first, true),
            agent("scout", first, false),
        ],
        plan_title: Some("Ship".into()),
        plan_nodes: vec![node("a", true, Some(second)), node("b", false, None)],
        plan_edges: vec![(0, 1)],
        findings: vec![finding(1)],
        todos: vec![
            todo(AgentSlot::Root, "r1"),
            todo(first, "c1"),
            todo(AgentSlot::Root, "r2"),
        ],
        prs: vec![
            pr("acme/app", 12, second),
            pr("acme/app", 13, AgentSlot::Root),
        ],
        root_system: vec![turn("system", "plan text")],
    }
}

pub(super) fn loaded(
    turns: &[&str],
    earlier: usize,
    tree: Option<LoadedTree>,
) -> LoadedThreadTurns {
    LoadedThreadTurns {
        turns: turns.iter().map(|text| turn("user", text)).collect(),
        truncated_earlier: earlier,
        tree: tree.map(Box::new),
        notices: Vec::new(),
        session: None,
    }
}

pub(super) fn thread(id: &str) -> MigrationThread {
    MigrationThread {
        source_path: format!("thread:{id}"),
        thread_id: id.into(),
        title: format!("Title {id}"),
        project_key: Some("p".into()),
        workspace_root: None,
        provider: Some("claude".into()),
        model: Some("opus".into()),
        native_session_id: Some(format!("native-{id}")),
        message_count: 9,
        created_at: None,
        updated_at: None,
        detail: "from preview".into(),
        outline: TreeOutline::default(),
        folder: None,
    }
}

/// Commits one staged import of `threads`, all in project `p`, and returns its stored record.
pub(super) fn commit(
    tx: &mut Tx,
    kind: SourceKind,
    threads: Vec<(&str, Option<LoadedThreadTurns>)>,
) -> Result<ImportRecord, Rejection> {
    let mut plan = MigrationPlan {
        flavor: kind,
        projects: vec![MigrationProject {
            source_path: "project:p".into(),
            project_key: "p".into(),
            title: "App".into(),
            workspace_root: None,
            default_model: None,
            updated_at: None,
            folders: Vec::new(),
        }],
        threads: Vec::new(),
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: Vec::new(),
        folders: Vec::new(),
        owned_sessions: Vec::new(),
        managed_paths: Vec::new(),
    };
    let mut turns = BTreeMap::new();
    for (id, found) in threads {
        let thread = thread(id);
        if let Some(mut found) = found {
            if kind != SourceKind::T3Code {
                found.session = Some(thread.clone().into());
            }
            turns.insert(thread.source_path.clone(), found);
        }
        plan.threads.push(thread);
    }
    let kinds = plan.threads.iter().map(|t| (&t.source_path, "thread"));
    let kinds = kinds.chain(plan.projects.iter().map(|p| (&p.source_path, "project")));
    let metas = kinds.map(|(path, kind)| {
        let meta = MigrationItemMeta {
            item_kind: kind.into(),
            title: String::new(),
            detail: String::new(),
            project_key: Some("p".into()),
            message_count: None,
            workspace_root: None,
            updated_at_ms: None,
        };
        (path.clone(), meta)
    });
    plan.item_meta = metas.collect();
    let paths = plan.threads.iter().map(|t| t.source_path.clone());
    let paths: Vec<String> = std::iter::once("project:p".to_owned())
        .chain(paths)
        .collect();
    let id = format!("import-test-{}", tx.internal_ref().sequence);
    let mut row = ImportRow {
        id: id.clone(),
        actor: tx.actor.to_owned(),
        kind,
        path: "/src".into(),
        state: State::Previewed,
        record: ImportRecord {
            items: paths
                .iter()
                .map(|path| v1::ImportItem {
                    source_path: path.clone(),
                    detail: Some("from preview".into()),
                    message_count: Some(9),
                    project_key: Some("p".into()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
    };
    store::insert(tx.sql(), &row, 1)?;
    row.state = State::Staged;
    store::update(tx.sql(), &row, State::Previewed, 1)?;
    row.state = State::Committed;
    let scan = Scan {
        path: "/src".into(),
        resolved_workspace_root: None,
        resolved_fingerprint: None,
        fingerprint: Fingerprint::default(),
        turns: Vec::new(),
        items: paths
            .into_iter()
            .map(|source_path| ScannedItem {
                source_path,
                skipped: false,
            })
            .collect(),
        migration: Some(plan),
    };
    commit_snapshot(
        tx,
        row,
        State::Staged,
        &scan,
        &turns,
        &BTreeMap::new(),
        true,
    )?;
    Ok(store::load(tx.sql(), &id, tx.actor)?.record)
}

pub(super) fn with_tx<R>(run: impl FnOnce(&mut Tx) -> R) -> R {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| Ok(run(tx)))
        .expect("run")
        .expect("accepted")
}

pub(super) fn agent_named(tx: &Tx, title: &str) -> v1::Agent {
    let mut found = tx.rows::<v1::Agent>().values().filter(|a| a.title == title);
    found.next().expect("agent").clone()
}

pub(super) fn id_of(agent: &v1::Agent) -> &str {
    &agent.r#ref.as_ref().expect("ref").id
}

/// The agent's transcript as `(role, text)`, checked to be ordinals `1..=n` with a turn id each.
pub(super) fn transcript(tx: &Tx, agent: &v1::Agent) -> Vec<(i32, String)> {
    transcript_with_labels(tx, agent)
        .into_iter()
        .map(|(role, _, text)| (role, text))
        .collect()
}

/// The agent's transcript as `(role, author_label, text)`, checked to be ordinals `1..=n`.
pub(super) fn transcript_with_labels(
    tx: &Tx,
    agent: &v1::Agent,
) -> Vec<(i32, Option<String>, String)> {
    let ids = tx.transcripts().thread_item_ids(&agent.thread_id);
    let mut rows: Vec<v1::TranscriptItem> = ids
        .expect("ids")
        .iter()
        .map(|id| tx.transcripts().get(id).expect("read").expect("row"))
        .collect();
    rows.sort_by_key(|item| item.ordinal);
    let rows = rows.into_iter().enumerate().map(|(index, item)| {
        assert_eq!(item.ordinal, index as u64 + 1);
        assert_eq!(
            item.turn_id,
            format!("turn-{}-{}", id_of(agent), item.ordinal)
        );
        match item.body {
            Some(v1::transcript_item::Body::Text(text)) => {
                (text.author_role.unwrap(), text.author_label, text.text)
            }
            other => panic!("{other:?}"),
        }
    });
    rows.collect()
}

pub(super) fn origin(tx: &Tx, agent: &v1::Agent) -> serde_json::Value {
    let key = format!("{MIGRATED_THREAD_META_PREFIX}{}", id_of(agent));
    let raw = crate::storage::read_meta(tx.sql(), &key).expect("read");
    serde_json::from_str(&raw.expect("meta")).expect("json")
}

/// Flushes the transaction and returns `(kind, id, project_id)` of every event, in order.
pub(super) fn events(tx: &mut Tx) -> Vec<(String, String, Option<String>)> {
    tx.savepoint::<(), DaemonError>(|_| Ok(()))
        .expect("usable")
        .expect("flushed");
    let sql = "SELECT aggregate_kind, aggregate_id, scope FROM event_log ORDER BY cursor";
    let mut stmt = tx.sql().prepare(sql).expect("prepare");
    let rows = stmt
        .query_map([], |row| {
            let scope: Vec<u8> = row.get(2)?;
            let scope = akort_daemon_kernel::event_scope::EventScope::decode(&scope[..]);
            Ok((row.get(0)?, row.get(1)?, scope.expect("scope").project_id))
        })
        .expect("query");
    rows.collect::<Result<_, _>>().expect("rows")
}

pub(super) fn count(tx: &Tx, table: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    tx.sql().query_row(&sql, [], |row| row.get(0)).expect(table)
}

/// Runs `run` and returns the fields of every warning it emitted.
pub(super) fn warnings<R>(run: impl FnOnce() -> R) -> (R, Vec<String>) {
    let seen = Warnings::default();
    // With one live dispatcher, a parallel test without a subscriber could cache the callsite as disabled.
    let _second = tracing::Dispatch::new(seen.clone());
    let result = tracing::subscriber::with_default(seen.clone(), run);
    let seen = std::mem::take(&mut *seen.0.lock().expect("warnings"));
    (result, seen)
}

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() != "message" {
            self.0 += &format!("{}={value:?} ", field.name());
        }
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0.lock().expect("warnings").push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
