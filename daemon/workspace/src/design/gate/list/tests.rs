// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use akort_design_host::{FileStamp, SourceWitness};
use rusqlite::params;
use rusqlite::trace::{TraceEvent, TraceEventCodes};

use super::super::native::native_root_key;
use super::super::roots::record_workspace_roots;
use super::super::scope::{MAX_NAMED_SCOPES, in_ui_scope, walks};
use super::*;
use crate::state::{AgentMeta, DesignDecision, NodeDesignAdoption, NodeMeta};

const PROJECT: &str = "p1";
const MISSION: &str = "m1";
const ROOT: &str = "/work/atlas";
const DESIGN: &str = "design/home.akd";
const STEPS: usize = 200;
const LOCKS: usize = 2_000;
const HISTORY: u64 = 50;

struct Host {
    state: DaemonState,
    sql: Connection,
}

impl Host {
    fn new() -> Self {
        let sql = Connection::open_in_memory().expect("open");
        sql.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL);
             CREATE TABLE project_settings (project_id TEXT PRIMARY KEY, icon_kind, icon_value, icon_color, favicon_path, archived, memory_max_mib INTEGER NOT NULL DEFAULT 0, memory_high_mib INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE project_tracked_folders (project_id TEXT, ordinal INTEGER, folder_path TEXT, folder_name TEXT);
             CREATE TABLE design_approvals (plan_id TEXT, node_id TEXT, revision INTEGER, artifact_kind TEXT, artifact_ref TEXT,
               content_digest TEXT, gate_state TEXT, approver TEXT, decided_at_ms INTEGER, waiver_reason TEXT,
               PRIMARY KEY (plan_id, node_id, revision)) WITHOUT ROWID;",
        )
        .expect("tables");
        record_workspace_roots(&sql, None).expect("record");
        sql.execute(
            "INSERT INTO project_repo_bindings VALUES (?1, ?2)",
            params![PROJECT, ROOT],
        )
        .expect("bind");
        let mut state = DaemonState::default();
        state
            .tables
            .projects
            .insert(PROJECT.into(), v1::Project::default());
        let mission = v1::Mission {
            project_id: PROJECT.into(),
            ..Default::default()
        };
        state.tables.missions.insert(MISSION.into(), mission);
        Self { state, sql }
    }

    fn step(&mut self, id: &str, owner: &str) {
        let node = v1::PlanNode {
            id: id.into(),
            owner: owner.into(),
            ..Default::default()
        };
        self.state.tables.plan_nodes.insert(id.into(), node);
        let meta = NodeMeta {
            mission_id: MISSION.into(),
            ..Default::default()
        };
        self.state.internal.nodes.insert(id.into(), meta);
    }

    fn lock(&mut self, step: &str, path: &str) {
        let lock = v1::FileLock {
            canonical_path: path.into(),
            holder_lane_id: step.into(),
            ..Default::default()
        };
        let key = format!("{step}:{path}");
        self.state.tables.file_locks.insert(key, lock);
    }

    fn declare(&mut self, agent: &str, files: &[&str]) {
        let meta = AgentMeta {
            mission_id: MISSION.into(),
            owned_files: files.iter().map(|file| (*file).to_owned()).collect(),
            ..Default::default()
        };
        self.state.internal.agents.insert(agent.into(), meta);
    }

    /// Approves a native design in the last of `history` revisions.
    fn approve(&mut self, step: &str, history: u64) {
        for revision in 1..=history {
            self.sql
                .execute(
                    "INSERT INTO design_approvals VALUES (?1, ?2, ?3, 'akort_design', ?4, 'd', 'approved', 'o', 1, NULL)",
                    params![MISSION, step, revision as i64, DESIGN],
                )
                .expect("approval");
        }
        let stamp = FileStamp {
            len: 1,
            sha256: "a".repeat(64),
        };
        let source = NativeBindingMeta {
            project_id: PROJECT.into(),
            root: PathBuf::from(ROOT),
            repo_root: Some(PathBuf::from(ROOT)),
            witness: SourceWitness {
                files: BTreeMap::from([(DESIGN.to_owned(), stamp)]),
                ..Default::default()
            },
        };
        let source = serde_json::to_string(&source).expect("encode");
        self.sql
            .execute(
                "INSERT INTO meta VALUES (?1, ?2)",
                params![native_root_key(MISSION, step, history), source],
            )
            .expect("source");
        let adoption = NodeDesignAdoption {
            design_bound: Some(DesignBinding {
                revision: history,
                content_digest: Some("d".into()),
                decision: DesignDecision::Approved,
                node_revision: 0,
            }),
            ..Default::default()
        };
        let adoptions = &mut self.state.internal.node_design_adoption;
        adoptions.insert(step.into(), adoption);
    }

    /// [`STEPS`] approved steps that share [`LOCKS`] UI locks.
    fn large(history: u64) -> Self {
        let mut host = Self::new();
        for step in 0..STEPS {
            let id = format!("step-{step:03}");
            host.step(&id, "");
            host.approve(&id, history);
            for file in 0..LOCKS / STEPS {
                host.lock(&id, &format!("web/src/{id}/{file}.tsx"));
            }
        }
        host
    }

    fn list(&self, page_size: u32) -> UncheckedGateList {
        let cut = ReadCut {
            env: "env".into(),
            epoch: "epoch".into(),
            head: 1,
        };
        let window = v1::Window {
            page: Some(v1::PageRequest {
                page_size,
                page_token: String::new(),
            }),
            ..Default::default()
        };
        list_design_gates(&self.state, &self.sql, &cut, MISSION, Some(&window)).expect("list")
    }

    /// The SQL statements and lock walks of one page.
    fn cost(&mut self, page_size: u32) -> (usize, usize) {
        let statements = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&statements);
        let count = move |event: TraceEvent<'_>| {
            if let TraceEvent::Stmt(..) = event {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        };
        self.sql
            .trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count))
            .expect("trace");
        walks::take();
        let page = self.list(page_size);
        assert_eq!(page.rows.len(), page_size as usize);
        assert!(page.rows.iter().all(|(_, files)| files.is_some()));
        (statements.load(Ordering::Relaxed), walks::take())
    }
}

