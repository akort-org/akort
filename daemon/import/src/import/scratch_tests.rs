// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::worktree_tests::{
    TempDir, items_of_kind, make_live_worktree, preview_req, pstr, run_snapshot_wave,
    write_claude_session, write_codex_rollout, write_t3_db,
};
use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

static CLAUDE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempClaudeDir(PathBuf);

impl TempClaudeDir {
    fn new() -> Self {
        let uid =
            u64::from(std::process::id()) * 1000 + CLAUDE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("claude-{uid}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create claude tmp dir");
        Self(root)
    }
}

impl Drop for TempClaudeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn t3_snapshot_drops_scratch_projects_and_leaves_threads_unbound() {
    let tmp = TempDir::new("t3-scratch");
    let state_dir = tmp.state_dir();
    let home = tmp.path().join("home");
    let real_repo = home.join("projects/akort");
    let plain_scratch = home.join(".t3/scratch/2026-12-28-plain-db7d8f6e");
    let git_scratch = home.join(".t3/scratch/2026-12-28-git-db7d8f6e");
    fs::create_dir_all(real_repo.join(".git")).expect("real repo");
    fs::create_dir_all(&plain_scratch).expect("plain scratch");
    fs::create_dir_all(git_scratch.join(".git")).expect("git scratch");

    let t3_dir = tmp.path().join("t3-src");
    let sql = format!(
        "INSERT INTO projection_projects VALUES
            ('p-real', 'akort', '{}', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z'),
            ('p-plain', 'plain-scratch', '{}', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z'),
            ('p-git', 'git-scratch', '{}', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t-real', 'p-real', 'Real work', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z'),
            ('t-plain', 'p-plain', 'Plain scratch work', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z'),
            ('t-git', 'p-git', 'Git scratch work', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m-1', 't-real', 'user', 'Fix bug', '2026-04-01T10:00:01Z'),
            ('m-2', 't-plain', 'user', 'Scratch note', '2026-04-01T10:00:01Z'),
            ('m-3', 't-git', 'user', 'Scratch git note', '2026-04-01T10:00:01Z');",
        pstr(&real_repo),
        pstr(&plain_scratch),
        pstr(&git_scratch),
    );
    write_t3_db(&t3_dir, "title", &sql);

    let mut state = DaemonState::default();
    let (preview_items, projects) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let (preview_items, _) =
            run_snapshot_wave(tx, SourceKind::T3Code, &pstr(&t3_dir), &state_dir)?;
        let projects: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        Ok((preview_items, projects))
    })
    .expect("run")
    .expect("accepted");

    let preview_projects = items_of_kind(&preview_items, "project");
    assert_eq!(preview_projects.len(), 1);
    assert_eq!(
        preview_projects[0].workspace_root.as_deref(),
        Some(pstr(&real_repo).as_str())
    );

    let preview_threads = items_of_kind(&preview_items, "thread");
    assert_eq!(preview_threads.len(), 3);
    for (title, scratch_path) in [
        ("Plain scratch work", pstr(&plain_scratch)),
        ("Git scratch work", pstr(&git_scratch)),
    ] {
        let thread = preview_threads
            .iter()
            .find(|t| t.title.as_deref() == Some(title))
            .expect("scratch thread");
        assert_eq!(thread.project_key, None);
        assert_eq!(thread.workspace_root, None);
        assert!(
            thread
                .detail
                .as_deref()
                .is_some_and(|d| d.contains(&scratch_path)),
            "expected provenance for {scratch_path} in {:?}",
            thread.detail
        );
    }

    let bound_projects: Vec<&v1::Project> = projects
        .iter()
        .filter(|p| {
            p.workspace_ref
                .as_ref()
                .is_some_and(|w| w.kind != IMPORTED_WORKSPACE_KIND)
        })
        .collect();
    assert_eq!(bound_projects.len(), 1);
    assert_eq!(
        bound_projects[0]
            .workspace_ref
            .as_ref()
            .map(|w| w.id.as_str()),
        Some(pstr(&real_repo).as_str())
    );
}

#[test]
fn claude_and_codex_snapshots_drop_scratch_cwds_and_create_no_projects() {
    let tmp = TempDir::new("cc-cx-scratch");
    let state_dir = tmp.state_dir();
    let home = tmp.path().join("home");
    let plain_scratch = home.join(".t3/scratch/2026-12-28-plain");
    let git_scratch = home.join(".t3/scratch/2026-12-28-git");
    let claude_tmp = TempClaudeDir::new();
    let claude_pad = claude_tmp.0.join("-home-dev-proj/sess-1/scratchpad");
    fs::create_dir_all(&plain_scratch).expect("plain");
    fs::create_dir_all(git_scratch.join(".git")).expect("git");
    fs::create_dir_all(&claude_pad).expect("claude pad");

    let claude_dir = tmp.path().join("claude-src");
    write_claude_session(
        &claude_dir.join("projects/p1/s1.jsonl"),
        "s1",
        &pstr(&plain_scratch),
        "Plain scratch claude",
    );
    write_claude_session(
        &claude_dir.join("projects/p2/s2.jsonl"),
        "s2",
        &pstr(&git_scratch),
        "Git scratch claude",
    );
    write_claude_session(
        &claude_dir.join("projects/p3/s3.jsonl"),
        "s3",
        &pstr(&claude_pad),
        "Scratchpad claude",
    );

    let codex_dir = tmp.path().join("codex-src");
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/rollout-1.jsonl"),
        "c1",
        &pstr(&plain_scratch),
        "Plain scratch codex",
    );
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/rollout-2.jsonl"),
        "c2",
        &pstr(&git_scratch),
        "Git scratch codex",
    );
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/rollout-3.jsonl"),
        "c3",
        &pstr(&claude_pad),
        "Scratchpad codex",
    );

    for (kind, dir, expected_title) in [
        (SourceKind::ClaudeCode, &claude_dir, "Scratchpad claude"),
        (SourceKind::Codex, &codex_dir, "Scratchpad codex"),
    ] {
        let mut state = DaemonState::default();
        let (preview_items, projects) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let (preview_items, _) = run_snapshot_wave(tx, kind, &pstr(dir), &state_dir)?;
            let projects: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            Ok((preview_items, projects))
        })
        .expect("run")
        .expect("accepted");

        assert!(
            items_of_kind(&preview_items, "project").is_empty(),
            "{kind:?} should emit no scratch projects"
        );
        let threads = items_of_kind(&preview_items, "thread");
        assert_eq!(
            threads.len(),
            1,
            "{kind:?} should skip .t3/scratch sessions"
        );
        assert_eq!(threads[0].title.as_deref(), Some(expected_title));
        assert_eq!(threads[0].project_key, None);
        assert_eq!(threads[0].workspace_root, None);
        assert!(threads[0].detail.as_deref().is_some_and(|d| !d.is_empty()));
        let notices = items_of_kind(&preview_items, "notice");
        assert_eq!(
            notices.len(),
            1,
            "{kind:?} should note skipped .t3/scratch sessions"
        );
        assert!(
            notices[0]
                .title
                .as_deref()
                .is_some_and(|t| t.starts_with("2 sessions ")),
            "{kind:?} notice: {:?}",
            notices[0].title
        );
        assert!(
            projects
                .iter()
                .all(|p| p.workspace_ref.as_ref().map(|w| w.kind.as_str())
                    == Some(IMPORTED_WORKSPACE_KIND)),
            "{kind:?} created a bound project for scratch: {projects:?}"
        );
    }
}

