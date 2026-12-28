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
    fs::write(
        wt_git.join("gitdir"),
        format!("{}\n", pstr(&wt.join(".git"))),
    )
    .expect("write gitdir backlink");
    fs::write(wt.join(".git"), format!("gitdir: {}\n", pstr(&wt_git))).expect("write .git file");
}

pub(super) fn make_live_worktree(main: &Path, wt: &Path, name: &str) {
    make_git_repo(main);
    write_worktree_links(&main.join(".git"), wt, name);
}

pub(super) fn make_bare_repo_worktree(bare_repo: &Path, wt: &Path, name: &str) {
    write_worktree_links(bare_repo, wt, name);
}

pub(super) fn write_claude_session(path: &Path, session_id: &str, cwd: &str, prompt: &str) {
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
        kind,
        Path::new(&scan.path),
        state_dir,
        &thread_paths,
        MAX_MIGRATED_THREAD_MESSAGES,
    )
    .expect("load turns");
    let mut workspace_kinds = BTreeMap::new();
    if let Some(plan) = &scan.migration {
        for root in plan
            .projects
            .iter()
            .filter_map(|p| p.workspace_root.as_deref())
            .chain(
                plan.threads
                    .iter()
                    .filter_map(|t| t.workspace_root.as_deref()),
            )
        {
            workspace_kinds
                .entry(root.to_owned())
                .or_insert_with(|| classify_workspace(root, state_dir));
        }
    }
    Admitted {
        scan: Ok(scan),
        thread_turns,
        workspace_kinds,
    }
}

struct CommittedOutcome {
    preview_items: Vec<v1::ImportItem>,
    projects: Vec<v1::Project>,
    missions: Vec<v1::Mission>,
}

pub(super) fn cmd_meta(rev: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        expected_revision: rev,
        ..Default::default()
    })
}

pub(super) fn preview_req(kind: SourceKind, path: &str) -> v1::PreviewImportRequest {
    v1::PreviewImportRequest {
        meta: None,
        source_ref: Some(v1::Ref {
            kind: kind.as_str().into(),
            id: path.into(),
            revision: 0,
            ..Default::default()
        }),
    }
}

pub(super) fn stage_req(mref: v1::Ref, selected: Vec<String>) -> v1::StageImportRequest {
    v1::StageImportRequest {
        meta: cmd_meta(mref.revision),
        manifest_ref: Some(mref),
        duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
        selected_item_ids: selected,
    }
}

pub(super) fn commit_req(sref: v1::Ref) -> v1::CommitImportRequest {
    v1::CommitImportRequest {
        meta: cmd_meta(sref.revision),
        manifest_ref: Some(sref),
    }
}

pub(super) fn list_manifest_items(tx: &Tx, id: &str) -> Vec<v1::ImportItem> {
    store::list_items(tx.sql(), id, None)
        .expect("list items")
        .into_iter()
        .map(|(_, item)| item)
        .collect()
}

pub(super) fn run_snapshot_wave(
    tx: &mut Tx,
    kind: SourceKind,
    source_path: &str,
    state_dir: &Path,
) -> Result<(Vec<v1::ImportItem>, Vec<v1::ImportItem>), Rejection> {
    let p_adm = Admitted::from_scan(source::scan(kind, source_path, state_dir));
    let s_adm = Admitted::from_scan(source::scan(kind, source_path, state_dir));
    let c_adm = admit_with_turns(kind, source_path, state_dir);
    let mref = preview_import(tx, &preview_req(kind, source_path), p_adm)?
        .result
        .expect("manifest");
    let preview_items = list_manifest_items(tx, &mref.id);
    let sref = stage_import(tx, &stage_req(mref, Vec::new()), s_adm)?
        .result
        .expect("staged");
    commit_import(tx, &commit_req(sref.clone()), c_adm)?;
    Ok((preview_items, list_manifest_items(tx, &sref.id)))
}

