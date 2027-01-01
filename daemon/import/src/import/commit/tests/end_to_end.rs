// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end import tests over synthetic T3 Code, Claude Code and Codex sources.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use akort_proto::v1;
use rusqlite::Connection;

use super::support::{id_of, transcript_with_labels, with_tx};
use crate::import::snapshots::T3_DB;
use crate::import::source::SourceKind;
use crate::import::test_support::{UMCODE_FORK_SQL, UMCODE_MAIN_SQL};
use crate::import::worktree_tests::{
    TempDir, admit_with_turns, commit_req, items_of_kind, list_manifest_items, preview_req, pstr,
    stage_req, write_claude_session,
};
use crate::import::{commit_import, preview_import, stage_import};
use crate::storage::Tx;

const SKIPPED: Option<i32> = Some(v1::ImportItemDisposition::Skipped as i32);
const IMPORTED: Option<i32> = Some(v1::ImportItemDisposition::Imported as i32);

fn lineage(root: &str, parent: Option<&str>, relation: &str, extra: &str) -> String {
    let quoted = |text: Option<&str>| text.map_or("null".to_owned(), |text| format!("\"{text}\""));
    let relation = quoted(Some(relation).filter(|relation| !relation.is_empty()));
    format!(
        "{{\"lineage\":{{\"rootThreadId\":\"{root}\",\"parentThreadId\":{},\"relationshipToParent\":{relation}{extra}}}}}",
        quoted(parent)
    )
}

struct SyntheticT3 {
    root: PathBuf,
    main: Connection,
    fork: Connection,
}

impl SyntheticT3 {
    fn new(base: &Path, name: &str, project_root: &Path) -> Self {
        let root = base.join(name);
        fs::create_dir_all(root.join("fork")).expect("fork dir");
        let open = |path: PathBuf, sql: &str| {
            let conn = Connection::open(path).expect("open sqlite");
            conn.execute_batch(&format!("PRAGMA synchronous = OFF; {sql}"))
                .expect("init schema");
            conn
        };
        let main = open(root.join(T3_DB), UMCODE_MAIN_SQL);
        let fork = open(root.join("fork/orchestration.sqlite"), UMCODE_FORK_SQL);
        main.execute(
            "INSERT INTO projection_projects
               (project_id, title, workspace_root, scripts_json, created_at, updated_at)
             VALUES ('p', 'App', ?1, '[]', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z')",
            [pstr(project_root)],
        )
        .expect("project");
        Self { root, main, fork }
    }

    fn path(&self) -> String {
        pstr(&self.root)
    }

    fn v2_thread(
        &self,
        id: &str,
        title: &str,
        updated: &str,
        payload: &str,
        archived_at: Option<&str>,
        deleted_at: Option<&str>,
    ) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_threads
                   (thread_id, project_id, title, default_provider, runtime_mode,
                    interaction_mode, created_at, updated_at, archived_at, deleted_at, payload_json)
                 VALUES (?1, 'p', ?2, 'codex', 'full-access', 'default', '2026-04-01T00:00:00Z',
                         ?3, ?4, ?5, ?6)",
                rusqlite::params![id, title, updated, archived_at, deleted_at, payload],
            )
            .expect("v2 thread");
    }

    fn v2_message(&self, thread: &str, msg_id: &str, role: &str, text: &str, ts: &str) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_messages
                   (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
                 VALUES (?1, ?2, ?3, 0, ?5, ?5, json_object('text', ?4))",
                [msg_id, thread, role, text, ts],
            )
            .expect("v2 message");
    }

    fn v1_thread(&self, id: &str, title: &str, updated: &str) {
        self.main
            .execute(
                "INSERT INTO projection_threads
                   (thread_id, project_id, title, created_at, updated_at, model_selection_json)
                 VALUES (?1, 'p', ?2, '2026-04-01T00:00:00Z', ?3,
                         json_object('provider', 'codex', 'model', 'gpt'))",
                [id, title, updated],
            )
            .expect("v1 thread");
    }

    fn v1_message(&self, thread: &str, msg_id: &str, role: &str, text: &str, ts: &str) {
        self.main
            .execute(
                "INSERT INTO projection_thread_messages
                   (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?5)",
                [msg_id, thread, role, text, ts],
            )
            .expect("v1 message");
    }

    fn subagent_row(&self, id: &str, parent: &str, child: &str, status: &str) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_subagents
                   (subagent_id, thread_id, parent_node_id, provider, child_thread_id,
                    origin, status, started_at, updated_at, payload_json)
                 VALUES (?1, ?2, 'n', 'claude', ?3, 'app', ?4, '2026-04-01T01:00:00Z',
                         '2026-04-01T01:01:00Z', json_object('title', ?1))",
                [id, parent, child, status],
            )
            .expect("subagent row");
    }

    fn member_row(&self, id: &str, parent: &str, root: &str) {
        self.fork
            .execute(
                "INSERT INTO fork_orch_members
                   (thread_id, root_thread_id, parent_thread_id, depth, kind, source, created_at, ended_at)
                 VALUES (?1, ?3, ?2, 1, 'subagent', 'delegate', '2026-04-01T01:00:00Z', '2026-04-01T01:01:00Z')",
                [id, parent, root],
            )
            .expect("member row");
    }

    fn thread_session(&self, thread: &str, provider: &str, native_id: &str) {
        self.main
            .execute(
                "INSERT INTO projection_thread_sessions
                   (thread_id, status, provider_name, provider_session_id, provider_thread_id, updated_at)
                 VALUES (?1, 'idle', ?2, ?3, '', '2026-04-01T01:00:00Z')",
                [thread, provider, native_id],
            )
            .expect("thread session");
    }

    fn provider_session(&self, id: &str, driver: &str, native_id: &str) {
        self.main
            .execute(
                "INSERT INTO orchestration_v2_projection_provider_sessions
                   (provider_session_id, provider, driver, status, updated_at, payload_json)
                 VALUES (?1, 'custom-instance', ?2, 'idle', '2026-04-01T01:00:00Z',
                         json_object('nativeSessionId', ?3))",
                [id, driver, native_id],
            )
            .expect("provider session");
    }
}

