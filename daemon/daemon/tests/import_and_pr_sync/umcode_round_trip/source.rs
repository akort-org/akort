// SPDX-License-Identifier: AGPL-3.0-only
//! A synthetic Umcode state directory.

use std::path::Path;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::common::TestDir;

const MAIN_SQL: &str = include_str!("../../../../import/src/import/test_support/umcode_main.sql");
const FORK_SQL: &str = include_str!("../../../../import/src/import/test_support/umcode_fork.sql");

/// Agents one mission keeps.
pub const MAX_AGENTS: usize = 200;
pub const WIDE_MESSAGES: usize = 230;
pub const WIDE_TODOS: usize = 60;
pub const SETTINGS_PROVIDER: &str = "claude";

/// The title of the plan node in the `fresh` project.
pub const SIDE_STEP: &str = "Side step";

pub struct Umcode {
    dir: TestDir,
    main: Connection,
    fork: Connection,
}

/// A subagent thread; `role` is its Umcode slug.
struct Child<'a> {
    parent: &'a str,
    id: &'a str,
    title: &'a str,
    status: &'a str,
    role: &'a str,
}

impl Umcode {
    /// The `main` mission and a fork of it in `shared`, and the `side` mission in `fresh`.
    pub fn new(shared: &str, fresh: &str) -> Self {
        let dir = TestDir::new("umcode-round-trip-src");
        std::fs::create_dir(dir.path().join("fork")).expect("fork dir");
        let source = Self {
            main: open(&dir.path().join("statev2.sqlite"), MAIN_SQL),
            fork: open(&dir.path().join("fork/orchestration.sqlite"), FORK_SQL),
            dir,
        };
        source.project("p-shared", "Shared", shared);
        source.project("p-fresh", "Fresh", fresh);
        source.main_mission();
        source.plan();
        source.findings();
        source.fork_mission();
        source.root("side", "p-fresh");
        source.message("side", 1, "user", "Look at the side work");
        source.prs("side", &[pull(31, "open")]);
        source.side_plan();
        let settings = json!({
            "mcpServers": { "files": { "command": "npx", "args": ["-y", "@scope/server"] } },
            "defaultModelSelection": {
                "provider": SETTINGS_PROVIDER,
                "model": "opus",
                "options": [{ "id": "effort", "value": "high" }],
            },
        });
        std::fs::write(
            source.dir.path().join("settings.json"),
            settings.to_string(),
        )
        .expect("settings");
        source
    }

    pub fn path(&self) -> String {
        super::canonical(self.dir.path())
    }

    /// Adds the `wide` mission, whose agents, messages and todos each need a second page.
    pub fn widen(&self) {
        self.main.execute_batch("BEGIN").expect("begin");
        self.fork.execute_batch("BEGIN").expect("begin");
        self.root("wide", "p-shared");
        for n in 0..MAX_AGENTS + 5 {
            self.child(&Child {
                parent: "wide",
                id: &format!("wide-{n:03}"),
                title: &format!("Wide worker {n:03}"),
                status: "running",
                role: "implementer",
            });
        }
        for n in 0..WIDE_MESSAGES {
            let role = if n % 2 == 0 { "user" } else { "assistant" };
            self.message("wide", n, role, &format!("Wide message {n:03}"));
        }
        for n in 0..WIDE_TODOS {
            let id = format!("w{n:02}");
            self.todo("wide", &id, n, ("pending", None), ["", "", ""]);
        }
        self.main.execute_batch("COMMIT").expect("commit");
        self.fork.execute_batch("COMMIT").expect("commit");
    }