fn run_full_import(kind: SourceKind, source_path: &str, state_dir: &Path) -> CommittedOutcome {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let (preview_items, _) = run_snapshot_wave(tx, kind, source_path, state_dir)?;
        Ok(CommittedOutcome {
            preview_items,
            projects: tx.rows::<v1::Project>().values().cloned().collect(),
            missions: tx.rows::<v1::Mission>().values().cloned().collect(),
        })
    })
    .expect("run import")
    .expect("import accepted")
}

pub(super) fn items_of_kind<'a>(
    items: &'a [v1::ImportItem],
    kind: &str,
) -> Vec<&'a v1::ImportItem> {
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

pub(super) fn write_t3_db(dir: &Path, title_col: &str, body_sql: &str) {
    fs::create_dir_all(dir).expect("t3 dir");
    seed_t3_snapshot_db(
        &dir.join("statev2.sqlite"),
        &format!(
            "{}\n{body_sql}",
            T3_SCHEMA_SQL.replace("{title_col}", title_col)
        ),
    )
    .expect("seed t3 db");
}

fn repo_projects(projects: &[v1::Project]) -> Vec<&v1::Project> {
    projects
        .iter()
        .filter(|p| {
            p.workspace_ref
                .as_ref()
                .is_some_and(|w| w.kind != IMPORTED_WORKSPACE_KIND)
        })
        .collect()
}

fn assert_collapsed_to_main(out: &CommittedOutcome, main: &str, threads: usize) {
    let projs = items_of_kind(&out.preview_items, "project");
    let t_items = items_of_kind(&out.preview_items, "thread");
    assert_eq!((projs.len(), t_items.len()), (1, threads));
    assert_eq!(projs[0].workspace_root.as_deref(), Some(main));
    for t in &t_items {
        assert_eq!(t.project_key, projs[0].project_key);
        assert_eq!(t.workspace_root.as_deref(), Some(main));
    }
    assert_eq!((out.projects.len(), out.missions.len()), (1, threads));
    let pid = &out.projects[0].r#ref.as_ref().expect("ref").id;
    assert_eq!(out.projects[0].workspace_ref.as_ref().expect("ws").id, main);
    assert!(out.missions.iter().all(|m| &m.project_id == pid));
}

fn find_item_title<'a>(items: &'a [&'a v1::ImportItem], title: &str) -> &'a v1::ImportItem {
    items
        .iter()
        .copied()
        .find(|t| t.title.as_deref() == Some(title))
        .expect(title)
}

fn find_item_key<'a>(items: &'a [&'a v1::ImportItem], key: &str) -> &'a v1::ImportItem {
    items
        .iter()
        .copied()
        .find(|p| p.project_key.as_deref() == Some(key))
        .expect(key)
}

fn find_mission_pid<'a>(missions: &'a [v1::Mission], title: &str) -> &'a str {
    &missions
        .iter()
        .find(|m| m.title == title)
        .expect(title)
        .project_id
}

fn tx_mission_pid(tx: &Tx, title: &str) -> String {
    tx.rows::<v1::Mission>()
        .values()
        .find(|m| m.title == title)
        .expect(title)
        .project_id
        .clone()
}

fn find_project_by_ws<'a>(projects: &'a [v1::Project], ws_id: &str) -> &'a v1::Project {
    projects
        .iter()
        .find(|p| p.workspace_ref.as_ref().is_some_and(|w| w.id == ws_id))
        .expect(ws_id)
}

fn assert_unbound_with_provenance(out: &CommittedOutcome, expected_ws: &str) {
    assert!(items_of_kind(&out.preview_items, "project").is_empty());
    let thread = items_of_kind(&out.preview_items, "thread")[0];
    assert_eq!(thread.project_key.as_deref(), None);
    assert_eq!(thread.workspace_root.as_deref(), None);
    assert!(thread.detail.as_deref().unwrap_or("").contains(expected_ws));
    assert!(repo_projects(&out.projects).is_empty());
    assert_eq!(out.missions.len(), 1);
}