fn write_codex_rollout(
    root: &Path,
    file: &str,
    session_id: &str,
    cwd: &str,
    originator: Option<&str>,
    prompt: &str,
) {
    let path = root.join("sessions/2026/04/01").join(file);
    fs::create_dir_all(path.parent().expect("parent")).expect("rollout dir");
    let mut meta = serde_json::json!({
        "id": session_id,
        "cwd": cwd,
    });
    if let Some(originator) = originator {
        meta["originator"] = serde_json::json!(originator);
    }
    let body = [
        serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-04-01T10:00:00Z",
            "payload": meta
        }),
        serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-04-01T10:00:05Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": prompt}]
            }
        }),
    ]
    .map(|line| line.to_string())
    .join("\n");
    fs::write(path, format!("{body}\n")).expect("rollout");
}

fn run_import(
    tx: &mut Tx,
    kind: SourceKind,
    path: &str,
    state_dir: &Path,
    keep_both: bool,
) -> (Vec<v1::ImportItem>, Vec<v1::ImportItem>) {
    let admit = || admit_with_turns(kind, path, state_dir);
    let manifest = preview_import(tx, &preview_req(kind, path), admit())
        .expect("preview")
        .result
        .expect("manifest");
    let previewed = list_manifest_items(tx, &manifest.id);
    let mut stage = stage_req(manifest.clone(), Vec::new());
    if keep_both {
        stage.duplicate_policy = Some(v1::DuplicatePolicy::KeepBoth as i32);
    }
    let staged = stage_import(tx, &stage, admit())
        .expect("stage")
        .result
        .expect("staged");
    commit_import(tx, &commit_req(staged), admit()).expect("commit");
    (previewed, list_manifest_items(tx, &manifest.id))
}

fn thread_disps(items: &[v1::ImportItem]) -> BTreeMap<String, Option<i32>> {
    items_of_kind(items, "thread")
        .into_iter()
        .map(|item| (item.title().to_owned(), item.disposition))
        .collect()
}