    fn main_mission(&self) {
        self.root("main", "p-shared");
        self.message("main", 1, "user", "Ship the importer");
        self.message("main", 2, "assistant", "Planning it now");
        for (parent, id, title, status, role) in [
            ("main", "lead", "Lead the reader", "waiting", "lead"),
            (
                "lead",
                "build",
                "Build the reader",
                "pending",
                "implementer",
            ),
            ("build", "probe", "Probe the schema", "running", "db-critic"),
            (
                "main",
                "settled",
                "Settled helper",
                "completed",
                "implementer",
            ),
        ] {
            self.child(&Child {
                parent,
                id,
                title,
                status,
                role,
            });
        }
        self.sub("native", "main", None, "Search the docs", "waiting");
        self.message("lead", 1, "user", "Lead the reader work");
        self.message("lead", 2, "assistant", "Reader delegated");
        self.fork
            .execute(
                "INSERT INTO fork_orch_roles (slug, label, kind, glyph, tint, inherits_from, upstream_role,
                   sort_key, revision, updated_at)
                 VALUES ('db-critic', 'DB critic', 'custom', 'g', 't', 'reviewer', 'review', 1, 1, '1')",
                [],
            )
            .expect("role");

        self.prs("lead", &[pull(11, "open"), pull(13, "closed")]);
        self.prs("build", &[pull(13, "closed"), pull(12, "merged")]);
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_plans (plan_id, thread_id, node_id, kind, status, payload_json)
                 VALUES ('pp', 'main', 'n', 'proposed_plan', 'active', ?1)",
                [json!({ "markdown": "Proposal: read, map, commit" }).to_string()],
            )
            .expect("proposed plan");

        let todos = [
            (("pending", None), ["", "", ""]),
            (("in_progress", None), ["", "", ""]),
            (("pending", Some("parked")), ["Slow CI", "CI is green", ""]),
            (
                ("pending", Some("needs_owner")),
                ["Pick a name", "Owner answers", ""],
            ),
            (("done", None), ["", "", ""]),
            (("dropped", None), ["", "", "Not needed"]),
        ];
        for (n, (state, notes)) in todos.into_iter().enumerate() {
            self.todo("main", &format!("t{n}"), n, state, notes);
        }
        self.todo("lead", "l0", 0, ("in_progress", None), ["", "", ""]);
    }

    /// One unowned node, so a view of `shared` has a plan node to leave out.
    fn side_plan(&self) {
        self.fork
            .execute_batch(&format!(
                "INSERT INTO fork_orch_plans (plan_id, root_thread_id, title, state, revision, created_by, created_at, updated_at)
                   VALUES ('plan_side', 'side', 'Side', 'active', 1, 'a', '1', '1');
                 INSERT INTO fork_orch_plan_nodes (plan_id, node_id, title, kind, status, sort_key, revision, created_at, updated_at)
                   VALUES ('plan_side', 's1', '{SIDE_STEP}', 'lane', 'pending', 1, 1, '1', '1')"
            ))
            .expect("side plan");
    }

    fn plan(&self) {
        self.fork
            .execute(
                "INSERT INTO fork_orch_plans (plan_id, root_thread_id, title, state, revision, created_by,
                   created_at, updated_at) VALUES ('plan_main', 'main', 'Importer', 'active', 1, 'a', '1', '1')",
                [],
            )
            .expect("plan");
        let nodes = [
            ("seam", "Reader seam", "seam", "done", Some("lead")),
            ("ask-api", "Pick an API", "decision", "done", None),
            ("map", "Map rows", "lane", "pending", None),
            ("ask-name", "Pick a name", "decision", "pending", None),
            ("commit", "Commit rows", "build", "running", None),
            ("check", "Review it", "review", "pending", None),
        ];
        for (key, (id, title, kind, status, thread)) in nodes.into_iter().enumerate() {
            let attempt = (status == "running").then_some("la_1");
            self.fork
                .execute(
                    "INSERT INTO fork_orch_plan_nodes (plan_id, node_id, title, kind, status, last_thread_id,
                       launch_attempt_id, claimed_at, sort_key, revision, created_at, updated_at)
                     VALUES ('plan_main', ?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, 1, '1', '1')",
                    params![id, title, kind, status, thread, attempt, key as i64],
                )
                .expect("plan node");
        }
        for (node, prerequisite) in [
            ("map", "seam"),
            ("map", "ask-api"),
            ("commit", "map"),
            ("commit", "ask-name"),
            ("check", "commit"),
        ] {
            self.fork
                .execute(
                    "INSERT INTO fork_orch_plan_edges (plan_id, node_id, depends_on) VALUES ('plan_main', ?1, ?2)",
                    [node, prerequisite],
                )
                .expect("edge");
        }
        for (id, node, question, answer) in [
            ("D1", "ask-api", "Which API?", Some("gRPC")),
            ("D2", "ask-name", "Which name?", None),
        ] {
            let status = if answer.is_some() {
                "resolved"
            } else {
                "pending"
            };
            let by = answer.map(|_| "owner");
            self.fork
                .execute(
                    "INSERT INTO fork_orch_plan_decisions (plan_id, decision_id, node_id, question, status, answer,
                       resolved_by, resolved_at, created_by, revision, created_at, updated_at)
                     VALUES ('plan_main', ?1, ?2, ?3, ?4, ?5, ?6, ?6, 'a', 1, '1', '1')",
                    params![id, node, question, status, answer, by],
                )
                .expect("decision");
        }
    }

    fn findings(&self) {
        for (id, severity, summary, node, status, deferred_by, note, closed_by) in [
            (
                "F1",
                "P1",
                "Rows leak",
                Some("map"),
                "open",
                None,
                None,
                None,
            ),
            (
                "F2",
                "P0",
                "Commit races",
                Some("commit"),
                "assigned",
                None,
                Some("On it"),
                None,
            ),
            (
                "F3",
                "P2",
                "Typo",
                Some("seam"),
                "verified_closed",
                None,
                Some("Fixed"),
                Some("a"),
            ),
            (
                "F4",
                "info",
                "Rename later",
                None,
                "owner_deferred",
                Some("D1"),
                None,
                None,
            ),
        ] {
            self.fork
                .execute(
                    "INSERT INTO fork_orch_plan_findings (plan_id, finding_id, source, severity, summary, node_id,
                       status, deferred_by, note, created_by, closed_by, revision, created_at, updated_at)
                     VALUES ('plan_main', ?1, 's', ?2, ?3, ?4, ?5, ?6, ?7, 'a', ?8, 1, '1', '1')",
                    params![id, severity, summary, node, status, deferred_by, note, closed_by],
                )
                .expect("finding");
        }
    }

    fn fork_mission(&self) {
        let lineage = json!({
            "lineage": { "rootThreadId": "main", "parentThreadId": "main", "relationshipToParent": "fork" },
            "forkedFrom": { "type": "thread" },
        });
        self.thread("forked", "p-shared", "Fork of the importer", &lineage);
        self.message("forked", 1, "user", "Try another way");
        self.child(&Child {
            parent: "forked",
            id: "forked-child",
            title: "Try the other way",
            status: "waiting",
            role: "mechanical-implementer",
        });
        self.prs("forked-child", &[pull(21, "open")]);
    }

    fn project(&self, id: &str, title: &str, root: &str) {
        self.main
            .execute(
                "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, '[]', '1', '1')",
                [id, title, root],
            )
            .expect("project");
    }

    fn thread(&self, id: &str, project: &str, title: &str, payload: &Value) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title, default_provider,
                   runtime_mode, interaction_mode, created_at, updated_at, payload_json)
                 VALUES (?1, ?2, ?3, 'claude', 'full', 'default', '1', '2', ?4)",
                [id, project, title, &payload.to_string()],
            )
            .expect("thread");
    }

    fn root(&self, id: &str, project: &str) {
        let lineage = json!({
            "lineage": { "rootThreadId": id, "parentThreadId": null, "relationshipToParent": null },
        });
        self.thread(id, project, &format!("Mission {id}"), &lineage);
    }

    fn child(&self, child: &Child<'_>) {
        let (root, project): (String, String) = self
            .main
            .query_row(
                "SELECT json_extract(payload_json, '$.lineage.rootThreadId'), project_id
                 FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                [child.parent],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("parent thread");
        let lineage = json!({
            "lineage": {
                "rootThreadId": root,
                "parentThreadId": child.parent,
                "relationshipToParent": "subagent",
            },
        });
        self.thread(child.id, &project, child.title, &lineage);
        let sub = format!("sub-{}", child.id);
        self.sub(
            &sub,
            child.parent,
            Some(child.id),
            child.title,
            child.status,
        );
        self.fork
            .execute(
                "INSERT INTO fork_orch_members (thread_id, root_thread_id, parent_thread_id, depth, kind,
                   role_slug, role_source, source, created_at)
                 VALUES (?1, ?2, ?3, 1, 'subagent', ?4, 'orch_delegate', 'delegate', '1')",
                [child.id, &root, child.parent, child.role],
            )
            .expect("member");
    }

    fn sub(&self, id: &str, parent: &str, thread: Option<&str>, title: &str, status: &str) {
        let payload = json!({
            "prompt": format!("Please: {title}"),
            "result": format!("Finished: {title}"),
            "title": title,
        });
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id, provider,
                   child_thread_id, origin, status, started_at, updated_at, payload_json)
                 VALUES (?1, ?2, 'n', 'claude', ?3, 'app', ?4, '1', '2', ?5)",
                params![id, parent, thread, status, payload.to_string()],
            )
            .expect("subagent");
    }

    fn message(&self, thread: &str, n: usize, role: &str, text: &str) {
        let at = format!("2026-01-01T00:{:02}:{:02}Z", n / 60, n % 60);
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_messages (message_id, thread_id, role, streaming, created_at,
                   updated_at, payload_json) VALUES (?1, ?2, ?3, 0, ?4, ?4, ?5)",
                [
                    &format!("{thread}-{n:03}"),
                    thread,
                    role,
                    &at,
                    &json!({ "text": text }).to_string(),
                ],
            )
            .expect("message");
    }

    fn prs(&self, thread: &str, links: &[Value]) {
        self.main
            .execute(
                "UPDATE orchestration_v2_projection_threads
                 SET payload_json = json_set(payload_json, '$.pullRequests', json(?2)) WHERE thread_id = ?1",
                [thread, &json!(links).to_string()],
            )
            .expect("pull requests");
    }

    /// `notes` are the reason, the unpark condition and the close reason; empty means none.
    fn todo(
        &self,
        thread: &str,
        id: &str,
        key: usize,
        (status, front): (&str, Option<&str>),
        notes: [&str; 3],
    ) {
        let [why, unpark, close] = notes.map(|note| Some(note).filter(|note| !note.is_empty()));
        let closed = matches!(status, "done" | "dropped").then_some("agent");
        self.fork
            .execute(
                "INSERT INTO fork_orch_todos (thread_id, id, title, status, front_state, why, unpark_condition,
                   origin_thread_id, sort_key, revision, created_at, updated_at, closed_at, closed_by, close_reason)
                 VALUES (?1, ?2, 'Todo ' || ?2, ?3, ?4, ?5, ?6, ?1, ?7, 1, '1', '1', ?8, ?8, ?9)",
                params![thread, id, status, front, why, unpark, key as i64, closed, close],
            )
            .expect("todo");
    }
}

fn open(path: &Path, sql: &str) -> Connection {
    let conn = Connection::open(path).expect("source database");
    conn.execute_batch(&format!("PRAGMA synchronous = OFF; {sql}"))
        .expect("source schema");
    conn
}

fn pull(number: u64, state: &str) -> Value {
    json!({
        "host": "github.com",
        "repository": "acme/app",
        "number": number,
        "source": "manual",
        "url": format!("https://github.com/acme/app/pull/{number}"),
        "snapshot": {
            "title": format!("Change {number}"),
            "state": state,
            "baseBranch": "main",
            "headBranch": format!("change-{number}"),
        },
    })
}