fn assert_claude_and_t3_unbound(tmp: &TempDir, state_dir: &Path, ws: &Path, tag: &str) {
    let ws_s = pstr(ws);
    let claude_root = tmp.path().join(format!("claude-{tag}"));
    write_claude_session(&claude_root.join("s.jsonl"), "s1", &ws_s, "Task");
    let claude_out = run_full_import(SourceKind::ClaudeCode, &pstr(&claude_root), state_dir);
    assert_unbound_with_provenance(&claude_out, &ws_s);

    let t3_dir = tmp.path().join(format!("t3-{tag}"));
    write_t3_db(
        &t3_dir,
        "title",
        &format!(
            "INSERT INTO projection_projects VALUES ('p1', '{tag}', '{ws_s}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
             INSERT INTO projection_threads VALUES ('t1', 'p1', 'T3 task', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
             INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '2026-04-01T01:00:00Z');"
        ),
    );
    let t3_out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), state_dir);
    assert_unbound_with_provenance(&t3_out, &ws_s);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn seed_cached_claude_manifest_custom(
    tx: &mut Tx,
    claude_root: &Path,
    state_dir: &Path,
    extra_main: Option<&Path>,
    proj_key: &str,
    proj_title: &str,
    ws: &str,
    thread_source: &str,
    thread_title: &str,
    initial_state: store::State,
) -> (v1::Ref, String, String) {
    let scan = source::scan(SourceKind::ClaudeCode, &pstr(claude_root), state_dir).expect("scan");
    let mid = tx.next_id("import");
    let mut items = Vec::new();
    let mut push = |src: String, kind: &str, title: String, key: String, root: String| -> String {
        let id = format!("{mid}:{:06}", items.len());
        items.push(v1::ImportItem {
            r#ref: Some(tx.make_ref(ITEMS, &id, 1)),
            manifest_id: mid.clone(),
            source_path: src,
            disposition: Some(v1::ImportItemDisposition::New as i32),
            item_kind: Some(kind.into()),
            title: Some(title),
            project_key: Some(key),
            selected: Some(true),
            workspace_root: Some(root),
            ..Default::default()
        });
        id
    };
    if let Some(main_repo) = extra_main {
        let (ck, ct) = snapshots::project_key_from_cwd(&pstr(main_repo));
        push(format!("project:{ck}"), "project", ct, ck, pstr(main_repo));
    }
    let pid = push(
        format!("project:{proj_key}"),
        "project",
        proj_title.to_owned(),
        proj_key.to_owned(),
        ws.to_owned(),
    );
    let tid = push(
        thread_source.to_owned(),
        "thread",
        thread_title.to_owned(),
        proj_key.to_owned(),
        ws.to_owned(),
    );
    let mut row = store::ImportRow {
        id: mid.clone(),
        actor: tx.actor.to_owned(),
        kind: SourceKind::ClaudeCode,
        path: scan.path.clone(),
        state: store::State::Previewed,
        record: store::ImportRecord {
            manifest: Some(v1::ImportManifest {
                r#ref: Some(tx.make_ref(MANIFESTS, &mid, 1)),
                source_ref: Some(tx.make_ref("claude_code", &scan.path, 0)),
                status: Some(store::State::Previewed.status() as i32),
                item_count: items.len() as u64,
                created_at: Some(ts(tx.now)),
                ..Default::default()
            }),
            items,
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            fingerprint: Some(scan.fingerprint),
            snapshot_flavor: Some("claude_code".into()),
            selected_item_ids: vec![pid.clone(), tid.clone()],
            ..Default::default()
        },
    };
    let now_ms = tx.now.timestamp_millis();
    store::insert(tx.sql(), &row, now_ms).expect("seed previewed");
    if initial_state == store::State::Staged {
        row.state = store::State::Staged;
        if let Some(m) = row.record.manifest.as_mut() {
            m.status = Some(store::State::Staged.status() as i32);
            if let Some(r) = m.r#ref.as_mut() {
                r.revision = 2;
            }
        }
        store::update(tx.sql(), &row, store::State::Previewed, now_ms).expect("seed staged");
    }
    let mref = row.record.manifest.expect("m").r#ref.expect("ref");
    (mref, pid, tid)
}

