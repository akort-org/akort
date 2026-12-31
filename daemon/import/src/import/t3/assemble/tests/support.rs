// SPDX-License-Identifier: AGPL-3.0-only
//! A synthetic Umcode state directory and the import commands run against it.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use akort_daemon_kernel::test_support::TempDir;
use akort_proto::v1;
use rusqlite::Connection;

use crate::error::Rejection;
use crate::import::snapshots::{LoadedThreadTurns, T3_DB, scan, scan_and_load_snapshot};
use crate::import::source::{Scan, SourceKind};
use crate::import::t3::tests::{add_threads, lineage};
use crate::import::test_support::{UMCODE_FORK_SQL, UMCODE_MAIN_SQL};
use crate::import::umcode::AgentSlot;
use crate::import::worktree_tests::{
    commit_req, items_of_kind, list_manifest_items, preview_req, stage_req,
};
use crate::import::{
    Admitted, MAX_MIGRATED_THREAD_MESSAGES, commit_import, preview_import, stage_import,
};
use crate::state::DaemonState;
use crate::storage::{Tx, run_detached};

pub(super) struct Umcode {
    pub root: PathBuf,
    pub state: TempDir,
    pub main: Connection,
    pub fork: Connection,
    _src: TempDir,
}

impl Umcode {
    pub(super) fn new(name: &str) -> Self {
        let src = TempDir::new(&format!("umcode-{name}-src"));
        let root = fs::canonicalize(&src.0).unwrap();
        fs::create_dir(root.join("fork")).unwrap();
        let open = |path: PathBuf, sql: &str| {
            let conn = Connection::open(path).unwrap();
            conn.execute_batch(&format!("PRAGMA synchronous = OFF; {sql}"))
                .unwrap();
            conn
        };
        Self {
            main: open(root.join(T3_DB), UMCODE_MAIN_SQL),
            fork: open(root.join("fork/orchestration.sqlite"), UMCODE_FORK_SQL),
            state: TempDir::new(&format!("umcode-{name}-state")),
            root,
            _src: src,
        }
    }

    pub(super) fn path(&self) -> &str {
        self.root.to_str().unwrap()
    }

    pub(super) fn root(&self, id: &str) {
        add_threads(&self.main, &[(id, "5", &lineage(id, None, "", ""))]);
    }

    /// A subagent thread with the row that names it; ids of rows are `s-<thread>`.
    pub(super) fn agent(&self, root: &str, parent: &str, id: &str, status: &str) {
        let payload = lineage(root, Some(parent), "subagent", "");
        add_threads(&self.main, &[(id, "4", &payload)]);
        self.sub(&format!("s-{id}"), parent, Some(id), status);
    }

