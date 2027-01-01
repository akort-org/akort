//! A synthetic Umcode state directory on the real DDL, and the git workspace its project points at.

use std::path::Path;

use rusqlite::{Connection, params};

use super::canonical;
use crate::import::test_support::{UMCODE_FORK_SQL, UMCODE_MAIN_SQL};
use crate::test_support::TempDir;

pub(super) struct Source {
    pub root: String,
    pub workspace: String,
    /// The only commit of the workspace.
    pub head: String,
    main: Connection,
    fork: Connection,
    _dirs: (TempDir, TempDir),
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
    let text = String::from_utf8(output.stdout).expect("utf8");
    text.trim().to_owned()
}

fn lineage(root: &str, parent: Option<&str>, relation: Option<&str>, side: bool) -> String {
    let mut lineage = serde_json::json!({
        "rootThreadId": root, "parentThreadId": parent, "relationshipToParent": relation,
    });
    if side {
        lineage["sideChat"] = true.into();
    }
    serde_json::json!({ "lineage": lineage }).to_string()
}

impl Source {
    /// One project and no threads.
    pub(super) fn empty(name: &str) -> Self {
        let source = TempDir::new(&format!("umcode-{name}-src"));
        let workspace = TempDir::new(&format!("umcode-{name}-ws"));
        std::fs::create_dir_all(workspace.0.join("docs/architecture")).expect("docs");
        std::fs::write(
            workspace.0.join("docs/architecture/guide.md"),
            "# Guide\n\nRead me.\n",
        )
        .expect("doc");
        git(&workspace.0, &["init", "-q", "-b", "main"]);
        git(&workspace.0, &["add", "-A"]);
        git(&workspace.0, &["commit", "-q", "-m", "base"]);
        std::fs::create_dir(source.0.join("fork")).expect("fork dir");
        let open = |file: &str, ddl: &str| {
            let db = Connection::open(source.0.join(file)).expect("open source");
            db.execute_batch(&format!("PRAGMA synchronous = OFF; {ddl}"))
                .expect("source ddl");
            db
        };
        let made = Self {
            root: canonical(&source.0),
            workspace: canonical(&workspace.0),
            head: git(&workspace.0, &["rev-parse", "HEAD"]),
            main: open("statev2.sqlite", UMCODE_MAIN_SQL),
            fork: open("fork/orchestration.sqlite", UMCODE_FORK_SQL),
            _dirs: (source, workspace),
        };
        made.main
            .execute(
                "INSERT INTO projection_projects
                   (project_id, title, workspace_root, scripts_json, created_at, updated_at)
                 VALUES ('p', 'Imported project', ?1, '[]', '1', '1')",
                [&made.workspace],
            )
            .expect("project");
        made
    }

    /// Root `r` with nested agents, plan, findings, todos and PRs, its side chat, its fork `f`, and a flat root `flat`.
    pub(super) fn full(name: &str) -> Self {
        let source = Self::empty(name);
        source.root_thread("r", "9");
        source.message("r", "m1", "user", "Build the importer");
        source.message("r", "m2", "assistant", "Importer started");
        source.agent("r", "r", "a", "running");
        source.message("a", "m3", "user", "Write part a");
        source.message("a", "m4", "assistant", "Part a written");
        source.agent("r", "a", "b", "waiting");
        source.message("b", "m5", "user", "Write part b");
        source.message("b", "m6", "assistant", "Part b broke");
        source.agent("r", "r", "live", "running");
        source.message("live", "m7", "user", "Write part c");
        source.agent("r", "r", "settled", "completed");
        source.message("settled", "m7b", "user", "Already finished");
        source.subagent("leaf", "a", None, "pending");
        source.thread("side", "3", &lineage("r", Some("r"), Some("fork"), true));
        source.thread("f", "8", &lineage("r", Some("r"), Some("fork"), false));
        source.message("f", "m8", "user", "Try it another way");
        source.message("f", "m8b", "assistant", "Trying");
        source.agent("r", "f", "c", "pending");
        source.message("c", "m9", "user", "Fork work");
        source.root_thread("flat", "7");
        source.message("flat", "m10", "user", "A question");
        source.pr("a", 1, "open");
        source.pr("b", 2, "merged");
        source.plan();
        source.todo("r", "open", None);
        source.todo("b", "shut", Some("done"));
        source
    }

    fn main(&self, sql: &str, values: &[&dyn rusqlite::ToSql]) {
        assert_eq!(self.main.execute(sql, values).expect(sql), 1, "{sql}");
    }

    fn thread(&self, id: &str, updated_at: &str, payload: &str) {
        self.main(
            "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
               default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             VALUES (?1, 'p', 'Title ' || ?1, 'claude', 'full', 'default', '1', ?2, ?3)",
            params![id, updated_at, payload],
        );
    }

