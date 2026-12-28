// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "akort-import-wt-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(fs::canonicalize(&path).unwrap_or(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn pstr(path: &Path) -> String {
    path.to_str().expect("utf8 path").to_owned()
}

fn make_git_repo(root: &Path) {
    fs::create_dir_all(root.join(".git")).expect("create .git");
}

fn make_live_worktree(main: &Path, wt: &Path, name: &str) {
    make_git_repo(main);
    let wt_git = main.join(".git/worktrees").join(name);
    fs::create_dir_all(&wt_git).expect("create worktree gitdir");
    fs::write(wt_git.join("commondir"), "../..\n").expect("write commondir");
    fs::create_dir_all(wt).expect("create worktree dir");
    fs::write(wt.join(".git"), format!("gitdir: {}\n", pstr(&wt_git))).expect("write .git file");
}

fn write_claude_session(path: &Path, session_id: &str, cwd: &str, prompt: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create session dir");
    }
    let body = [
        serde_json::json!({"type":"user","sessionId":session_id,"cwd":cwd,"timestamp":"2026-04-01T10:00:00Z","message":{"role":"user","content":prompt}}),
        serde_json::json!({"type":"assistant","sessionId":session_id,"cwd":cwd,"timestamp":"2026-04-01T10:01:00Z","message":{"role":"assistant","model":"claude-sonnet-4-5","content":"Done."}}),
    ]
    .iter()
    .map(|v| serde_json::to_string(v).expect("json"))
    .collect::<Vec<_>>()
    .join("\n");
    fs::write(path, format!("{body}\n")).expect("write claude session");
}

fn write_codex_rollout(path: &Path, session_id: &str, cwd: &str, prompt: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create rollout dir");
    }
    let body = [
        serde_json::json!({"type":"session_meta","timestamp":"2026-04-01T10:00:00Z","payload":{"id":session_id,"cwd":cwd}}),
        serde_json::json!({"type":"response_item","timestamp":"2026-04-01T10:00:05Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":prompt}]}}),
        serde_json::json!({"type":"response_item","timestamp":"2026-04-01T10:00:10Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Ack."}]}}),
    ]
    .iter()
    .map(|v| serde_json::to_string(v).expect("json"))
    .collect::<Vec<_>>()
    .join("\n");
    fs::write(path, format!("{body}\n")).expect("write codex rollout");
}

fn admit_with_turns(kind: SourceKind, source_path: &str, state_dir: &Path) -> Admitted {
    let scan = source::scan(kind, source_path, state_dir).expect("scan source");
    let thread_paths: Vec<String> = scan
        .migration
        .as_ref()
        .map(|p| p.threads.iter().map(|t| t.source_path.clone()).collect())
        .unwrap_or_default();
    let thread_turns = source::load_snapshot_threads_turns(
        kind, Path::new(&scan.path), state_dir, &thread_paths, MAX_MIGRATED_THREAD_MESSAGES,
    )
    .expect("load turns");
    let mut workspace_kinds = BTreeMap::new();
    if let Some(plan) = &scan.migration {
        for root in plan
            .projects
            .iter()
            .filter_map(|p| p.workspace_root.as_deref())
            .chain(plan.threads.iter().filter_map(|t| t.workspace_root.as_deref()))
        {
            workspace_kinds.entry(root.to_owned()).or_insert_with(|| classify_workspace(root, state_dir));
        }
    }
    Admitted { scan: Ok(scan), thread_turns, workspace_kinds }
}

struct CommittedOutcome {
    preview_items: Vec<v1::ImportItem>,
    projects: Vec<v1::Project>,
    missions: Vec<v1::Mission>,
}