#[test]
fn a_page_walks_the_locks_once_and_makes_three_point_reads_per_row() {
    let costs = [1, HISTORY].map(|history| {
        let mut host = Host::large(history);
        let (half, half_walks) = host.cost(50);
        let (full, full_walks) = host.cost(100);
        assert_eq!((half_walks, full_walks), (1, 1));
        assert_eq!(full - half, 3 * 50);
        assert!(full <= 3 * 100 + 10, "{full} statements for one page");
        (half, full)
    });
    assert_eq!(costs[0], costs[1], "history adds no reads");
}

#[test]
fn a_page_has_at_most_a_hundred_rows() {
    let list = Host::large(1).list(500);
    assert_eq!(list.rows.len(), 100);
    assert!(list.page.has_more);
    assert_eq!(list.page.total_count_hint, Some(STEPS as u64));
}

#[test]
#[ignore = "a wall-clock budget; run it alone in a release build"]
fn a_page_without_file_checks_stays_under_fifty_milliseconds() {
    let host = Host::large(HISTORY);
    let start = Instant::now();
    let list = host.list(100);
    let took = start.elapsed();
    assert_eq!(list.rows.len(), 100);
    eprintln!("one page took {took:?}");
    assert!(took < Duration::from_millis(50), "{took:?}");
}

#[test]
fn required_is_what_admission_calls_the_ui_scope() {
    let mut host = Host::new();
    let scopes: [(&str, &[&str], &[&str]); 8] = [
        ("nothing", &[], &[]),
        ("ui-lock", &["web/src/Map.tsx"], &[]),
        ("plain-lock", &["server/src/map.rs"], &[]),
        ("ui-folder", &["web/"], &[]),
        ("declared", &[], &["src/App.tsx"]),
        ("declared-plain", &[], &["src/app.rs"]),
        ("mixed", &["server/src/a.rs", "web/a.css"], &["src/b.rs"]),
        ("both", &["web/a.css"], &["web/a.css", "web/b.css"]),
    ];
    for (id, locks, declared) in scopes {
        let owner = format!("owner-{id}");
        host.step(id, &owner);
        host.declare(&owner, declared);
        for path in locks {
            host.lock(id, path);
        }
    }
    let steps = listed_steps(&host.state, MISSION);
    for (id, ..) in scopes {
        let node = host.state.get::<v1::PlanNode>(id).expect("step");
        let listed = steps.iter().find(|step| step.node.id == id);
        let is_required = in_ui_scope(&host.state, node, &[]);
        assert_eq!(listed.is_some(), is_required, "{id}");
        assert!(listed.is_none_or(ListedStep::is_required), "{id}");
    }
    let both = steps.iter().find(|step| step.node.id == "both");
    let both = both.expect("listed");
    assert_eq!(both.ui_scopes, ["web/a.css", "web/b.css"]);
}

#[test]
fn a_row_names_at_most_eight_scopes_and_done_steps_are_left_out() {
    let mut host = Host::new();
    for id in ["done", "open"] {
        host.step(id, "");
        for file in 0..20 {
            host.lock(id, &format!("web/{file}.tsx"));
        }
    }
    let done = NodeMeta {
        mission_id: MISSION.into(),
        done: true,
        ..Default::default()
    };
    host.state.internal.nodes.insert("done".into(), done);
    let steps = listed_steps(&host.state, MISSION);
    let [open] = steps.as_slice() else {
        panic!("{} steps", steps.len());
    };
    assert_eq!(open.node.id, "open");
    assert_eq!(open.ui_scopes.len(), MAX_NAMED_SCOPES);
}