    pub(super) fn root_thread(&self, id: &str, updated_at: &str) {
        self.thread(id, updated_at, &lineage(id, None, None, false));
    }

    fn subagent(&self, id: &str, parent: &str, child: Option<&str>, status: &str) {
        self.main(
            "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
               provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
             VALUES (?1, ?2, 'n', 'claude', ?3, 'app', ?4, '1', '2',
               json_object('prompt', 'Do ' || ?1, 'result', 'Did ' || ?1, 'title', 'Agent ' || ?1))",
            params![id, parent, child, status],
        );
    }

    /// A subagent thread and the row `s-<id>` that names it.
    fn agent(&self, root: &str, parent: &str, id: &str, status: &str) {
        self.thread(
            id,
            "4",
            &lineage(root, Some(parent), Some("subagent"), false),
        );
        self.subagent(&format!("s-{id}"), parent, Some(id), status);
    }

    pub(super) fn message(&self, thread: &str, id: &str, role: &str, text: &str) {
        self.main(
            "INSERT INTO orchestration_v2_projection_messages
               (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
             VALUES (?1, ?2, ?3, 0, ?1, ?1, json_object('text', ?4))",
            params![id, thread, role, text],
        );
    }

    /// Makes `thread` run in the provider session `native`.
    pub(super) fn native_session(&self, thread: &str, native: &str) {
        self.main(
            "INSERT INTO orchestration_v2_projection_provider_threads
               (provider_thread_id, thread_id, provider, status, updated_at, payload_json)
             VALUES ('pt-' || ?1, ?1, 'claude', 'idle', '1',
               json_object('nativeThreadRef', json_object('nativeId', ?2)))",
            params![thread, native],
        );
        self.main(
            "UPDATE orchestration_v2_projection_threads
             SET active_provider_thread_id = 'pt-' || ?1 WHERE thread_id = ?1",
            params![thread],
        );
    }

    fn pr(&self, thread: &str, number: u64, state: &str) {
        let links = serde_json::json!([{
            "host": "github.com", "repository": "acme/app", "number": number, "source": "manual",
            "url": format!("https://github.com/acme/app/pull/{number}"),
            "snapshot": { "title": "Fix", "state": state, "baseBranch": "main", "headBranch": "fix" },
        }]);
        self.main(
            "UPDATE orchestration_v2_projection_threads
             SET payload_json = json_set(payload_json, '$.pullRequests', json(?2)) WHERE thread_id = ?1",
            params![thread, links.to_string()],
        );
    }

    /// `n1` and `n2` are done by `a` and `b`; `n3` waits for `n1`, `n4` for nothing, and `n3` has the open finding.
    fn plan(&self) {
        self.fork
            .execute_batch(
                "INSERT INTO fork_orch_plans
                   (plan_id, root_thread_id, title, state, revision, created_by, created_at, updated_at)
                 VALUES ('plan_r', 'r', 'Ship', 'active', 1, 'a', '1', '1');
                 INSERT INTO fork_orch_plan_nodes
                   (plan_id, node_id, title, kind, status, last_thread_id, sort_key, revision, created_at, updated_at)
                 VALUES ('plan_r', 'n1', 'Node n1', 'lane', 'done', 'a', 1, 1, '1', '1'),
                   ('plan_r', 'n2', 'Node n2', 'build', 'done', 'b', 2, 1, '1', '1'),
                   ('plan_r', 'n3', 'Node n3', 'lane', 'pending', NULL, 3, 1, '1', '1'),
                   ('plan_r', 'n4', 'Node n4', 'lane', 'pending', NULL, 4, 1, '1', '1');
                 INSERT INTO fork_orch_plan_edges VALUES ('plan_r', 'n3', 'n1');
                 INSERT INTO fork_orch_plan_findings
                   (plan_id, finding_id, source, severity, summary, node_id, status, created_by, revision, created_at, updated_at)
                 VALUES ('plan_r', 'F1', 's', 'P1', 'Leak one', 'n3', 'open', 'a', 1, '1', '1'),
                   ('plan_r', 'F2', 's', 'P2', 'Leak two', NULL, 'open', 'a', 1, '1', '1');",
            )
            .expect("plan");
    }

    fn todo(&self, thread: &str, id: &str, closed: Option<&str>) {
        let inserted = self.fork.execute(
            "INSERT INTO fork_orch_todos (thread_id, id, title, status, origin_thread_id, sort_key, revision,
               created_at, updated_at, closed_at, closed_by)
             VALUES (?1, ?2, 'Todo ' || ?2, COALESCE(?3, 'pending'), ?1, 1, 1, '1', '1',
               CASE WHEN ?3 IS NOT NULL THEN '1' END, CASE WHEN ?3 IS NOT NULL THEN 'agent' END)",
            params![thread, id, closed],
        );
        assert_eq!(inserted.expect("todo"), 1);
    }
}