fn run_full_import(kind: SourceKind, source_path: &str, state_dir: &Path) -> CommittedOutcome {
    let mut state = DaemonState::default();
    let now = chrono::Utc::now();
    let admitted = Admitted::from_scan(source::scan(kind, source_path, state_dir));
    let stage_admitted = Admitted::from_scan(source::scan(kind, source_path, state_dir));
    let commit_admitted = admit_with_turns(kind, source_path, state_dir);
    let preview_req = v1::PreviewImportRequest {
        meta: None,
        source_ref: Some(v1::Ref {
            kind: kind.as_str().into(),
            id: source_path.into(),
            revision: 0,
            ..Default::default()
        }),
    };
    run_detached(&mut state, "env", now, |tx| {
        let manifest_ref = preview_import(tx, &preview_req, admitted)?
            .result
            .expect("manifest ref");
        let preview_items = store::list_items(tx.sql(), &manifest_ref.id, None)
            .expect("list items")
            .into_iter()
            .map(|(_, item)| item)
            .collect();
        let stage_req = v1::StageImportRequest {
            meta: Some(v1::CommandMeta {
                expected_revision: manifest_ref.revision,
                ..Default::default()
            }),
            manifest_ref: Some(manifest_ref),
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            selected_item_ids: Vec::new(),
        };
        let staged_ref = stage_import(tx, &stage_req, stage_admitted)?
            .result
            .expect("staged ref");
        let commit_req = v1::CommitImportRequest {
            meta: Some(v1::CommandMeta {
                expected_revision: staged_ref.revision,
                ..Default::default()
            }),
            manifest_ref: Some(staged_ref),
        };
        commit_import(tx, &commit_req, commit_admitted)?;
        let projects = tx.rows::<v1::Project>().values().cloned().collect();
        let missions = tx.rows::<v1::Mission>().values().cloned().collect();
        Ok(CommittedOutcome {
            preview_items,
            projects,
            missions,
        })
    })
    .expect("run import")
    .expect("import accepted")
}

fn items_of_kind<'a>(items: &'a [v1::ImportItem], kind: &str) -> Vec<&'a v1::ImportItem> {
    items
        .iter()
        .filter(|item| item.item_kind.as_deref() == Some(kind))
        .collect()
}

const T3_SCHEMA_SQL: &str = "
    CREATE TABLE projection_projects (
        project_id TEXT PRIMARY KEY, {title_col} TEXT, workspace_root TEXT,
        default_model TEXT, created_at TEXT, updated_at TEXT
    );
    CREATE TABLE projection_threads (
        thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
        model TEXT, created_at TEXT, updated_at TEXT
    );
    CREATE TABLE projection_thread_messages (
        message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT
    );";

fn write_t3_db(dir: &Path, title_col: &str, body_sql: &str) {
    fs::create_dir_all(dir).expect("t3 dir");
    let schema = T3_SCHEMA_SQL.replace("{title_col}", title_col);
    seed_t3_snapshot_db(&dir.join("statev2.sqlite"), &format!("{schema}\n{body_sql}"))
        .expect("seed t3 db");
}

fn repo_projects(projects: &[v1::Project]) -> Vec<&v1::Project> {
    projects
        .iter()
        .filter(|p| p.workspace_ref.as_ref().is_some_and(|w| w.kind != IMPORTED_WORKSPACE_KIND))
        .collect()
}