#[test]
fn direct_repo_and_dir_import_refuses_scratch_and_scratch_backed_worktree() {
    let tmp = TempDir::new("direct-scratch");
    let state_dir = tmp.state_dir();
    let home = tmp.path().join("home");
    let plain_scratch = home.join(".t3/scratch/2026-12-28-plain");
    let git_scratch = home.join(".t3/scratch/2026-12-28-git");
    let wt_from_scratch = tmp.path().join("wt-from-scratch");
    fs::create_dir_all(&plain_scratch).expect("plain");
    make_live_worktree(&git_scratch, &wt_from_scratch, "from-scratch");

    let expected =
        invalid().with_reason("Agent scratch directories cannot be imported as workspaces.");
    for (kind, path) in [
        (SourceKind::Dir, &plain_scratch),
        (SourceKind::Repo, &git_scratch),
        (SourceKind::Dir, &git_scratch),
        (SourceKind::Repo, &wt_from_scratch),
        (SourceKind::Dir, &wt_from_scratch),
    ] {
        let err = source::scan(kind, &pstr(path), &state_dir)
            .err()
            .expect("scratch scan must fail");
        assert_eq!(err, expected, "{kind:?} {}", path.display());

        let mut state = DaemonState::default();
        let (res, project_count) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let adm = Admitted::from_scan(source::scan(kind, &pstr(path), &state_dir));
            let res = preview_import(tx, &preview_req(kind, &pstr(path)), adm);
            Ok((res, tx.rows::<v1::Project>().len()))
        })
        .expect("run")
        .expect("inner");
        assert_eq!(res.unwrap_err(), expected);
        assert_eq!(project_count, 0);
    }
}