#[test]
fn claude_collapses_live_worktree_and_single_file_on_preview_and_commit() {
    let tmp = TempDir::new("claude-live");
    let state_dir = tmp.state_dir();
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
    assert_collapsed_to_main(&out, &pstr(&main_repo), 2);
    let single = run_full_import(SourceKind::ClaudeCode, &pstr(&wt_file), &state_dir);
    assert_collapsed_to_main(&single, &pstr(&main_repo), 1);
}

#[test]
fn codex_collapses_live_worktree_and_single_file_on_preview_and_commit() {
    let tmp = TempDir::new("codex-live");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-codex");
    make_live_worktree(&main_repo, &wt_dir, "codex");
    let codex_root = tmp.path().join("codex-src");
    let main_file = codex_root.join("sessions/2026/04/01/r-main.jsonl");
    let wt_file = codex_root.join("sessions/2026/04/01/r-wt.jsonl");
    write_codex_rollout(&main_file, "r-main", &pstr(&main_repo), "Main codex");
    write_codex_rollout(&wt_file, "r-wt", &pstr(&wt_dir), "Worktree codex");

    let out = run_full_import(SourceKind::Codex, &pstr(&codex_root), &state_dir);
    assert_collapsed_to_main(&out, &pstr(&main_repo), 2);
    let single = run_full_import(SourceKind::Codex, &pstr(&wt_file), &state_dir);
    assert_collapsed_to_main(&single, &pstr(&main_repo), 1);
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
    let main_s = pstr(&main_repo);
    let ghost_s = pstr(&ghost_wt);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(
        proj_items[0].workspace_root.as_deref(),
        Some(main_s.as_str())
    );
    let threads = items_of_kind(&out.preview_items, "thread");
    assert_eq!(threads.len(), 5);
    let ghost = find_item_title(&threads, "Ghost wt");
    assert_eq!(ghost.project_key.as_deref(), None);
    assert_eq!(ghost.workspace_root.as_deref(), None);
    let folded: Vec<_> = threads
        .iter()
        .filter(|t| t.title.as_deref() != Some("Ghost wt"))
        .collect();
    assert_eq!(folded.len(), 4);
    assert!(
        folded
            .iter()
            .all(|t| t.project_key == proj_items[0].project_key)
    );
    let repos = repo_projects(&out.projects);
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].workspace_ref.as_ref().expect("ws").id, main_s);
    assert!(
        out.projects
            .iter()
            .all(|p| p.workspace_ref.as_ref().is_some_and(|w| w.id != ghost_s))
    );
}

#[test]
fn t3_collapses_worktrees_drops_ghosts_and_replaces_raw_uuid_titles() {
    let tmp = TempDir::new("t3-collapse");
    let state_dir = tmp.state_dir();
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
            ('m1', 't-main', 'user', 'hi', '2026-04-01T01:00:00Z'), ('m2', 't-live', 'user', 'hi', '2026-04-01T02:00:00Z'),
            ('m3', 't-eph', 'user', 'hi', '2026-04-01T03:00:00Z'), ('m4', 't-ghost', 'user', 'hi', '2026-04-01T04:00:00Z');",
        main = pstr(&main_repo), live_wt = pstr(&live_wt), eph_t3_wt = pstr(&eph_t3_wt), ghost_t3_wt = pstr(&ghost_t3_wt),
    );
    write_t3_db(&t3_dir, "name", &body);

    let out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    let main_s = pstr(&main_repo);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!(proj_items.len(), 1);
    assert_eq!(proj_items[0].title.as_deref(), Some("horizonmc"));
    assert_eq!(
        proj_items[0].workspace_root.as_deref(),
        Some(main_s.as_str())
    );
    let threads = items_of_kind(&out.preview_items, "thread");
    assert_eq!(threads.len(), 4);
    let ghost = find_item_title(&threads, "Ghost thread");
    assert_eq!(ghost.project_key.as_deref(), None);
    assert_eq!(ghost.workspace_root.as_deref(), None);
    for title in ["Main thread", "Live wt thread", "Eph wt thread"] {
        let t = find_item_title(&threads, title);
        assert_eq!(t.project_key, proj_items[0].project_key);
        assert_eq!(t.workspace_root.as_deref(), Some(main_s.as_str()));
    }
    let repos = repo_projects(&out.projects);
    assert_eq!((repos.len(), repos[0].name.as_str()), (1, "horizonmc"));
    let pid = &repos[0].r#ref.as_ref().expect("proj ref").id;
    assert_eq!(out.missions.len(), 4);
    assert_eq!(
        out.missions.iter().filter(|m| &m.project_id == pid).count(),
        3
    );
    assert_ne!(find_mission_pid(&out.missions, "Ghost thread"), pid);
}