fn tree_snapshot(tx: &Tx) -> BTreeMap<String, Vec<(String, String)>> {
    let internal = tx.internal_ref();
    let agents = tx.rows::<v1::Agent>();
    let mut out = BTreeMap::new();
    for (mission_id, mission) in tx.rows::<v1::Mission>() {
        let mut edges: Vec<(String, String)> = agents
            .iter()
            .filter(|(id, _)| {
                internal
                    .agents
                    .get(id.as_str())
                    .is_some_and(|meta| meta.mission_id == *mission_id)
            })
            .map(|(_, agent)| {
                let parent = agent
                    .parent_id
                    .as_deref()
                    .map(|pid| agents[pid].title.clone())
                    .unwrap_or_else(|| "-".to_owned());
                (agent.title.clone(), parent)
            })
            .collect();
        edges.sort();
        out.insert(mission.title.clone(), edges);
    }
    out
}

#[test]
fn t3_first_hides_owned_sessions_across_260_and_archived_threads_and_keeps_real_ones() {
    let tmp = TempDir::new("e2e-t3-first");
    let state_dir = tmp.state_dir();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo");

    let t3 = SyntheticT3::new(tmp.path(), "t3", &repo);
    for idx in 0..260 {
        let id = format!("t-{idx:03}");
        let ts = format!("2026-04-01T{:02}:{:02}:00Z", idx / 60, idx % 60);
        t3.v2_thread(&id, &format!("Umcode {idx:03}"), &ts, "{}", None, None);
        t3.v2_message(&id, &format!("m-{idx:03}"), "user", "hi", &ts);
        if idx == 0 {
            t3.thread_session(&id, "claudeAgent", "owned-first-claude");
            t3.provider_session("ps-0", "codex", "owned-first-codex");
        }
        if idx == 259 {
            t3.thread_session(&id, "claudeAgent", "owned-late-claude");
            t3.provider_session("ps-259", "codex", "owned-late-codex");
        }
    }
    t3.v2_thread(
        "t-archived",
        "Archived Umcode",
        "2026-04-01T05:00:00Z",
        "{}",
        Some("2026-04-01T05:01:00Z"),
        None,
    );
    t3.thread_session("t-archived", "claudeAgent", "owned-archived-claude");
    t3.provider_session("ps-arch", "codex", "owned-archived-codex");

    let claude_root = tmp.path().join("claude");
    let cwd = pstr(&repo);
    for (file, sid, prompt) in [
        ("first.jsonl", "owned-first-claude", "Leaked first claude"),
        ("late.jsonl", "owned-late-claude", "Leaked late claude"),
        (
            "archived.jsonl",
            "owned-archived-claude",
            "Leaked archived claude",
        ),
        ("real.jsonl", "real-claude", "Real Claude Session"),
    ] {
        write_claude_session(&claude_root.join(file), sid, &cwd, prompt);
    }

    let codex_root = tmp.path().join("codex");
    for (file, sid, prompt) in [
        ("first.jsonl", "owned-first-codex", "Leaked first codex"),
        ("late.jsonl", "owned-late-codex", "Leaked late codex"),
        (
            "archived.jsonl",
            "owned-archived-codex",
            "Leaked archived codex",
        ),
        ("real.jsonl", "real-codex", "Real Codex Session"),
    ] {
        write_codex_rollout(&codex_root, file, sid, &cwd, None, prompt);
    }

    with_tx(|tx| {
        run_import(tx, SourceKind::T3Code, &t3.path(), &state_dir, false);
        assert_eq!(tx.rows::<v1::Mission>().len(), 250);
        assert!(
            !tx.rows::<v1::Mission>()
                .values()
                .any(|m| m.title == "Umcode 000")
        );

        let (_, claude_committed) = run_import(
            tx,
            SourceKind::ClaudeCode,
            &pstr(&claude_root),
            &state_dir,
            true,
        );
        let c_disps = thread_disps(&claude_committed);
        assert_eq!(c_disps["Leaked first claude"], SKIPPED);
        assert_eq!(c_disps["Leaked late claude"], SKIPPED);
        assert_eq!(c_disps["Leaked archived claude"], SKIPPED);
        assert_eq!(c_disps["Real Claude Session"], IMPORTED);

        let (_, codex_committed) =
            run_import(tx, SourceKind::Codex, &pstr(&codex_root), &state_dir, true);
        let x_disps = thread_disps(&codex_committed);
        assert_eq!(x_disps["Leaked first codex"], SKIPPED);
        assert_eq!(x_disps["Leaked late codex"], SKIPPED);
        assert_eq!(x_disps["Leaked archived codex"], SKIPPED);
        assert_eq!(x_disps["Real Codex Session"], IMPORTED);

        let titles: BTreeSet<_> = tx
            .rows::<v1::Mission>()
            .values()
            .map(|m| m.title.as_str())
            .collect();
        assert_eq!(titles.len(), 252);
        assert!(titles.contains("Real Claude Session"));
        assert!(titles.contains("Real Codex Session"));
        assert!(!titles.iter().any(|t| t.starts_with("Leaked ")));
    });
}