#[cfg(unix)]
#[test]
fn snapshots_drop_both_symlink_directions_to_and_from_scratch_through_commit() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("symlink-scratch");
    let state_dir = tmp.state_dir();
    let home = tmp.path().join("home");
    let scratch_root = home.join(".t3/scratch");
    let scratch_repo = scratch_root.join("2026-12-28-git");
    let real_repo = home.join("projects/real-repo");
    fs::create_dir_all(scratch_repo.join(".git")).expect("scratch repo");
    fs::create_dir_all(real_repo.join(".git")).expect("real repo");

    // (a) Non-scratch symlink ancestor pointing into scratch.
    let work_dir = tmp.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");
    let alias_to_scratch = work_dir.join("alias");
    symlink(&scratch_root, &alias_to_scratch).expect("alias symlink");
    let aliased_scratch_repo = alias_to_scratch.join("2026-12-28-git");

    // (b) Scratch-spelled symlink pointing to a real non-scratch repo.
    let scratch_link_to_real = scratch_root.join("link-to-real");
    symlink(&real_repo, &scratch_link_to_real).expect("scratch->real symlink");

    let t3_dir = tmp.path().join("t3-sym");
    let sql = format!(
        "INSERT INTO projection_projects VALUES
            ('p-a', 'alias-repo', '{}', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z'),
            ('p-b', 'link-real', '{}', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t-a', 'p-a', 'Alias scratch thread', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z'),
            ('t-b', 'p-b', 'Scratch link thread', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m-a', 't-a', 'user', 'From alias', '2026-04-01T10:00:01Z'),
            ('m-b', 't-b', 'user', 'From scratch link', '2026-04-01T10:00:01Z');",
        pstr(&aliased_scratch_repo),
        pstr(&scratch_link_to_real),
    );
    write_t3_db(&t3_dir, "title", &sql);

    let claude_dir = tmp.path().join("claude-sym");
    write_claude_session(
        &claude_dir.join("projects/pa/s1.jsonl"),
        "sa",
        &pstr(&aliased_scratch_repo),
        "Alias scratch claude",
    );
    write_claude_session(
        &claude_dir.join("projects/pb/s2.jsonl"),
        "sb",
        &pstr(&scratch_link_to_real),
        "Scratch link claude",
    );

    let codex_dir = tmp.path().join("codex-sym");
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/r1.jsonl"),
        "ca",
        &pstr(&aliased_scratch_repo),
        "Alias scratch codex",
    );
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/r2.jsonl"),
        "cb",
        &pstr(&scratch_link_to_real),
        "Scratch link codex",
    );

    {
        let mut state = DaemonState::default();
        let (preview_items, projects) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let (preview_items, _) =
                run_snapshot_wave(tx, SourceKind::T3Code, &pstr(&t3_dir), &state_dir)?;
            let projects: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            Ok((preview_items, projects))
        })
        .expect("run")
        .expect("accepted");

        assert!(
            items_of_kind(&preview_items, "project").is_empty(),
            "T3Code emitted scratch project for symlinked scratch"
        );
        let threads = items_of_kind(&preview_items, "thread");
        assert_eq!(threads.len(), 2, "T3Code expected 2 threads");
        for thread in threads {
            assert_eq!(thread.project_key, None);
            assert_eq!(thread.workspace_root, None);
        }
        assert!(
            projects
                .iter()
                .all(|p| p.workspace_ref.as_ref().map(|w| w.kind.as_str())
                    == Some(IMPORTED_WORKSPACE_KIND)),
            "T3Code created a bound project for symlinked scratch: {projects:?}"
        );
    }

    for (kind, dir) in [
        (SourceKind::ClaudeCode, &claude_dir),
        (SourceKind::Codex, &codex_dir),
    ] {
        let scan = source::scan(kind, &pstr(dir), &state_dir).expect("scan");
        let plan = scan.migration.expect("plan");
        assert!(
            plan.projects.is_empty(),
            "{kind:?} emitted project for symlinked .t3/scratch"
        );
        assert!(
            plan.threads.is_empty(),
            "{kind:?} should skip both symlinked .t3/scratch directions as managed"
        );
        assert_eq!(plan.markers.len(), 1, "{kind:?} expected managed notice");
        assert!(
            plan.markers[0].title.starts_with("2 sessions "),
            "{kind:?} notice: {}",
            plan.markers[0].title
        );
    }

    let expected =
        invalid().with_reason("Agent scratch directories cannot be imported as workspaces.");
    for kind in [SourceKind::Repo, SourceKind::Dir] {
        assert_eq!(
            source::scan(kind, &pstr(&aliased_scratch_repo), &state_dir).err(),
            Some(expected.clone()),
            "direct {kind:?} alias->scratch must fail with scratch reason"
        );
        assert_eq!(
            source::scan(kind, &pstr(&scratch_link_to_real), &state_dir).err(),
            Some(expected.clone()),
            "direct {kind:?} scratch->real symlink must fail with scratch reason"
        );
    }
}