#[test]
fn t3_worktree_only_project_rewrites_root_and_uuid_title_to_main_repo() {
    let tmp = TempDir::new("t3-wt-only");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let live_wt = tmp.path().join("wt/horizonmc-only");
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
    let main_s = pstr(&main_repo);
    let proj_items = items_of_kind(&out.preview_items, "project");
    assert_eq!((proj_items.len(), out.projects.len()), (1, 1));
    assert_eq!(proj_items[0].title.as_deref(), Some("horizonmc"));
    assert_eq!(
        proj_items[0].workspace_root.as_deref(),
        Some(main_s.as_str())
    );
    assert_eq!(out.projects[0].name, "horizonmc");
    assert_eq!(
        out.projects[0].workspace_ref.as_ref().expect("ws").id,
        main_s
    );
}

#[test]
fn cached_prefix_manifest_reconciles_on_stage_commit_and_reuses_existing_parent() {
    let tmp = TempDir::new("cached-prefix");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-feat");
    make_live_worktree(&main_repo, &wt_dir, "feat");
    let claude_root = tmp.path().join("claude-cached");
    let wt_s = pstr(&wt_dir);
    let main_s = pstr(&main_repo);
    let root_s = pstr(&claude_root);
    write_claude_session(
        &claude_root.join("projects/p1/s-wt.jsonl"),
        "s-wt",
        &wt_s,
        "Worktree task",
    );
    let (old_key, old_title) = snapshots::project_key_from_cwd(&wt_s);

    for (pre_bound, with_canon_row) in [(false, false), (true, false), (false, true)] {
        let mut state = DaemonState::default();
        let stage_adm =
            Admitted::from_scan(source::scan(SourceKind::ClaudeCode, &root_s, &state_dir));
        let commit_adm = admit_with_turns(SourceKind::ClaudeCode, &root_s, &state_dir);
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let existing_id = pre_bound.then(|| {
                create_project(tx, &main_s, REPO_BINDING_KIND)
                    .expect("bind")
                    .0
                    .id
            });
            let extra = with_canon_row.then_some(main_repo.as_path());
            let (mref, pid, tid) = seed_cached_claude_manifest_custom(
                tx,
                &claude_root,
                &state_dir,
                extra,
                &old_key,
                &old_title,
                &wt_s,
                "thread:projects/p1/s-wt.jsonl",
                "Worktree task",
                store::State::Previewed,
            );
            let sref = stage_import(tx, &stage_req(mref, vec![pid, tid]), stage_adm)?
                .result
                .expect("staged");
            commit_import(tx, &commit_req(sref), commit_adm)?;
            let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            let miss: Vec<v1::Mission> = tx.rows::<v1::Mission>().values().cloned().collect();
            assert_eq!((projs.len(), miss.len()), (1, 1));
            let ws = projs[0].workspace_ref.as_ref().expect("ws");
            assert_eq!(
                (ws.kind.as_str(), ws.id.as_str()),
                (REPO_BINDING_KIND, main_s.as_str())
            );
            assert_eq!(miss[0].project_id, projs[0].r#ref.as_ref().expect("ref").id);
            if let Some(eid) = existing_id {
                assert_eq!(miss[0].project_id, eid);
            }
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }

    let mut state = DaemonState::default();
    let commit_adm = admit_with_turns(SourceKind::ClaudeCode, &root_s, &state_dir);
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let (mref, _, _) = seed_cached_claude_manifest_custom(
            tx,
            &claude_root,
            &state_dir,
            None,
            &old_key,
            &old_title,
            &wt_s,
            "thread:projects/p1/s-wt.jsonl",
            "Worktree task",
            store::State::Staged,
        );
        commit_import(tx, &commit_req(mref), commit_adm)?;
        let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        let miss: Vec<v1::Mission> = tx.rows::<v1::Mission>().values().cloned().collect();
        assert_eq!(projs.len(), 1);
        assert_eq!(projs[0].workspace_ref.as_ref().expect("ws").id, main_s);
        assert_eq!(miss[0].project_id, projs[0].r#ref.as_ref().expect("ref").id);
        Ok(())
    })
    .expect("detached")
    .expect("ok");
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

    let bad_s = pstr(&bad_repo);
    assert_eq!(
        classify_workspace(&bad_s, &state_dir),
        WorkspaceClassification::Imported
    );
    assert!(source::scan(SourceKind::Repo, &bad_s, &state_dir).is_err());
    assert!(source::scan(SourceKind::Dir, &bad_s, &state_dir).is_err());
    assert_claude_and_t3_unbound(&tmp, &state_dir, &bad_repo, "symlink");
}