#[test]
fn depth_one_to_three_children_slot_once_under_v2_and_v1_roots() {
    let tmp = TempDir::new("e2e-trees");
    let state_dir = tmp.state_dir();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo");
    let t3 = SyntheticT3::new(tmp.path(), "t3", &repo);

    t3.v2_thread(
        "v2-root",
        "V2 Root",
        "2026-04-01T02:00:00Z",
        &lineage("v2-root", None, "", ""),
        None,
        None,
    );
    t3.v2_message(
        "v2-root",
        "m-v2-r",
        "user",
        "v2 root task",
        "2026-04-01T02:00:00Z",
    );

    t3.v2_thread(
        "v2-lin-1",
        "V2 Lin 1",
        "2026-04-01T02:01:00Z",
        &lineage("v2-root", Some("v2-root"), "subagent", ""),
        None,
        None,
    );
    t3.v2_message(
        "v2-lin-1",
        "m-v2-1",
        "user",
        "lineage child 1",
        "2026-04-01T02:01:00Z",
    );
    t3.subagent_row("sub-v2-1", "v2-root", "v2-lin-1", "running");

    t3.v2_thread(
        "v2-sub-2",
        "V2 Sub 2",
        "2026-04-01T02:02:00Z",
        &lineage("v2-sub-2", None, "", ""),
        None,
        None,
    );
    t3.v2_message(
        "v2-sub-2",
        "m-v2-2",
        "user",
        "subagent child 2",
        "2026-04-01T02:02:00Z",
    );
    t3.subagent_row("sub-v2-2", "v2-lin-1", "v2-sub-2", "running");

    t3.v2_thread(
        "v2-mem-3",
        "V2 Mem 3",
        "2026-04-01T02:03:00Z",
        "{}",
        None,
        None,
    );
    t3.v2_message(
        "v2-mem-3",
        "m-v2-3",
        "user",
        "member child 3",
        "2026-04-01T02:03:00Z",
    );
    t3.member_row("v2-mem-3", "v2-sub-2", "v2-root");
    t3.subagent_row("sub-v2-3", "v2-sub-2", "v2-mem-3", "running");

    t3.v1_thread("v1-root", "V1 Root", "2026-04-01T03:00:00Z");
    t3.v1_message(
        "v1-root",
        "m-v1-r",
        "user",
        "v1 root task",
        "2026-04-01T03:00:00Z",
    );

    t3.v1_thread("v1-sub-1", "V1 Sub 1", "2026-04-01T03:01:00Z");
    t3.v1_message(
        "v1-sub-1",
        "m-v1-1",
        "user",
        "v1 subagent child 1",
        "2026-04-01T03:01:00Z",
    );
    t3.subagent_row("sub-v1-1", "v1-root", "v1-sub-1", "running");

    t3.v1_thread("v1-mem-2", "V1 Mem 2", "2026-04-01T03:02:00Z");
    t3.v1_message(
        "v1-mem-2",
        "m-v1-2",
        "user",
        "v1 member child 2",
        "2026-04-01T03:02:00Z",
    );
    t3.member_row("v1-mem-2", "v1-sub-1", "v1-root");
    t3.subagent_row("sub-v1-2", "v1-sub-1", "v1-mem-2", "running");

    t3.v2_thread(
        "v1-lin-3",
        "V1 Lin 3",
        "2026-04-01T03:03:00Z",
        &lineage("v1-root", Some("v1-mem-2"), "subagent", ""),
        None,
        None,
    );
    t3.v2_message(
        "v1-lin-3",
        "m-v1-3",
        "user",
        "v1 lineage child 3",
        "2026-04-01T03:03:00Z",
    );
    t3.subagent_row("sub-v1-3", "v1-mem-2", "v1-lin-3", "running");

    with_tx(|tx| {
        run_import(tx, SourceKind::T3Code, &t3.path(), &state_dir, false);
        let missions = tx.rows::<v1::Mission>();
        let mission_titles: BTreeSet<_> = missions.values().map(|m| m.title.as_str()).collect();
        assert_eq!(mission_titles, BTreeSet::from(["V2 Root", "V1 Root"]));

        let agents = tx.rows::<v1::Agent>();
        assert_eq!(agents.len(), 8);

        let by_title = |title: &str| {
            agents
                .values()
                .find(|a| a.title == title)
                .unwrap_or_else(|| panic!("missing agent {title}"))
        };

        for (chain, texts) in [
            (
                [
                    "Coordinator",
                    "V2 Lin 1 · was running",
                    "V2 Sub 2 · was running",
                    "V2 Mem 3 · was running",
                ],
                [
                    "v2 root task",
                    "lineage child 1",
                    "subagent child 2",
                    "member child 3",
                ],
            ),
            (
                [
                    "Coordinator",
                    "V1 Sub 1 · was running",
                    "V1 Mem 2 · was running",
                    "V1 Lin 3 · was running",
                ],
                [
                    "v1 root task",
                    "v1 subagent child 1",
                    "v1 member child 2",
                    "v1 lineage child 3",
                ],
            ),
        ] {
            let mission = missions
                .values()
                .find(|m| {
                    m.title
                        == if chain[1].starts_with("V2") {
                            "V2 Root"
                        } else {
                            "V1 Root"
                        }
                })
                .expect("mission");
            let mission_id = &mission.r#ref.as_ref().expect("ref").id;
            let expected_counts = tx.state().agent_counts(mission_id);
            assert_eq!(mission.counts, Some(expected_counts));
            assert_eq!(expected_counts.waiting, 1);
            assert_eq!(
                expected_counts.waiting
                    + expected_counts.done
                    + expected_counts.failed
                    + expected_counts.stopped
                    + expected_counts.running
                    + expected_counts.queued
                    + expected_counts.needs_you,
                4
            );

            let root = &agents[&mission.root_id];
            let c1 = by_title(chain[1]);
            let c2 = by_title(chain[2]);
            let c3 = by_title(chain[3]);
            assert_eq!(root.child_count, 1);
            assert_eq!(c1.parent_id.as_deref(), Some(id_of(root)));
            assert_eq!(c1.child_count, 1);
            assert_eq!(c2.parent_id.as_deref(), Some(id_of(c1)));
            assert_eq!(c2.child_count, 1);
            assert_eq!(c3.parent_id.as_deref(), Some(id_of(c2)));
            assert_eq!(c3.child_count, 0);

            for (agent, expected_text) in [
                (root, texts[0]),
                (c1, texts[1]),
                (c2, texts[2]),
                (c3, texts[3]),
            ] {
                let turns = transcript_with_labels(tx, agent);
                assert!(
                    turns.iter().any(|(_, _, text)| text == expected_text),
                    "{}: {turns:?}",
                    agent.title
                );
            }
        }
    });
}

