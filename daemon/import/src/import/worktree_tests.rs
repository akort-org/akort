// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

static SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "akort-import-wt-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(fs::canonicalize(&path).unwrap_or(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) fn state_dir(&self) -> PathBuf {
        let dir = self.0.join("state");
        fs::create_dir_all(&dir).expect("state dir");
        dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn pstr(path: &Path) -> String {
    path.to_str().expect("utf8 path").to_owned()
}

fn make_git_repo(root: &Path) {
    fs::create_dir_all(root.join(".git")).expect("create .git");
}

fn write_worktree_links(common_git_dir: &Path, wt: &Path, name: &str) {
    let wt_git = common_git_dir.join("worktrees").join(name);
    fs::create_dir_all(&wt_git).expect("create worktree gitdir");
    fs::write(wt_git.join("commondir"), "../..\n").expect("write commondir");
    fs::create_dir_all(wt).expect("create worktree dir");
    fs::write(wt_git.join("gitdir"), format!("{}\n", pstr(&wt.join(".git"))))
        .expect("write gitdir backlink");
    fs::write(wt.join(".git"), format!("gitdir: {}\n", pstr(&wt_git))).expect("write .git file");
}

pub(super) fn make_live_worktree(main: &Path, wt: &Path, name: &str) {
    make_git_repo(main);
    write_worktree_links(&main.join(".git"), wt, name);
}

fn make_bare_repo_worktree(bare_repo: &Path, wt: &Path, name: &str) {
    write_worktree_links(bare_repo, wt, name);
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

pub(super) fn admit_with_turns(kind: SourceKind, source_path: &str, state_dir: &Path) -> Admitted {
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
        for root in plan.projects.iter().filter_map(|p| p.workspace_root.as_deref())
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

pub(super) fn cmd_meta(rev: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta { expected_revision: rev, ..Default::default() })
}

fn run_full_import(kind: SourceKind, source_path: &str, state_dir: &Path) -> CommittedOutcome {
    let mut state = DaemonState::default();
    let admitted = Admitted::from_scan(source::scan(kind, source_path, state_dir));
    let stage_admitted = Admitted::from_scan(source::scan(kind, source_path, state_dir));
    let commit_admitted = admit_with_turns(kind, source_path, state_dir);
    let preview_req = v1::PreviewImportRequest {
        meta: None,
        source_ref: Some(v1::Ref { kind: kind.as_str().into(), id: source_path.into(), revision: 0, ..Default::default() }),
    };
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let mref = preview_import(tx, &preview_req, admitted)?.result.expect("manifest ref");
        let preview_items = store::list_items(tx.sql(), &mref.id, None)
            .expect("list items")
            .into_iter()
            .map(|(_, item)| item)
            .collect();
        let sref = stage_import(tx, &v1::StageImportRequest {
            meta: cmd_meta(mref.revision),
            manifest_ref: Some(mref),
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            selected_item_ids: Vec::new(),
        }, stage_admitted)?.result.expect("staged ref");
        commit_import(tx, &v1::CommitImportRequest { meta: cmd_meta(sref.revision), manifest_ref: Some(sref) }, commit_admitted)?;
        Ok(CommittedOutcome {
            preview_items,
            projects: tx.rows::<v1::Project>().values().cloned().collect(),
            missions: tx.rows::<v1::Mission>().values().cloned().collect(),
        })
    })
    .expect("run import")
    .expect("import accepted")
}

pub(super) fn items_of_kind<'a>(items: &'a [v1::ImportItem], kind: &str) -> Vec<&'a v1::ImportItem> {
    items.iter().filter(|item| item.item_kind.as_deref() == Some(kind)).collect()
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

pub(super) fn write_t3_db(dir: &Path, title_col: &str, body_sql: &str) {
    fs::create_dir_all(dir).expect("t3 dir");
    seed_t3_snapshot_db(&dir.join("statev2.sqlite"), &format!("{}\n{body_sql}", T3_SCHEMA_SQL.replace("{title_col}", title_col)))
        .expect("seed t3 db");
}

fn repo_projects(projects: &[v1::Project]) -> Vec<&v1::Project> {
    projects.iter().filter(|p| p.workspace_ref.as_ref().is_some_and(|w| w.kind != IMPORTED_WORKSPACE_KIND)).collect()
}