#[test]
fn rootless_t3_untitled_projects_do_not_collide_across_imports() {
    let tmp = TempDir::new("t3-rootless-collision");
    let state_dir = tmp.state_dir();
    let t3_dir = tmp.path().join("t3-rootless");
    let id1 = "aaaaaaaa-1111-4111-8111-111111111111";
    let id2 = "bbbbbbbb-2222-4222-8222-222222222222";
    write_t3_db(
        &t3_dir,
        "title",
        &format!(
            "INSERT INTO projection_projects VALUES
                ('{id1}', '{id1}', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
                ('{id2}', '{id2}', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
             INSERT INTO projection_threads VALUES
                ('t1', '{id1}', 'First P1', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z'),
                ('t2', '{id2}', 'First P2', NULL, '2026-04-01T02:00:00Z', '2026-04-01T02:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                ('m1', 't1', 'user', 'hi 1', '2026-04-01T01:00:00Z'),
                ('m2', 't2', 'user', 'hi 2', '2026-04-01T02:00:00Z');"
        ),
    );

    let mut state = DaemonState::default();
    let t3_s = pstr(&t3_dir);
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        run_snapshot_wave(tx, SourceKind::T3Code, &t3_s, &state_dir)?;
        let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        assert_eq!(projs.len(), 2);
        let p1 = find_project_by_ws(&projs, &format!("t3_code:{id1}"));
        let p2 = find_project_by_ws(&projs, &format!("t3_code:{id2}"));
        assert_eq!(p1.name, "Untitled project");
        assert_eq!(p2.name, "Untitled project");
        let p1_id = p1.r#ref.as_ref().expect("p1 ref").id.clone();
        let p2_id = p2.r#ref.as_ref().expect("p2 ref").id.clone();
        assert_ne!(p1_id, p2_id);
        assert_eq!(tx_mission_pid(tx, "First P1"), p1_id);
        assert_eq!(tx_mission_pid(tx, "First P2"), p2_id);

        let conn = rusqlite::Connection::open(t3_dir.join("statev2.sqlite")).expect("open t3 db");
        conn.execute_batch(&format!(
            "INSERT INTO projection_threads VALUES
                ('t1b', '{id1}', 'Second P1', NULL, '2026-04-02T01:00:00Z', '2026-04-02T01:00:00Z'),
                ('t2b', '{id2}', 'Second P2', NULL, '2026-04-02T02:00:00Z', '2026-04-02T02:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                ('m3', 't1b', 'user', 'more 1', '2026-04-02T01:00:00Z'),
                ('m4', 't2b', 'user', 'more 2', '2026-04-02T02:00:00Z');"
        ))
        .expect("insert second wave");
        drop(conn);

        let rescan = source::scan(SourceKind::T3Code, &t3_s, &state_dir).expect("rescan");
        let plan = rescan.migration.as_ref().expect("plan");
        let empty = HashSet::new();
        for item in rescan
            .items
            .iter()
            .filter(|i| i.source_path.starts_with("project:"))
        {
            let d = snapshot_item_disposition(tx, item, plan, &empty)?;
            assert_eq!(d, v1::ImportItemDisposition::Duplicate);
        }

        let (second_preview, _) = run_snapshot_wave(tx, SourceKind::T3Code, &t3_s, &state_dir)?;
        assert_eq!(tx.rows::<v1::Project>().len(), 2);
        for proj_item in items_of_kind(&second_preview, "project") {
            assert_eq!(
                proj_item.disposition,
                Some(v1::ImportItemDisposition::Duplicate as i32)
            );
        }
        assert_eq!(tx.rows::<v1::Mission>().len(), 4);
        assert_eq!(tx_mission_pid(tx, "Second P1"), p1_id);
        assert_eq!(tx_mission_pid(tx, "Second P2"), p2_id);
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn bare_repo_linked_worktree_drops_ghost_project_and_retains_detail_provenance() {
    let tmp = TempDir::new("bare-wt");
    let state_dir = tmp.state_dir();
    let wt_dir = tmp.path().join("wt/bare-checkout");
    make_bare_repo_worktree(&tmp.path().join("bare/horizonmc.git"), &wt_dir, "checkout");
    assert_eq!(
        classify_workspace(&pstr(&wt_dir), &state_dir),
        WorkspaceClassification::Imported
    );
    assert_claude_and_t3_unbound(&tmp, &state_dir, &wt_dir, "bare");
}

#[test]
fn rootless_t3_titles_fallback_to_name_or_untitled_and_folded_model_and_windows_cwd() {
    let tmp = TempDir::new("t3-titles-model-win");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-model");
    make_live_worktree(&main_repo, &wt_dir, "model");

    let t3_dir = tmp.path().join("t3-titles");
    fs::create_dir_all(&t3_dir).expect("t3 dir");
    let sql = format!(
        "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, name TEXT, workspace_root TEXT, default_model TEXT, created_at TEXT, updated_at TEXT);
         CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, model TEXT, created_at TEXT, updated_at TEXT);
         CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT);
         INSERT INTO projection_projects VALUES
            ('11111111-1111-4111-8111-111111111111', '11111111-1111-4111-8111-111111111111', 'Named Rootless', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('22222222-2222-4222-8222-222222222222', '22222222-2222-4222-8222-222222222222', NULL, NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('p-main', 'horizonmc', NULL, '{main}', 'gpt-5-main', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z'),
            ('p-wt', 'horizonmc-model', NULL, '{wt}', 'claude-opus-wt', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES ('t-wt', 'p-wt', 'WT Model Thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES ('m1', 't-wt', 'user', 'hi', '2026-04-01T01:00:00Z');",
        main = pstr(&main_repo), wt = pstr(&wt_dir),
    );
    seed_t3_snapshot_db(&t3_dir.join("statev2.sqlite"), &sql).expect("seed");

    let scan = source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir).expect("scan");
    let plan = scan.migration.as_ref().expect("plan");
    let wt_thread = plan
        .threads
        .iter()
        .find(|t| t.thread_id == "t-wt")
        .expect("wt thread");
    assert_eq!(wt_thread.model.as_deref(), Some("claude-opus-wt"));
    assert_eq!(wt_thread.project_key.as_deref(), Some("p-main"));

    let out = run_full_import(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
    let projs = items_of_kind(&out.preview_items, "project");
    let p1 = find_item_key(&projs, "11111111-1111-4111-8111-111111111111");
    let p2 = find_item_key(&projs, "22222222-2222-4222-8222-222222222222");
    assert_eq!(p1.title.as_deref(), Some("Named Rootless"));
    assert_eq!(p2.title.as_deref(), Some("Untitled project"));
    assert!(out.projects.iter().any(|p| p.name == "Named Rootless"));
    assert!(out.projects.iter().any(|p| p.name == "Untitled project"));
    assert!(
        out.projects
            .iter()
            .all(|p| !p.name.contains("22222222-2222"))
    );

    let (win_key, win_title) = snapshots::project_key_from_cwd(r"C:\Users\dev\horizonmc");
    assert_eq!(win_title, "horizonmc");
    assert!(win_key.starts_with("horizonmc-"));
}