#[test]
fn native_first_with_ownership_evidence_matches_t3_first_result() {
    let tmp = TempDir::new("e2e-order");
    let state_dir = tmp.state_dir();
    let repo = tmp.path().join("repo");
    let t3_worktree = tmp.path().join(".t3/worktrees/app/task");
    fs::create_dir_all(&repo).expect("repo");
    fs::create_dir_all(&t3_worktree).expect("t3 worktree");

    let t3 = SyntheticT3::new(tmp.path(), "t3", &repo);
    t3.v2_thread(
        "t-root",
        "T3 Root",
        "2026-04-01T02:00:00Z",
        &lineage("t-root", None, "", ""),
        None,
        None,
    );
    t3.v2_message(
        "t-root",
        "m-r",
        "user",
        "t3 root task",
        "2026-04-01T02:00:00Z",
    );
    t3.thread_session("t-root", "codex", "umcode-codex");
    t3.v2_thread(
        "t-child",
        "T3 Child",
        "2026-04-01T02:01:00Z",
        &lineage("t-root", Some("t-root"), "subagent", ""),
        None,
        None,
    );
    t3.v2_message(
        "t-child",
        "m-c",
        "user",
        "t3 child task",
        "2026-04-01T02:01:00Z",
    );
    t3.subagent_row("sub-c", "t-root", "t-child", "running");
    t3.thread_session("t-child", "claudeAgent", "umcode-claude");

    let claude_root = tmp.path().join("claude");
    write_claude_session(
        &claude_root.join("umcode.jsonl"),
        "umcode-claude",
        &pstr(&t3_worktree),
        "Owned Claude",
    );
    write_claude_session(
        &claude_root.join("real.jsonl"),
        "real-claude",
        &pstr(&repo),
        "Real Claude",
    );

    let codex_root = tmp.path().join("codex");
    write_codex_rollout(
        &codex_root,
        "umcode.jsonl",
        "umcode-codex",
        &pstr(&repo),
        Some("T3 Code"),
        "Owned Codex",
    );
    write_codex_rollout(
        &codex_root,
        "real.jsonl",
        "real-codex",
        &pstr(&repo),
        None,
        "Real Codex",
    );

    let t3_first = with_tx(|tx| {
        run_import(tx, SourceKind::T3Code, &t3.path(), &state_dir, false);
        run_import(
            tx,
            SourceKind::ClaudeCode,
            &pstr(&claude_root),
            &state_dir,
            true,
        );
        run_import(tx, SourceKind::Codex, &pstr(&codex_root), &state_dir, true);
        tree_snapshot(tx)
    });

    let native_first = with_tx(|tx| {
        run_import(
            tx,
            SourceKind::ClaudeCode,
            &pstr(&claude_root),
            &state_dir,
            true,
        );
        run_import(tx, SourceKind::Codex, &pstr(&codex_root), &state_dir, true);
        run_import(tx, SourceKind::T3Code, &t3.path(), &state_dir, false);
        tree_snapshot(tx)
    });

    assert_eq!(native_first, t3_first);
    let titles: BTreeSet<_> = native_first.keys().map(String::as_str).collect();
    assert_eq!(
        titles,
        BTreeSet::from(["Real Claude", "Real Codex", "T3 Root"])
    );
    assert_eq!(native_first["T3 Root"].len(), 2);
}