    pub(super) fn sub(&self, id: &str, parent: &str, child: Option<&str>, status: &str) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
                   provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
                 VALUES (?1, ?2, 'n', 'claude', ?3, 'app', ?4, '1', '2',
                   json_object('prompt', 'Do ' || ?1, 'result', 'Did ' || ?1, 'title', 'Agent ' || ?1))",
                rusqlite::params![id, parent, child, status],
            )
            .unwrap();
    }

    pub(super) fn message(&self, thread: &str, id: &str, role: &str, text: &str) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_messages
                   (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
                 VALUES (?1, ?2, ?3, 0, ?1, ?1, json_object('text', ?4))",
                [id, thread, role, text],
            )
            .unwrap();
    }

    /// A thread with a V1 row only.
    pub(super) fn v1_thread(&self, id: &str) {
        self.main
            .execute(
                "INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at, model_selection_json)
                 VALUES (?1, 'p', 'Title ' || ?1, '1', '3', json_object('provider', 'codex', 'model', 'gpt'))",
                [id],
            )
            .unwrap();
    }

    pub(super) fn v1_message(&self, thread: &str, id: &str, text: &str) {
        self.main
            .execute(
                "INSERT INTO projection_thread_messages
                   (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
                 VALUES (?1, ?2, 'user', ?3, 0, ?1, ?1)",
                [id, thread, text],
            )
            .unwrap();
    }

    /// The fork's record of a delegated task that has ended.
    pub(super) fn member(&self, root: &str, parent: &str, id: &str) {
        self.fork
            .execute(
                "INSERT INTO fork_orch_members
                   (thread_id, root_thread_id, parent_thread_id, depth, kind, source, created_at, ended_at)
                 VALUES (?1, ?2, ?3, 1, 'subagent', 'delegate', '1', '2')",
                [id, root, parent],
            )
            .unwrap();
    }

    pub(super) fn pr(&self, thread: &str, number: u64, state: &str) {
        let link = serde_json::json!([{
            "host": "github.com", "repository": "acme/app", "number": number, "source": "manual",
            "url": format!("https://github.com/acme/app/pull/{number}"),
            "snapshot": { "title": "Fix", "state": state, "baseBranch": "main", "headBranch": "fix" },
        }]);
        self.main
            .execute(
                "UPDATE orchestration_v2_projection_threads
                   SET payload_json = json_set(payload_json, '$.pullRequests', json(?2)) WHERE thread_id = ?1",
                [thread, &link.to_string()],
            )
            .unwrap();
    }

    /// An active plan `plan_<root>`; `nodes` lists `(id, status, thread)`.
    pub(super) fn plan(&self, root: &str, nodes: &[(&str, &str, Option<&str>)]) {
        self.fork
            .execute(
                "INSERT INTO fork_orch_plans (plan_id, root_thread_id, title, state, revision, created_by, created_at, updated_at)
                 VALUES ('plan_' || ?1, ?1, 'Ship', 'active', 1, 'a', '1', '1')",
                [root],
            )
            .unwrap();
        for (key, (id, status, thread)) in nodes.iter().enumerate() {
            self.fork
                .execute(
                    "INSERT INTO fork_orch_plan_nodes
                       (plan_id, node_id, title, kind, status, last_thread_id, sort_key, revision, created_at, updated_at)
                     VALUES ('plan_' || ?1, ?2, 'Node ' || ?2, 'lane', ?3, ?4, ?5, 1, '1', '1')",
                    rusqlite::params![root, id, status, thread, key as i64],
                )
                .unwrap();
        }
    }

    pub(super) fn proposed_plan(&self, thread: &str, markdown: &str) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_plans (plan_id, thread_id, node_id, kind, status, payload_json)
                 VALUES ('pp-' || ?1, ?1, 'n', 'proposed_plan', 'active', json_object('markdown', ?2))",
                [thread, markdown],
            )
            .unwrap();
    }

    pub(super) fn finding(&self, root: &str, number: u32, node: Option<&str>) {
        self.fork
            .execute(
                "INSERT INTO fork_orch_plan_findings
                   (plan_id, finding_id, source, severity, summary, node_id, status, created_by, revision, created_at, updated_at)
                 VALUES ('plan_' || ?1, 'F' || ?2, 's', 'P1', 'Leak ' || ?2, ?3, 'open', 'a', 1, '1', '1')",
                rusqlite::params![root, number, node],
            )
            .unwrap();
    }

    pub(super) fn todo(&self, thread: &str, id: &str, done: bool) {
        let (status, closed) = if done {
            ("done", Some("1"))
        } else {
            ("pending", None)
        };
        self.fork
            .execute(
                "INSERT INTO fork_orch_todos (thread_id, id, title, status, origin_thread_id, sort_key, revision,
                   created_at, updated_at, closed_at, closed_by)
                 VALUES (?1, ?2, 'Todo ' || ?2, ?3, ?1, 1, 1, '1', '1', ?4, CASE WHEN ?4 IS NOT NULL THEN 'agent' END)",
                rusqlite::params![thread, id, status, closed],
            )
            .unwrap();
    }

    pub(super) fn scan(&self) -> Result<Scan, Rejection> {
        scan(SourceKind::T3Code, self.path(), &self.state.0)
    }

    pub(super) fn load(&self, id: &str) -> LoadedThreadTurns {
        let path = format!("thread:{id}");
        let (_, mut loaded) = self.scan_and_load(std::slice::from_ref(&path)).unwrap();
        loaded.remove(&path).unwrap()
    }

    pub(super) fn scan_and_load(
        &self,
        paths: &[String],
    ) -> Result<(Scan, BTreeMap<String, LoadedThreadTurns>), Rejection> {
        let max = MAX_MIGRATED_THREAD_MESSAGES;
        scan_and_load_snapshot(SourceKind::T3Code, self.path(), &self.state.0, paths, max)
    }

    /// What the daemon admits a commit with: one read that lists all and loads what is still to be imported.
    pub(super) fn admit_commit(&self, items: &[v1::ImportItem]) -> Admitted {
        let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
        let paths: Vec<String> = items_of_kind(items, "thread")
            .into_iter()
            .filter(|item| item.selected != Some(false) && item.disposition != skipped)
            .map(|item| item.source_path.clone())
            .collect();
        match self.scan_and_load(&paths) {
            Ok((scan, thread_turns)) => Admitted {
                thread_turns,
                ..Admitted::from_scan(Ok(scan))
            },
            Err(rejection) => Admitted::err(rejection),
        }
    }

    /// Preview, stage and commit of the threads named in `selected`, or of all when it is empty.
    pub(super) fn import(&self, tx: &mut Tx, selected: &[&str]) -> Imported {
        let request = preview_req(SourceKind::T3Code, self.path());
        let preview = preview_import(tx, &request, Admitted::from_scan(self.scan())).unwrap();
        let manifest = preview.result.unwrap();
        let previewed = list_manifest_items(tx, &manifest.id);
        let selected = selected.iter().map(|id| format!("thread:{id}")).collect();
        let request = stage_req(manifest.clone(), selected);
        let staged = stage_import(tx, &request, Admitted::from_scan(self.scan())).unwrap();
        let admitted = self.admit_commit(&list_manifest_items(tx, &manifest.id));
        commit_import(tx, &commit_req(staged.result.unwrap()), admitted).unwrap();
        Imported {
            previewed,
            committed: list_manifest_items(tx, &manifest.id),
        }
    }
}