#[cfg(unix)]
#[test]
fn snapshots_drop_process_temp_claude_scratchpad_symlink_to_real_repo_through_commit() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("temp-claude-symlink");
    let state_dir = tmp.state_dir();
    let real_repo = tmp.path().join("home/projects/real-repo");
    fs::create_dir_all(real_repo.join(".git")).expect("real repo");

    let claude_tmp = TempClaudeDir::new();
    let pad_parent = claude_tmp.0.join("project/session");
    fs::create_dir_all(&pad_parent).expect("pad parent");
    let pad_link = pad_parent.join("scratchpad");
    symlink(&real_repo, &pad_link).expect("scratchpad->real symlink");

    let t3_dir = tmp.path().join("t3-pad-sym");
    let sql = format!(
        "INSERT INTO projection_projects VALUES
            ('p-pad', 'scratchpad', '{}', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t-pad', 'p-pad', 'Scratchpad symlink thread', 'claude', '2026-04-01T10:00:00Z', '2026-04-01T10:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m-pad', 't-pad', 'user', 'Note in scratchpad symlink', '2026-04-01T10:00:01Z');",
        pstr(&pad_link),
    );
    write_t3_db(&t3_dir, "title", &sql);

    let claude_dir = tmp.path().join("claude-pad-sym");
    write_claude_session(
        &claude_dir.join("projects/p1/s1.jsonl"),
        "s-pad",
        &pstr(&pad_link),
        "Claude scratchpad symlink",
    );

    let codex_dir = tmp.path().join("codex-pad-sym");
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/r1.jsonl"),
        "c-pad",
        &pstr(&pad_link),
        "Codex scratchpad symlink",
    );

    for (kind, dir) in [
        (SourceKind::T3Code, &t3_dir),
        (SourceKind::ClaudeCode, &claude_dir),
        (SourceKind::Codex, &codex_dir),
    ] {
        let mut state = DaemonState::default();
        let (preview_items, projects) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let (preview_items, _) = run_snapshot_wave(tx, kind, &pstr(dir), &state_dir)?;
            let projects: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            Ok((preview_items, projects))
        })
        .expect("run")
        .expect("accepted");

        assert!(
            items_of_kind(&preview_items, "project").is_empty(),
            "{kind:?} emitted project for temp-dir Claude scratchpad symlink"
        );
        let threads = items_of_kind(&preview_items, "thread");
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].project_key, None);
        assert_eq!(threads[0].workspace_root, None);
        assert!(
            projects
                .iter()
                .all(|p| p.workspace_ref.as_ref().map(|w| w.kind.as_str())
                    == Some(IMPORTED_WORKSPACE_KIND)),
            "{kind:?} created a bound project for temp-dir Claude scratchpad symlink: {projects:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn claude_and_codex_drop_both_symlink_directions_to_provider_scratch_through_commit() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("provider-scratch-symlink");
    let state_dir = tmp.state_dir();
    let real_repo = tmp.path().join("home/projects/real-repo");
    fs::create_dir_all(real_repo.join(".git")).expect("real repo");

    let claude_tmp = TempClaudeDir::new();
    let pad_root = claude_tmp.0.join("project/session-a/scratchpad");
    let pad_repo = pad_root.join("git-repo");
    fs::create_dir_all(pad_repo.join(".git")).expect("pad repo");

    // (a) Non-scratch symlink ancestor pointing into provider scratch outside .t3.
    let work_dir = tmp.path().join("work");
    fs::create_dir_all(&work_dir).expect("work dir");
    let alias_to_pad = work_dir.join("alias");
    symlink(&pad_root, &alias_to_pad).expect("alias->pad symlink");
    let aliased_pad_repo = alias_to_pad.join("git-repo");

    // (b) Provider scratch symlink outside .t3 pointing to a real non-scratch repo.
    let link_parent = claude_tmp.0.join("project/session-b");
    fs::create_dir_all(&link_parent).expect("link parent");
    let pad_link_to_real = link_parent.join("scratchpad");
    symlink(&real_repo, &pad_link_to_real).expect("pad->real symlink");

    let claude_dir = tmp.path().join("claude-prov-sym");
    write_claude_session(
        &claude_dir.join("projects/pa/s1.jsonl"),
        "sa",
        &pstr(&aliased_pad_repo),
        "Alias pad claude",
    );
    write_claude_session(
        &claude_dir.join("projects/pb/s2.jsonl"),
        "sb",
        &pstr(&pad_link_to_real),
        "Pad link claude",
    );

    let codex_dir = tmp.path().join("codex-prov-sym");
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/r1.jsonl"),
        "ca",
        &pstr(&aliased_pad_repo),
        "Alias pad codex",
    );
    write_codex_rollout(
        &codex_dir.join("sessions/2026/04/01/r2.jsonl"),
        "cb",
        &pstr(&pad_link_to_real),
        "Pad link codex",
    );

    for (kind, dir) in [
        (SourceKind::ClaudeCode, &claude_dir),
        (SourceKind::Codex, &codex_dir),
    ] {
        let mut state = DaemonState::default();
        let (preview_items, projects) = run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let (preview_items, _) = run_snapshot_wave(tx, kind, &pstr(dir), &state_dir)?;
            let projects: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            Ok((preview_items, projects))
        })
        .expect("run")
        .expect("accepted");

        assert!(
            items_of_kind(&preview_items, "project").is_empty(),
            "{kind:?} emitted project for symlinked provider scratch"
        );
        let threads = items_of_kind(&preview_items, "thread");
        assert_eq!(threads.len(), 2, "{kind:?} expected 2 threads");
        for thread in threads {
            assert_eq!(thread.project_key, None);
            assert_eq!(thread.workspace_root, None);
        }
        assert!(
            projects
                .iter()
                .all(|p| p.workspace_ref.as_ref().map(|w| w.kind.as_str())
                    == Some(IMPORTED_WORKSPACE_KIND)),
            "{kind:?} created a bound project for symlinked provider scratch: {projects:?}"
        );
    }
}