#[test]
fn partial_family_read_emits_notice_in_preview_and_commit_accepts_it() {
    let tmp = TempDir::new("e2e-partial-family");
    let state_dir = tmp.state_dir();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("repo");

    let t3 = SyntheticT3::new(tmp.path(), "t3", &repo);
    t3.v2_thread(
        "r",
        "Surviving Root",
        "2026-04-01T02:00:00Z",
        "{}",
        None,
        None,
    );
    t3.v2_message("r", "m-r", "user", "keep going", "2026-04-01T02:00:00Z");

    let tx = t3.fork.unchecked_transaction().expect("fork tx");
    for idx in 0..1_000 {
        tx.execute(
            "INSERT INTO fork_orch_members
               (thread_id, root_thread_id, parent_thread_id, depth, kind, source, created_at, ended_at)
             VALUES (?1, 'other', 'other', 1, 'subagent', 'delegate', '1', '2')",
            [format!("m-{idx:04}")],
        )
        .expect("member");
    }
    tx.execute(
        "INSERT INTO fork_orch_members
           (thread_id, root_thread_id, parent_thread_id, depth, kind, source, created_at, ended_at)
         VALUES ('z-bad', 'other', CAST(x'ff' AS TEXT), 1, 'subagent', 'delegate', '1', '2')",
        [],
    )
    .expect("bad member");
    tx.commit().expect("commit fork");

    with_tx(|tx| {
        let (previewed, committed) =
            run_import(tx, SourceKind::T3Code, &t3.path(), &state_dir, false);
        let has_notice = |items: &[v1::ImportItem]| {
            items.iter().any(|item| {
                item.source_path == "notice:umcode_family"
                    && item.item_kind.as_deref() == Some("notice")
            })
        };
        assert!(
            has_notice(&previewed),
            "preview missing notice: {previewed:?}"
        );
        assert!(
            has_notice(&committed),
            "commit missing notice: {committed:?}"
        );
        let titles: Vec<_> = tx
            .rows::<v1::Mission>()
            .values()
            .map(|m| m.title.as_str())
            .collect();
        assert_eq!(titles, ["Surviving Root"]);
    });
}