#[test]
fn claude_collapses_live_worktree_and_single_file_on_preview_and_commit() {
    let tmp = TempDir::new("claude-live");
    let state_dir = tmp.state_dir();
    let (main_repo, wt_dir) = (tmp.path().join("repos/horizonmc"), tmp.path().join("wt/horizonmc-feat"));
    make_live_worktree(&main_repo, &wt_dir, "feat");
    assert_eq!(classify_workspace(&pstr(&wt_dir), &state_dir), WorkspaceClassification::Repo(pstr(&main_repo)));

    let claude_root = tmp.path().join("claude-src");
    let (main_file, wt_file) = (claude_root.join("projects/p1/s-main.jsonl"), claude_root.join("projects/p1/s-wt.jsonl"));
    write_claude_session(&main_file, "s-main", &pstr(&main_repo), "Main task");
    write_claude_session(&wt_file, "s-wt", &pstr(&wt_dir), "Worktree task");

    let out = run_full_import(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    let thread_items = items_of_kind(&out.preview_items, "thread");
    assert_eq!((proj_items.len(), thread_items.len()), (1, 2));
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    for t in &thread_items {
        assert_eq!((&t.project_key, t.workspace_root.as_deref()), (&proj_items[0].project_key, Some(pstr(&main_repo).as_str())));
    }
    assert_eq!((out.projects.len(), out.missions.len()), (1, 2));
    let pid = out.projects[0].r#ref.as_ref().expect("proj ref").id.clone();
    assert_eq!(out.projects[0].workspace_ref.as_ref().expect("ws").id, pstr(&main_repo));
    assert!(out.missions.iter().all(|m| m.project_id == pid));

    let single = run_full_import(SourceKind::ClaudeCode, &pstr(&wt_file), &state_dir);
    let single_projs = items_of_kind(&single.preview_items, "project");
    assert_eq!((single_projs.len(), single.projects.len()), (1, 1));
    assert_eq!(single_projs[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
}

#[test]
fn codex_collapses_live_worktree_and_single_file_on_preview_and_commit() {
    let tmp = TempDir::new("codex-live");
    let state_dir = tmp.state_dir();
    let (main_repo, wt_dir) = (tmp.path().join("repos/horizonmc"), tmp.path().join("wt/horizonmc-codex"));
    make_live_worktree(&main_repo, &wt_dir, "codex");

    let codex_root = tmp.path().join("codex-src");
    let (main_file, wt_file) = (codex_root.join("sessions/2026/04/01/r-main.jsonl"), codex_root.join("sessions/2026/04/01/r-wt.jsonl"));
    write_codex_rollout(&main_file, "r-main", &pstr(&main_repo), "Main codex");
    write_codex_rollout(&wt_file, "r-wt", &pstr(&wt_dir), "Worktree codex");

    let out = run_full_import(SourceKind::Codex, &pstr(&codex_root), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    let thread_items = items_of_kind(&out.preview_items, "thread");
    assert_eq!((proj_items.len(), thread_items.len()), (1, 2));
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    for t in &thread_items {
        assert_eq!((&t.project_key, t.workspace_root.as_deref()), (&proj_items[0].project_key, Some(pstr(&main_repo).as_str())));
    }
    assert_eq!((out.projects.len(), out.missions.len()), (1, 2));
    let pid = out.projects[0].r#ref.as_ref().expect("proj ref").id.clone();
    assert!(out.missions.iter().all(|m| m.project_id == pid));

    let single = run_full_import(SourceKind::Codex, &pstr(&wt_file), &state_dir);
    let single_projs = items_of_kind(&single.preview_items, "project");
    assert_eq!(single_projs.len(), 1);
    assert_eq!(single_projs[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
}

#[test]
fn ephemeral_worktrees_fold_into_known_parent_or_drop_ghosts() {
    let tmp = TempDir::new("ephemeral");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/akort");
    make_git_repo(&main_repo);
    let claude_wt = main_repo.join(".claude/worktrees/deleted-branch");
    let dot_wt = main_repo.join(".worktrees/deleted-dot");
    let t3_wt = tmp.path().join(".t3/worktrees/akort/t3-deadbeef");
    let ghost_wt = tmp.path().join("missing-home/.claude/worktrees/ghost");

    let claude_root = tmp.path().join("claude-eph");
    for (f, id, ws, title) in [
        ("s1.jsonl", "s1", &main_repo, "Main"),
        ("s2.jsonl", "s2", &claude_wt, "Claude wt"),
        ("s3.jsonl", "s3", &dot_wt, "Dot wt"),
        ("s4.jsonl", "s4", &t3_wt, "T3 wt"),
        ("s5.jsonl", "s5", &ghost_wt, "Ghost wt"),
    ] {
        write_claude_session(&claude_root.join(f), id, &pstr(ws), title);
    }

    let out = run_full_import(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(proj_items[0].workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    let threads = items_of_kind(&out.preview_items, "thread");
    assert_eq!(threads.len(), 5);
    let ghost = threads.iter().find(|t| t.title.as_deref() == Some("Ghost wt")).expect("ghost");
    assert_eq!((ghost.project_key.as_deref(), ghost.workspace_root.as_deref()), (None, None));
    let folded: Vec<_> = threads.iter().filter(|t| t.title.as_deref() != Some("Ghost wt")).collect();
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
    let state_dir = tmp.state_dir();
    let (main_repo, live_wt) = (tmp.path().join("repos/horizonmc"), tmp.path().join("wt/horizonmc-live"));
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
            ('m1', 't-main', 'user', 'hi', '2026-04-01T01:00:00Z'), ('m2', 't-live', 'user', 'hi', '2026-04-01T02:00:00Z'),
            ('m3', 't-eph', 'user', 'hi', '2026-04-01T03:00:00Z'), ('m4', 't-ghost', 'user', 'hi', '2026-04-01T04:00:00Z');",
        main = pstr(&main_repo), live_wt = pstr(&live_wt), eph_t3_wt = pstr(&eph_t3_wt), ghost_t3_wt = pstr(&ghost_t3_wt),
    );
    write_t3_db(&t3_dir, "name", &body);

    let out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!(proj_items.len(), 1);
    assert_eq!((proj_items[0].title.as_deref(), proj_items[0].workspace_root.as_deref()), (Some("horizonmc"), Some(pstr(&main_repo).as_str())));
    let threads = items_of_kind(&out.preview_items, "thread");
    assert_eq!(threads.len(), 4);
    let ghost = threads.iter().find(|t| t.title.as_deref() == Some("Ghost thread")).expect("ghost");
    assert_eq!((ghost.project_key.as_deref(), ghost.workspace_root.as_deref()), (None, None));
    for title in ["Main thread", "Live wt thread", "Eph wt thread"] {
        let t = threads.iter().find(|t| t.title.as_deref() == Some(title)).expect("thread");
        assert_eq!((&t.project_key, t.workspace_root.as_deref()), (&proj_items[0].project_key, Some(pstr(&main_repo).as_str())));
    }
    let repos = repo_projects(&out.projects);
    assert_eq!((repos.len(), repos[0].name.as_str()), (1, "horizonmc"));
    let pid = repos[0].r#ref.as_ref().expect("proj ref").id.clone();
    assert_eq!((out.missions.len(), out.missions.iter().filter(|m| m.project_id == pid).count()), (4, 3));
    assert_ne!(out.missions.iter().find(|m| m.title == "Ghost thread").expect("ghost").project_id, pid);
}

#[test]
fn t3_worktree_only_project_rewrites_root_and_uuid_title_to_main_repo() {
    let tmp = TempDir::new("t3-wt-only");
    let state_dir = tmp.state_dir();
    let (main_repo, live_wt) = (tmp.path().join("repos/horizonmc"), tmp.path().join("wt/horizonmc-only"));
    make_live_worktree(&main_repo, &live_wt, "only");
    let t3_dir = tmp.path().join("t3-only-src");
    let body = format!(
        "INSERT INTO projection_projects VALUES ('e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', 'e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', '{live_wt}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES ('t-only', 'e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1', 'Only thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES ('m1', 't-only', 'user', 'hi', '2026-04-01T01:00:00Z');",
        live_wt = pstr(&live_wt),
    );
    write_t3_db(&t3_dir, "title", &body);
    let out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!((proj_items.len(), out.projects.len()), (1, 1));
    assert_eq!((proj_items[0].title.as_deref(), proj_items[0].workspace_root.as_deref()), (Some("horizonmc"), Some(pstr(&main_repo).as_str())));
    assert_eq!((out.projects[0].name.as_str(), out.projects[0].workspace_ref.as_ref().expect("ws").id.as_str()), ("horizonmc", pstr(&main_repo).as_str()));
}

fn seed_cached_claude_manifest(
    tx: &mut Tx,
    claude_root: &Path,
    extra_main: Option<&Path>,
    wt_dir: &Path,
    state_dir: &Path,
    initial_state: store::State,
) -> (v1::Ref, String, String) {
    let scan = source::scan(SourceKind::ClaudeCode, &pstr(claude_root), state_dir).expect("scan");
    let (old_key, old_title) = snapshots::project_key_from_cwd(&pstr(wt_dir));
    let manifest_id = tx.next_id("import");
    let mut items = Vec::new();
    let mut push_item = |source_path: String, kind: &str, title: String, key: String, ws: String| -> String {
        let id = format!("{manifest_id}:{:06}", items.len());
        items.push(v1::ImportItem {
            r#ref: Some(tx.make_ref(ITEMS, &id, 1)),
            manifest_id: manifest_id.clone(),
            source_path,
            disposition: Some(v1::ImportItemDisposition::New as i32),
            item_kind: Some(kind.into()),
            title: Some(title),
            project_key: Some(key),
            selected: Some(true),
            workspace_root: Some(ws),
            ..Default::default()
        });
        id
    };
    if let Some(main_repo) = extra_main {
        let (ck, ct) = snapshots::project_key_from_cwd(&pstr(main_repo));
        push_item(format!("project:{ck}"), "project", ct, ck, pstr(main_repo));
    }
    let proj_item_id = push_item(format!("project:{old_key}"), "project", old_title, old_key.clone(), pstr(wt_dir));
    let thread_item_id = push_item("thread:projects/p1/s-wt.jsonl".into(), "thread", "Worktree task".into(), old_key, pstr(wt_dir));
    let mut row = store::ImportRow {
        id: manifest_id.clone(),
        actor: tx.actor.to_owned(),
        kind: SourceKind::ClaudeCode,
        path: scan.path.clone(),
        state: store::State::Previewed,
        record: store::ImportRecord {
            manifest: Some(v1::ImportManifest {
                r#ref: Some(tx.make_ref(MANIFESTS, &manifest_id, 1)),
                source_ref: Some(tx.make_ref(SourceKind::ClaudeCode.as_str(), &scan.path, 0)),
                status: Some(store::State::Previewed.status() as i32),
                item_count: items.len() as u64,
                duplicate_count: 0,
                created_at: Some(ts(tx.now)),
            }),
            items,
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            fingerprint: Some(scan.fingerprint),
            created: Vec::new(),
            mission_id: None,
            snapshot_flavor: SourceKind::ClaudeCode.stored_flavor().map(str::to_owned),
            selected_item_ids: vec![proj_item_id.clone(), thread_item_id.clone()],
        },
    };
    let now_ms = tx.now.timestamp_millis();
    store::insert(tx.sql(), &row, now_ms).expect("seed previewed manifest");
    if initial_state == store::State::Staged {
        row.state = store::State::Staged;
        if let Some(m) = row.record.manifest.as_mut() {
            m.status = Some(store::State::Staged.status() as i32);
            if let Some(r) = m.r#ref.as_mut() {
                r.revision = 2;
            }
        }
        store::update(tx.sql(), &row, store::State::Previewed, now_ms).expect("seed staged manifest");
    }
    let manifest_ref = row.record.manifest.as_ref().and_then(|m| m.r#ref.clone()).expect("ref");
    (manifest_ref, proj_item_id, thread_item_id)
}

#[test]
fn cached_prefix_manifest_reconciles_on_stage_commit_and_reuses_existing_parent() {
    let tmp = TempDir::new("cached-prefix");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-feat");
    make_live_worktree(&main_repo, &wt_dir, "feat");
    let claude_root = tmp.path().join("claude-cached");
    write_claude_session(&claude_root.join("projects/p1/s-wt.jsonl"), "s-wt", &pstr(&wt_dir), "Worktree task");

    for (pre_bound, with_canon_row) in [(false, false), (true, false), (false, true)] {
        let mut state = DaemonState::default();
        let stage_adm = Admitted::from_scan(source::scan(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir));
        let commit_adm = admit_with_turns(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
        let (projects, missions) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let existing_id = pre_bound.then(|| create_project(tx, &pstr(&main_repo), REPO_BINDING_KIND).expect("bind").0.id);
            let extra = with_canon_row.then_some(main_repo.as_path());
            let (mref, pid, tid) = seed_cached_claude_manifest(tx, &claude_root, extra, &wt_dir, &state_dir, store::State::Previewed);
            let staged_ref = stage_import(tx, &v1::StageImportRequest {
                meta: Some(v1::CommandMeta { expected_revision: mref.revision, ..Default::default() }),
                manifest_ref: Some(mref),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: vec![pid, tid],
            }, stage_adm)?.result.expect("staged");
            commit_import(tx, &v1::CommitImportRequest {
                meta: Some(v1::CommandMeta { expected_revision: staged_ref.revision, ..Default::default() }),
                manifest_ref: Some(staged_ref),
            }, commit_adm)?;
            let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            let miss: Vec<v1::Mission> = tx.rows::<v1::Mission>().values().cloned().collect();
            if let Some(eid) = existing_id {
                assert_eq!((projs.len(), miss[0].project_id.as_str()), (1, eid.as_str()));
            }
            Ok((projs, miss))
        }).expect("detached").expect("ok");
        assert_eq!(projects.len(), 1);
        let ws = projects[0].workspace_ref.as_ref().expect("ws");
        assert_eq!((ws.kind.as_str(), ws.id.as_str()), (REPO_BINDING_KIND, pstr(&main_repo).as_str()));
        assert_eq!((missions.len(), missions[0].project_id.as_str()), (1, projects[0].r#ref.as_ref().expect("ref").id.as_str()));
    }

    let mut state = DaemonState::default();
    let commit_adm = admit_with_turns(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    let (projects, missions) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let (mref, _, _) = seed_cached_claude_manifest(tx, &claude_root, None, &wt_dir, &state_dir, store::State::Staged);
        commit_import(tx, &v1::CommitImportRequest {
            meta: Some(v1::CommandMeta { expected_revision: mref.revision, ..Default::default() }),
            manifest_ref: Some(mref),
        }, commit_adm)?;
        Ok((tx.rows::<v1::Project>().values().cloned().collect::<Vec<_>>(), tx.rows::<v1::Mission>().values().cloned().collect::<Vec<_>>()))
    }).expect("detached").expect("ok");
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].workspace_ref.as_ref().expect("ws").id, pstr(&main_repo));
    assert_eq!(missions[0].project_id, projects[0].r#ref.as_ref().expect("ref").id);
}

#[test]
fn direct_repo_import_of_live_worktree_binds_parent_repo_root() {
    let tmp = TempDir::new("direct-repo-wt");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-direct");
    make_live_worktree(&main_repo, &wt_dir, "direct");

    let p_scan = source::scan(SourceKind::Repo, &pstr(&wt_dir), &state_dir).expect("scan repo wt");
    assert_eq!(p_scan.path, pstr(&wt_dir));
    assert_eq!(p_scan.resolved_workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
    let dir_scan = source::scan(SourceKind::Dir, &pstr(&wt_dir), &state_dir).expect("scan dir wt");
    assert_eq!(dir_scan.path, pstr(&wt_dir));
    assert_eq!(dir_scan.resolved_workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));

    let mut state = DaemonState::default();
    let p_adm = Admitted::from_scan(Ok(p_scan));
    let s_adm = Admitted::from_scan(source::scan(SourceKind::Repo, &pstr(&wt_dir), &state_dir));
    let c_adm = Admitted::from_scan(source::scan(SourceKind::Repo, &pstr(&wt_dir), &state_dir));
    let p2_adm = Admitted::from_scan(source::scan(SourceKind::Repo, &pstr(&wt_dir), &state_dir));
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let req = v1::PreviewImportRequest {
            meta: None,
            source_ref: Some(v1::Ref { kind: "repo".into(), id: pstr(&wt_dir), revision: 0, ..Default::default() }),
        };
        let mref = preview_import(tx, &req, p_adm)?.result.expect("manifest");
        let items = store::list_items(tx.sql(), &mref.id, None).expect("items");
        assert_eq!(items[0].1.source_path, pstr(&wt_dir));
        assert_eq!(items[0].1.workspace_root.as_deref(), Some(pstr(&main_repo).as_str()));
        let sref = stage_import(tx, &v1::StageImportRequest {
            meta: cmd_meta(mref.revision),
            manifest_ref: Some(mref),
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            selected_item_ids: Vec::new(),
        }, s_adm)?.result.expect("staged");
        commit_import(tx, &v1::CommitImportRequest {
            meta: cmd_meta(sref.revision),
            manifest_ref: Some(sref),
        }, c_adm)?;
        let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        assert_eq!(projs.len(), 1);
        assert_eq!(projs[0].name, "horizonmc");
        assert_eq!(projs[0].workspace_ref.as_ref().expect("ws").id, pstr(&main_repo));
        assert!(project_bound_to(tx.sql(), &pstr(&main_repo))?.is_some());
        assert!(project_bound_to(tx.sql(), &pstr(&wt_dir))?.is_none());
        let dup_ref = preview_import(tx, &req, p2_adm)?.result.expect("dup manifest");
        let dup_items = store::list_items(tx.sql(), &dup_ref.id, None).expect("dup items");
        assert_eq!(dup_items[0].1.disposition, Some(v1::ImportItemDisposition::Duplicate as i32));
        Ok(())
    }).expect("detached").expect("ok");
}

#[test]
fn direct_import_rejects_worktree_whose_parent_escapes_containment() {
    let tmp = TempDir::new("direct-wt-contained");
    let state_dir = tmp.state_dir();
    let main_inside_state = state_dir.join("secret-parent");
    let wt_outside = tmp.path().join("wt/escaped-child");
    make_live_worktree(&main_inside_state, &wt_outside, "escaped");
    assert!(source::scan(SourceKind::Repo, &pstr(&wt_outside), &state_dir).is_err());
    assert!(source::scan(SourceKind::Dir, &pstr(&wt_outside), &state_dir).is_err());
}

#[test]
fn direct_import_rejects_parentless_and_dangling_linked_worktrees() {
    let tmp = TempDir::new("direct-wt-parentless");
    let state_dir = tmp.state_dir();
    let bare = tmp.path().join("bare/horizonmc.git");
    let wt_bare = tmp.path().join("wt/bare-direct");
    make_bare_repo_worktree(&bare, &wt_bare, "direct");

    let bare_dot_git = tmp.path().join("bare-named/.git");
    let wt_bare_dot = tmp.path().join("wt/bare-dotgit-direct");
    make_bare_repo_worktree(&bare_dot_git, &wt_bare_dot, "dotgit");
    fs::write(bare_dot_git.join("config"), "[core]\n\tbare = true\n").expect("write bare config");

    let wt_dangling = tmp.path().join("wt/dangling-direct");
    fs::create_dir_all(&wt_dangling).expect("dangling dir");
    fs::write(
        wt_dangling.join(".git"),
        format!("gitdir: {}\n", pstr(&tmp.path().join("gone/.git/worktrees/dead"))),
    )
    .expect("dangling .git");

    for wt in [&wt_bare, &wt_bare_dot, &wt_dangling] {
        assert!(source::scan(SourceKind::Repo, &pstr(wt), &state_dir).is_err());
        assert!(source::scan(SourceKind::Dir, &pstr(wt), &state_dir).is_err());
    }
}

#[cfg(unix)]
#[test]
fn inspection_error_leaves_workspace_unbound_and_preserves_provenance() {
    let tmp = TempDir::new("inspection-err");
    let state_dir = tmp.state_dir();
    let outside_git = tmp.path().join("outside-git");
    fs::create_dir_all(&outside_git).expect("outside git");
    let bad_repo = tmp.path().join("repos/symlink-git");
    fs::create_dir_all(&bad_repo).expect("bad repo");
    std::os::unix::fs::symlink(&outside_git, bad_repo.join(".git")).expect("symlink .git");

    assert_eq!(classify_workspace(&pstr(&bad_repo), &state_dir), WorkspaceClassification::Imported);
    assert!(source::scan(SourceKind::Repo, &pstr(&bad_repo), &state_dir).is_err());
    assert!(source::scan(SourceKind::Dir, &pstr(&bad_repo), &state_dir).is_err());

    let claude_root = tmp.path().join("claude-symlink");
    write_claude_session(&claude_root.join("s-bad.jsonl"), "s-bad", &pstr(&bad_repo), "Symlink task");
    let claude_out = run_full_import(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    assert!(items_of_kind(&claude_out.preview_items, "project").is_empty());
    let c_thread = items_of_kind(&claude_out.preview_items, "thread")[0];
    assert_eq!((c_thread.project_key.as_deref(), c_thread.workspace_root.as_deref()), (None, None));
    assert!(c_thread.detail.as_deref().unwrap_or("").contains(&pstr(&bad_repo)));
    assert!(repo_projects(&claude_out.projects).is_empty());
    assert_eq!(claude_out.missions.len(), 1);

    let t3_dir = tmp.path().join("t3-symlink");
    let body = format!(
        "INSERT INTO projection_projects VALUES ('p-bad', 'symlink-git', '{bad}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES ('t-bad', 'p-bad', 'Symlink T3', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES ('m1', 't-bad', 'user', 'hi', '2026-04-01T01:00:00Z');",
        bad = pstr(&bad_repo),
    );
    write_t3_db(&t3_dir, "title", &body);
    let t3_out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    assert!(items_of_kind(&t3_out.preview_items, "project").is_empty());
    let t3_thread = items_of_kind(&t3_out.preview_items, "thread")[0];
    assert_eq!((t3_thread.project_key.as_deref(), t3_thread.workspace_root.as_deref()), (None, None));
    assert!(t3_thread.detail.as_deref().unwrap_or("").contains(&pstr(&bad_repo)));
    assert!(repo_projects(&t3_out.projects).is_empty());
    assert_eq!(t3_out.missions.len(), 1);
}

#[test]
fn rootless_t3_untitled_projects_do_not_collide_across_imports() {
    let tmp = TempDir::new("t3-rootless-collision");
    let state_dir = tmp.state_dir();
    let t3_dir = tmp.path().join("t3-rootless");
    let id1 = "aaaaaaaa-1111-4111-8111-111111111111";
    let id2 = "bbbbbbbb-2222-4222-8222-222222222222";
    let body = format!(
        "INSERT INTO projection_projects VALUES
            ('{id1}', '{id1}', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('{id2}', '{id2}', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t1', '{id1}', 'First P1', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z'),
            ('t2', '{id2}', 'First P2', NULL, '2026-04-01T02:00:00Z', '2026-04-01T02:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m1', 't1', 'user', 'hi 1', '2026-04-01T01:00:00Z'),
            ('m2', 't2', 'user', 'hi 2', '2026-04-01T02:00:00Z');"
    );
    write_t3_db(&t3_dir, "title", &body);

    let mut state = DaemonState::default();
    let run_wave = |tx: &mut Tx| -> Result<CommittedOutcome, Rejection> {
        let p_adm = Admitted::from_scan(source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir));
        let s_adm = Admitted::from_scan(source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir));
        let c_adm = admit_with_turns(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
        let req = v1::PreviewImportRequest {
            meta: None,
            source_ref: Some(v1::Ref { kind: "t3_code".into(), id: pstr(&t3_dir), revision: 0, ..Default::default() }),
        };
        let mref = preview_import(tx, &req, p_adm)?.result.expect("manifest");
        let preview_items = store::list_items(tx.sql(), &mref.id, None)
            .expect("items")
            .into_iter()
            .map(|(_, item)| item)
            .collect();
        let sref = stage_import(tx, &v1::StageImportRequest {
            meta: cmd_meta(mref.revision),
            manifest_ref: Some(mref),
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            selected_item_ids: Vec::new(),
        }, s_adm)?.result.expect("staged");
        commit_import(tx, &v1::CommitImportRequest { meta: cmd_meta(sref.revision), manifest_ref: Some(sref) }, c_adm)?;
        Ok(CommittedOutcome {
            preview_items,
            projects: tx.rows::<v1::Project>().values().cloned().collect(),
            missions: tx.rows::<v1::Mission>().values().cloned().collect(),
        })
    };

    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let first = run_wave(tx)?;
        assert_eq!(first.projects.len(), 2);
        let p1 = first.projects.iter().find(|p| p.workspace_ref.as_ref().is_some_and(|w| w.id == format!("t3_code:{id1}"))).expect("p1");
        let p2 = first.projects.iter().find(|p| p.workspace_ref.as_ref().is_some_and(|w| w.id == format!("t3_code:{id2}"))).expect("p2");
        assert_eq!((p1.name.as_str(), p2.name.as_str()), ("Untitled project", "Untitled project"));
        let p1_id = p1.r#ref.as_ref().expect("p1 ref").id.clone();
        let p2_id = p2.r#ref.as_ref().expect("p2 ref").id.clone();
        assert_ne!(p1_id, p2_id);
        assert_eq!(first.missions.iter().find(|m| m.title == "First P1").expect("t1").project_id, p1_id);
        assert_eq!(first.missions.iter().find(|m| m.title == "First P2").expect("t2").project_id, p2_id);

        let conn = rusqlite::Connection::open(t3_dir.join("statev2.sqlite")).expect("open t3 db");
        conn.execute_batch(&format!(
            "INSERT INTO projection_threads VALUES
                ('t1b', '{id1}', 'Second P1', NULL, '2026-04-02T01:00:00Z', '2026-04-02T01:00:00Z'),
                ('t2b', '{id2}', 'Second P2', NULL, '2026-04-02T02:00:00Z', '2026-04-02T02:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                ('m3', 't1b', 'user', 'more 1', '2026-04-02T01:00:00Z'),
                ('m4', 't2b', 'user', 'more 2', '2026-04-02T02:00:00Z');"
        )).expect("insert second wave");
        drop(conn);

        let rescan = source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir).expect("rescan");
        let rescan_plan = rescan.migration.as_ref().expect("plan");
        let empty = HashSet::new();
        for item in rescan.items.iter().filter(|i| i.source_path.starts_with("project:")) {
            assert_eq!(
                snapshot_item_disposition(tx, item, rescan_plan, &empty)?,
                v1::ImportItemDisposition::Duplicate
            );
        }

        let second = run_wave(tx)?;
        assert_eq!(second.projects.len(), 2);
        for proj_item in items_of_kind(&second.preview_items, "project") {
            assert_eq!(proj_item.disposition, Some(v1::ImportItemDisposition::Duplicate as i32));
        }
        assert_eq!(second.missions.len(), 4);
        assert_eq!(second.missions.iter().find(|m| m.title == "Second P1").expect("t1b").project_id, p1_id);
        assert_eq!(second.missions.iter().find(|m| m.title == "Second P2").expect("t2b").project_id, p2_id);
        Ok(())
    }).expect("detached").expect("ok");
}

#[test]
fn bare_repo_linked_worktree_drops_ghost_project_and_retains_detail_provenance() {
    let tmp = TempDir::new("bare-wt");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let bare = tmp.path().join("bare/horizonmc.git");
    let wt_dir = tmp.path().join("wt/bare-checkout");
    make_bare_repo_worktree(&bare, &wt_dir, "checkout");
    assert_eq!(classify_workspace(&pstr(&wt_dir), &state_dir), WorkspaceClassification::Imported);

    let claude_root = tmp.path().join("claude-bare");
    write_claude_session(&claude_root.join("s-bare.jsonl"), "s-bare", &pstr(&wt_dir), "Bare task");
    let claude_out = run_full_import(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    assert!(items_of_kind(&claude_out.preview_items, "project").is_empty());
    let c_thread = items_of_kind(&claude_out.preview_items, "thread")[0];
    assert_eq!((c_thread.project_key.as_deref(), c_thread.workspace_root.as_deref()), (None, None));
    assert!(c_thread.detail.as_deref().unwrap_or("").contains(&pstr(&wt_dir)));
    assert_eq!(claude_out.missions.len(), 1);
    assert!(repo_projects(&claude_out.projects).is_empty());

    let t3_dir = tmp.path().join("t3-bare");
    let body = format!(
        "INSERT INTO projection_projects VALUES ('p-bare', 'bare-checkout', '{wt}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES ('t-bare', 'p-bare', 'Bare T3', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES ('m1', 't-bare', 'user', 'hi', '2026-04-01T01:00:00Z');",
        wt = pstr(&wt_dir),
    );
    write_t3_db(&t3_dir, "title", &body);
    let t3_out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    assert!(items_of_kind(&t3_out.preview_items, "project").is_empty());
    let t3_thread = items_of_kind(&t3_out.preview_items, "thread")[0];
    assert_eq!((t3_thread.project_key.as_deref(), t3_thread.workspace_root.as_deref()), (None, None));
    assert!(t3_thread.detail.as_deref().unwrap_or("").contains(&pstr(&wt_dir)));
    assert_eq!(t3_out.missions.len(), 1);
}

#[test]
fn rootless_t3_titles_fallback_to_name_or_untitled_and_folded_model_and_windows_cwd() {
    let tmp = TempDir::new("t3-titles-model-win");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-model");
    make_live_worktree(&main_repo, &wt_dir, "model");

    let t3_dir = tmp.path().join("t3-titles");
    fs::create_dir_all(&t3_dir).expect("t3 dir");
    let sql = format!(
        "CREATE TABLE projection_projects (
            project_id TEXT PRIMARY KEY, title TEXT, name TEXT, workspace_root TEXT,
            default_model TEXT, created_at TEXT, updated_at TEXT
         );
         CREATE TABLE projection_threads (
            thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
            model TEXT, created_at TEXT, updated_at TEXT
         );
         CREATE TABLE projection_thread_messages (
            message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT
         );
         INSERT INTO projection_projects VALUES
            ('11111111-1111-4111-8111-111111111111', '11111111-1111-4111-8111-111111111111', 'Named Rootless', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('22222222-2222-4222-8222-222222222222', '22222222-2222-4222-8222-222222222222', NULL, NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('p-main', 'horizonmc', NULL, '{main}', 'gpt-5-main', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('p-wt', 'horizonmc-model', NULL, '{wt}', 'claude-opus-wt', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t-wt', 'p-wt', 'WT Model Thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m1', 't-wt', 'user', 'hi', '2026-04-01T01:00:00Z');",
        main = pstr(&main_repo),
        wt = pstr(&wt_dir),
    );
    seed_t3_snapshot_db(&t3_dir.join("statev2.sqlite"), &sql).expect("seed");

    let scan = source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir).expect("scan");
    let plan = scan.migration.as_ref().expect("plan");
    let wt_thread = plan.threads.iter().find(|t| t.thread_id == "t-wt").expect("wt thread");
    assert_eq!(wt_thread.model.as_deref(), Some("claude-opus-wt"));
    assert_eq!(wt_thread.project_key.as_deref(), Some("p-main"));

    let out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    let projs = items_of_kind(&out.preview_items, "project");
    let p1 = projs.iter().find(|p| p.project_key.as_deref() == Some("11111111-1111-4111-8111-111111111111")).expect("p1");
    let p2 = projs.iter().find(|p| p.project_key.as_deref() == Some("22222222-2222-4222-8222-222222222222")).expect("p2");
    assert_eq!(p1.title.as_deref(), Some("Named Rootless"));
    assert_eq!(p2.title.as_deref(), Some("Untitled project"));
    assert!(out.projects.iter().any(|p| p.name == "Named Rootless"));
    assert!(out.projects.iter().any(|p| p.name == "Untitled project"));
    assert!(out.projects.iter().all(|p| !p.name.contains("22222222-2222")));

    let (win_key, win_title) = snapshots::project_key_from_cwd(r"C:\Users\dev\horizonmc");
    assert_eq!(win_title, "horizonmc");
    assert!(win_key.starts_with("horizonmc-"));
}