#[test]
fn claude_collapses_live_worktree_and_single_file_on_preview_and_commit() {
    let tmp = TempDir::new("claude-live");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-feat");
    make_live_worktree(&main_repo, &wt_dir, "feat");

    assert_eq!(
        classify_workspace(&pstr(&wt_dir), &state_dir),
        WorkspaceClassification::Repo(pstr(&main_repo))
    );

    let claude_root = tmp.path().join("claude-src");
    let main_file = claude_root.join("projects/p1/s-main.jsonl");
    let wt_file = claude_root.join("projects/p1/s-wt.jsonl");
    write_claude_session(&main_file, "s-main", &pstr(&main_repo), "Main task");
    write_claude_session(&wt_file, "s-wt", &pstr(&wt_dir), "Worktree task");

    let out = run_full_import(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    let thread_items = items_of_kind(&out.preview_items, "thread");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    assert_eq!(thread_items.len(), 2);
    for t in &thread_items {
        assert_eq!(t.project_key, proj_items[0].project_key);
        assert_eq!(t.workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    }
    assert_eq!(out.projects.len(), 1);
    let pid = out.projects[0].r#ref.as_ref().expect("proj ref").id.clone();
    assert_eq!(out.projects[0].workspace_ref.as_ref().expect("ws").id, pstr(&main_repo));
    assert_eq!(out.missions.len(), 2);
    assert!(out.missions.iter().all(|m| m.project_id == pid));

    let single = run_full_import(SourceKind::ClaudeCode, &pstr(&wt_file), &state_dir);
    let single_projs = items_of_kind(&single.preview_items, "project");
    assert_eq!(single_projs.len(), 1);
    assert_eq!(single_projs[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    assert_eq!(single.projects.len(), 1);
}

#[test]
fn codex_collapses_live_worktree_and_single_file_on_preview_and_commit() {
    let tmp = TempDir::new("codex-live");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-codex");
    make_live_worktree(&main_repo, &wt_dir, "codex");

    let codex_root = tmp.path().join("codex-src");
    let main_file = codex_root.join("sessions/2026/04/01/r-main.jsonl");
    let wt_file = codex_root.join("sessions/2026/04/01/r-wt.jsonl");
    write_codex_rollout(&main_file, "r-main", &pstr(&main_repo), "Main codex");
    write_codex_rollout(&wt_file, "r-wt", &pstr(&wt_dir), "Worktree codex");

    let out = run_full_import(SourceKind::Codex, &pstr(&codex_root), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    let thread_items = items_of_kind(&out.preview_items, "thread");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    assert_eq!(thread_items.len(), 2);
    for t in &thread_items {
        assert_eq!(t.project_key, proj_items[0].project_key);
        assert_eq!(t.workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    }
    assert_eq!(out.projects.len(), 1);
    let pid = out.projects[0].r#ref.as_ref().expect("proj ref").id.clone();
    assert_eq!(out.missions.len(), 2);
    assert!(out.missions.iter().all(|m| m.project_id == pid));

    let single = run_full_import(SourceKind::Codex, &pstr(&wt_file), &state_dir);
    let single_projs = items_of_kind(&single.preview_items, "project");
    assert_eq!(single_projs.len(), 1);
    assert_eq!(single_projs[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
}

#[test]
fn ephemeral_worktrees_fold_into_known_parent_or_drop_ghosts() {
    let tmp = TempDir::new("ephemeral");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let main_repo = tmp.path().join("repos/akort");
    make_git_repo(&main_repo);
    let claude_wt = main_repo.join(".claude/worktrees/deleted-branch");
    let dot_wt = main_repo.join(".worktrees/deleted-dot");
    let t3_wt = tmp.path().join(".t3/worktrees/akort/t3-deadbeef");
    let ghost_wt = tmp.path().join("missing-home/.claude/worktrees/ghost");

    let claude_root = tmp.path().join("claude-eph");
    write_claude_session(&claude_root.join("s1.jsonl"), "s1", &pstr(&main_repo), "Main");
    write_claude_session(&claude_root.join("s2.jsonl"), "s2", &pstr(&claude_wt), "Claude wt");
    write_claude_session(&claude_root.join("s3.jsonl"), "s3", &pstr(&dot_wt), "Dot wt");
    write_claude_session(&claude_root.join("s4.jsonl"), "s4", &pstr(&t3_wt), "T3 wt");
    write_claude_session(&claude_root.join("s5.jsonl"), "s5", &pstr(&ghost_wt), "Ghost wt");

    let out = run_full_import(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));

    let threads = items_of_kind(&out.preview_items, "thread");
    assert_eq!(threads.len(), 5);
    let ghost = threads
        .iter()
        .find(|t| t.title.as_deref() == Some("Ghost wt"))
        .expect("ghost thread");
    assert_eq!(ghost.project_key, None);
    assert_eq!(ghost.workspace_root, None);
    let folded: Vec<_> = threads
        .iter()
        .filter(|t| t.title.as_deref() != Some("Ghost wt"))
        .collect();
    assert_eq!(folded.len(), 4);
    assert!(folded.iter().all(|t| t.project_key == proj_items[0].project_key));
    let repos = repo_projects(&out.projects);
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].workspace_ref.as_ref().expect("ws").id, pstr(&main_repo));
    assert!(out.projects.iter().all(|p| p.workspace_ref.as_ref().is_some_and(|w| w.id != pstr(&ghost_wt))));
}

#[test]
fn t3_collapses_worktrees_drops_ghosts_and_replaces_raw_uuid_titles() {
    let tmp = TempDir::new("t3-collapse");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let main_repo = tmp.path().join("repos/horizonmc");
    let live_wt = tmp.path().join("wt/horizonmc-live");
    make_live_worktree(&main_repo, &live_wt, "live");
    let eph_t3_wt = tmp.path().join(".t3/worktrees/horizonmc/t3-1234abcd");
    let ghost_t3_wt = tmp.path().join(".t3/worktrees/no-such-repo/t3-dead0000");

    let t3_dir = tmp.path().join("t3-src");
    let body = format!(
        "INSERT INTO projection_projects VALUES
            ('e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', 'e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', '{main}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('p-live-wt', '', '{live_wt}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('p-eph-wt', 't3-1234abcd', '{eph_t3_wt}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('p-ghost', 't3-dead0000', '{ghost_t3_wt}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t-main', 'e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', 'Main thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z'),
            ('t-live', 'p-live-wt', 'Live wt thread', NULL, '2026-04-01T02:00:00Z', '2026-04-01T02:00:00Z'),
            ('t-eph', 'p-eph-wt', 'Eph wt thread', NULL, '2026-04-01T03:00:00Z', '2026-04-01T03:00:00Z'),
            ('t-ghost', 'p-ghost', 'Ghost thread', NULL, '2026-04-01T04:00:00Z', '2026-04-01T04:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m1', 't-main', 'user', 'hi', '2026-04-01T01:00:00Z'),
            ('m2', 't-live', 'user', 'hi', '2026-04-01T02:00:00Z'),
            ('m3', 't-eph', 'user', 'hi', '2026-04-01T03:00:00Z'),
            ('m4', 't-ghost', 'user', 'hi', '2026-04-01T04:00:00Z');",
        main = pstr(&main_repo),
        live_wt = pstr(&live_wt),
        eph_t3_wt = pstr(&eph_t3_wt),
        ghost_t3_wt = pstr(&ghost_t3_wt),
    );
    write_t3_db(&t3_dir, "name", &body);

    let out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(proj_items[0].title.as_deref(), Some("horizonmc"));
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));

    let threads = items_of_kind(&out.preview_items, "thread");
    assert_eq!(threads.len(), 4);
    let ghost = threads.iter().find(|t| t.title.as_deref() == Some("Ghost thread")).expect("ghost");
    assert_eq!((ghost.project_key.as_deref(), ghost.workspace_root.as_deref()), (None, None));
    for title in ["Main thread", "Live wt thread", "Eph wt thread"] {
        let t = threads.iter().find(|t| t.title.as_deref() == Some(title)).expect("thread");
        assert_eq!(t.project_key, proj_items[0].project_key);
        assert_eq!(t.workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    }

    let repos = repo_projects(&out.projects);
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].name, "horizonmc");
    let pid = repos[0].r#ref.as_ref().expect("proj ref").id.clone();
    assert_eq!(out.missions.len(), 4);
    assert_eq!(out.missions.iter().filter(|m| m.project_id == pid).count(), 3);
    let ghost_mission = out.missions.iter().find(|m| m.title == "Ghost thread").expect("ghost");
    assert_ne!(ghost_mission.project_id, pid);
}

#[test]
fn t3_worktree_only_project_rewrites_root_and_uuid_title_to_main_repo() {
    let tmp = TempDir::new("t3-wt-only");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let main_repo = tmp.path().join("repos/horizonmc");
    let live_wt = tmp.path().join("wt/horizonmc-only");
    make_live_worktree(&main_repo, &live_wt, "only");

    let t3_dir = tmp.path().join("t3-only-src");
    let body = format!(
        "INSERT INTO projection_projects VALUES
            ('e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', 'e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', '{live_wt}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t-only', 'e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', 'Only thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m1', 't-only', 'user', 'hi', '2026-04-01T01:00:00Z');",
        live_wt = pstr(&live_wt),
    );
    write_t3_db(&t3_dir, "title", &body);

    let out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(proj_items[0].title.as_deref(), Some("horizonmc"));
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    assert_eq!(out.projects.len(), 1);
    assert_eq!(out.projects[0].name, "horizonmc");
    assert_eq!(out.projects[0].workspace_ref.as_ref().expect("ws").id, pstr(&main_repo));
}