/// `child<parent` for each agent, by source id and sorted; `-` is the root, and no tree is empty.
pub(super) fn tree(loaded: &LoadedThreadTurns) -> Vec<String> {
    let Some(tree) = &loaded.tree else {
        return Vec::new();
    };
    let id = |slot: AgentSlot| match slot {
        AgentSlot::Root => "-",
        AgentSlot::Child(at) => tree.agents[at].source_id.as_str(),
    };
    let agents = tree.agents.iter();
    let mut agents: Vec<String> = agents
        .map(|agent| format!("{}<{}", agent.source_id, id(agent.parent)))
        .collect();
    agents.sort_unstable();
    agents
}

pub(super) struct Imported {
    pub previewed: Vec<v1::ImportItem>,
    pub committed: Vec<v1::ImportItem>,
}

impl Imported {
    /// The detail before and after commit.
    pub(super) fn details(&self, id: &str) -> (&str, &str) {
        (detail(&self.previewed, id), detail(&self.committed, id))
    }
}

pub(super) fn detail<'a>(items: &'a [v1::ImportItem], id: &str) -> &'a str {
    let path = format!("thread:{id}");
    let mut found = items.iter().filter(|item| item.source_path == path);
    found.next().expect("item").detail()
}

pub(super) fn with_tx<R>(run: impl FnOnce(&mut Tx) -> R) -> R {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| Ok(run(tx)))
        .expect("run")
        .expect("accepted")
}

pub(super) fn titles(items: &[v1::ImportItem], kind: &str) -> Vec<String> {
    let items = items_of_kind(items, kind).into_iter();
    items.map(|item| item.title().to_owned()).collect()
}

/// The agent's texts in order.
pub(super) fn transcript(tx: &Tx, agent: &v1::Agent) -> Vec<String> {
    let ids = tx.transcripts().thread_item_ids(&agent.thread_id).unwrap();
    let mut items: Vec<v1::TranscriptItem> = ids
        .iter()
        .map(|id| tx.transcripts().get(id).unwrap().unwrap())
        .collect();
    items.sort_by_key(|item| item.ordinal);
    let texts = items.into_iter().map(|item| match item.body {
        Some(v1::transcript_item::Body::Text(text)) => text.text,
        other => panic!("{other:?}"),
    });
    texts.collect()
}

/// The root's texts of the mission with this title.
pub(super) fn root_texts(tx: &Tx, title: &str) -> Vec<String> {
    let missions = tx.rows::<v1::Mission>().values();
    let mission = missions.clone().find(|m| m.title == title).unwrap();
    transcript(tx, tx.get::<v1::Agent>(&mission.root_id).unwrap())
}
