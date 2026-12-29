// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::Path;

use super::preview::verify_snapshot_existing_copy;
use super::worktree_tests::{
    TempDir, admit_with_turns, commit_req, items_of_kind, list_manifest_items,
    make_bare_repo_worktree, make_live_worktree, preview_req, pstr, run_snapshot_wave, stage_req,
    write_t3_db,
};
#[cfg(unix)]
use super::worktree_tests::{seed_cached_claude_manifest_custom, write_claude_session};
use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

fn seed_pre_upgrade_direct_manifest(
    tx: &mut Tx,
    kind: SourceKind,
    wt_dir: &Path,
    state_dir: &Path,
    initial_state: store::State,
) -> v1::Ref {
    let scan = source::scan(kind, &pstr(wt_dir), state_dir).expect("scan worktree");
    assert_eq!(scan.path, pstr(wt_dir));
    let id = tx.next_id("import");
    let mut row = store::ImportRow {
        id: id.clone(),
        actor: tx.actor.to_owned(),
        kind,
        path: scan.path.clone(),
        state: store::State::Previewed,
        record: store::ImportRecord {
            manifest: Some(v1::ImportManifest {
                r#ref: Some(tx.make_ref(MANIFESTS, &id, 1)),
                source_ref: Some(tx.make_ref(kind.as_str(), &scan.path, 0)),
                status: Some(store::State::Previewed.status() as i32),
                item_count: 1,
                created_at: Some(ts(tx.now)),
                ..Default::default()
            }),
            items: vec![v1::ImportItem {
                r#ref: Some(tx.make_ref(ITEMS, &id, 1)),
                manifest_id: id.clone(),
                source_path: scan.path.clone(),
                disposition: Some(v1::ImportItemDisposition::New as i32),
                workspace_root: Some(scan.path.clone()),
                ..Default::default()
            }],
            duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
            fingerprint: Some(scan.fingerprint),
            snapshot_flavor: kind.stored_flavor().map(str::to_owned),
            ..Default::default()
        },
    };
    let now_ms = tx.now.timestamp_millis();
    store::insert(tx.sql(), &row, now_ms).expect("insert cached direct manifest");
    if initial_state == store::State::Staged {
        advance_row_to_staged(tx, &mut row, now_ms);
    }
    row.record.manifest.expect("manifest").r#ref.expect("ref")
}

fn advance_row_to_staged(tx: &Tx, row: &mut store::ImportRow, now_ms: i64) {
    row.state = store::State::Staged;
    if let Some(m) = row.record.manifest.as_mut() {
        m.status = Some(store::State::Staged.status() as i32);
        if let Some(r) = m.r#ref.as_mut() {
            r.revision = 2;
        }
    }
    store::update(tx.sql(), row, store::State::Previewed, now_ms).expect("advance to staged");
}

fn seed_committed_t3_row(
    tx: &mut Tx,
    id: &str,
    t3_dir: &Path,
    proj_source: &str,
    proj_ref: v1::Ref,
    proj_ws: Option<String>,
    thread_source: &str,
) {
    let mut row = store::ImportRow {
        id: id.into(),
        actor: tx.actor.to_owned(),
        kind: SourceKind::T3Code,
        path: pstr(t3_dir),
        state: store::State::Previewed,
        record: store::ImportRecord {
            manifest: Some(v1::ImportManifest {
                r#ref: Some(tx.make_ref(MANIFESTS, id, 1)),
                source_ref: Some(tx.make_ref("t3_code", &pstr(t3_dir), 0)),
                status: Some(store::State::Previewed.status() as i32),
                item_count: 2,
                created_at: Some(ts(tx.now)),
                ..Default::default()
            }),
            items: vec![
                v1::ImportItem {
                    source_path: proj_source.into(),
                    disposition: Some(v1::ImportItemDisposition::Imported as i32),
                    copy_ref: Some(proj_ref.clone()),
                    item_kind: Some("project".into()),
                    workspace_root: proj_ws,
                    ..Default::default()
                },
                v1::ImportItem {
                    source_path: thread_source.into(),
                    disposition: Some(v1::ImportItemDisposition::Imported as i32),
                    copy_ref: Some(tx.make_ref(MISSIONS, "mission-old", 1)),
                    item_kind: Some("thread".into()),
                    ..Default::default()
                },
            ],
            created: vec![proj_ref],
            snapshot_flavor: Some("t3_code".into()),
            ..Default::default()
        },
    };
    let ts0 = tx.now.timestamp_millis() - 10_000;
    store::insert(tx.sql(), &row, ts0).expect("insert prior");
    row.state = store::State::Staged;
    store::update(tx.sql(), &row, store::State::Previewed, ts0 + 1).expect("stage prior");
    row.state = store::State::Committed;
    if let Some(m) = row.record.manifest.as_mut() {
        m.status = Some(store::State::Committed.status() as i32);
        if let Some(r) = m.r#ref.as_mut() {
            r.revision = 3;
        }
    }
    store::update(tx.sql(), &row, store::State::Staged, ts0 + 2).expect("commit prior");
}

fn preview_and_stage_direct(
    tx: &mut Tx,
    kind: SourceKind,
    path: &Path,
    state_dir: &Path,
) -> Result<v1::Ref, Rejection> {
    let p_adm = Admitted::from_scan(source::scan(kind, &pstr(path), state_dir));
    let s_adm = Admitted::from_scan(source::scan(kind, &pstr(path), state_dir));
    let mref = preview_import(tx, &preview_req(kind, &pstr(path)), p_adm)?
        .result
        .expect("manifest");
    Ok(stage_import(tx, &stage_req(mref, Vec::new()), s_adm)?
        .result
        .expect("staged"))
}

#[test]
fn cached_pre_upgrade_direct_repo_and_dir_manifests_pass_fence_and_bind_parent() {
    let tmp = TempDir::new("cached-direct-wt");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-cached");
    make_live_worktree(&main_repo, &wt_dir, "cached");

    for (kind, expected_binding, initial_state) in [
        (SourceKind::Repo, REPO_BINDING_KIND, store::State::Previewed),
        (SourceKind::Dir, DIR_BINDING_KIND, store::State::Previewed),
        (SourceKind::Repo, REPO_BINDING_KIND, store::State::Staged),
    ] {
        let mut state = DaemonState::default();
        let stage_adm = Admitted::from_scan(source::scan(kind, &pstr(&wt_dir), &state_dir));
        let commit_adm = Admitted::from_scan(source::scan(kind, &pstr(&wt_dir), &state_dir));
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let mref =
                seed_pre_upgrade_direct_manifest(tx, kind, &wt_dir, &state_dir, initial_state);
            let commit_ref = if initial_state == store::State::Previewed {
                let sref = stage_import(tx, &stage_req(mref, Vec::new()), stage_adm)?
                    .result
                    .expect("staged ref");
                let staged = list_manifest_items(tx, &sref.id);
                assert_eq!(staged[0].source_path, pstr(&wt_dir));
                assert_eq!(
                    staged[0].workspace_root.as_deref(),
                    Some(pstr(&main_repo).as_str())
                );
                sref
            } else {
                mref
            };
            let copy = commit_import(tx, &commit_req(commit_ref.clone()), commit_adm)?
                .result
                .expect("committed project ref");
            assert_eq!(copy.kind, PROJECTS);
            let committed = list_manifest_items(tx, &commit_ref.id);
            assert_eq!(
                committed[0].workspace_root.as_deref(),
                Some(pstr(&main_repo).as_str())
            );
            let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            assert_eq!(projs.len(), 1);
            let ws = projs[0].workspace_ref.as_ref().expect("ws");
            assert_eq!(
                (ws.kind.as_str(), ws.id.as_str()),
                (expected_binding, pstr(&main_repo).as_str())
            );
            assert!(project_bound_to(tx.sql(), &pstr(&main_repo))?.is_some());
            assert!(project_bound_to(tx.sql(), &pstr(&wt_dir))?.is_none());
            Ok(())
        })
        .expect("detached")
        .expect("cached pre-upgrade direct import must pass fence");
    }
}

#[test]
fn direct_dir_import_inside_live_worktree_resolves_parent_and_enforces_containment() {
    let tmp = TempDir::new("dir-inside-wt");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-sub");
    make_live_worktree(&main_repo, &wt_dir, "sub");
    let wt_subdir = wt_dir.join("packages/web");
    let standalone_subdir = main_repo.join("packages/web");
    fs::create_dir_all(&wt_subdir).expect("create worktree subdir");
    fs::create_dir_all(&standalone_subdir).expect("create standalone subdir");

    let standalone =
        source::scan(SourceKind::Dir, &pstr(&standalone_subdir), &state_dir).expect("standalone");
    assert_eq!(standalone.path, pstr(&standalone_subdir));
    assert_eq!(standalone.resolved_workspace_root, None);

    let sub_scan = source::scan(SourceKind::Dir, &pstr(&wt_subdir), &state_dir).expect("wt subdir");
    assert_eq!(sub_scan.path, pstr(&wt_subdir));
    assert_eq!(
        sub_scan.resolved_workspace_root.as_deref(),
        Some(pstr(&main_repo).as_str())
    );

    let mut state = DaemonState::default();
    let p_adm = Admitted::from_scan(Ok(sub_scan));
    let s_adm = Admitted::from_scan(source::scan(SourceKind::Dir, &pstr(&wt_subdir), &state_dir));
    let c_adm = Admitted::from_scan(source::scan(SourceKind::Dir, &pstr(&wt_subdir), &state_dir));
    let p2_adm = Admitted::from_scan(source::scan(SourceKind::Dir, &pstr(&wt_subdir), &state_dir));
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let req = preview_req(SourceKind::Dir, &pstr(&wt_subdir));
        let mref = preview_import(tx, &req, p_adm)?.result.expect("manifest");
        let items = list_manifest_items(tx, &mref.id);
        assert_eq!(items[0].source_path, pstr(&wt_subdir));
        assert_eq!(
            items[0].workspace_root.as_deref(),
            Some(pstr(&main_repo).as_str())
        );
        let sref = stage_import(tx, &stage_req(mref, Vec::new()), s_adm)?
            .result
            .expect("staged");
        commit_import(tx, &commit_req(sref), c_adm)?;
        let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        assert_eq!((projs.len(), projs[0].name.as_str()), (1, "horizonmc"));
        let ws = projs[0].workspace_ref.as_ref().expect("ws");
        assert_eq!(
            (ws.kind.as_str(), ws.id.as_str()),
            (DIR_BINDING_KIND, pstr(&main_repo).as_str())
        );
        assert!(project_bound_to(tx.sql(), &pstr(&main_repo))?.is_some());
        assert!(project_bound_to(tx.sql(), &pstr(&wt_subdir))?.is_none());

        let dup_ref = preview_import(tx, &req, p2_adm)?.result.expect("dup");
        assert_eq!(
            list_manifest_items(tx, &dup_ref.id)[0].disposition,
            Some(v1::ImportItemDisposition::Duplicate as i32)
        );
        Ok(())
    })
    .expect("detached")
    .expect("ok");

    let escaped_wt = tmp.path().join("wt/escaped-sub");
    make_live_worktree(&state_dir.join("secret-parent"), &escaped_wt, "escaped-sub");
    let escaped_sub = escaped_wt.join("nested/dir");
    fs::create_dir_all(&escaped_sub).expect("create escaped subdir");
    assert!(source::scan(SourceKind::Dir, &pstr(&escaped_sub), &state_dir).is_err());
}

#[test]
fn legacy_pre_upgrade_rootless_t3_project_reimport_attaches_new_threads_to_legacy_project() {
    let tmp = TempDir::new("legacy-rootless-t3");
    let state_dir = tmp.state_dir();
    let t3_dir = tmp.path().join("t3-legacy");
    let uuid = "cccccccc-3333-4333-8333-333333333333";
    write_t3_db(
        &t3_dir,
        "title",
        &format!(
            "INSERT INTO projection_projects VALUES
                ('{uuid}', 'Legacy Title', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
             INSERT INTO projection_threads VALUES
                ('t-old', '{uuid}', 'Old Thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z'),
                ('t-new', '{uuid}', 'New Thread', NULL, '2026-04-02T01:00:00Z', '2026-04-02T01:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                ('m1', 't-old', 'user', 'old msg', '2026-04-01T01:00:00Z'),
                ('m2', 't-new', 'user', 'new msg', '2026-04-02T01:00:00Z');"
        ),
    );

    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let legacy_id = "project-legacy-rootless".to_owned();
        let legacy_ref = tx.make_ref(PROJECTS, &legacy_id, 1);
        tx.put(v1::Project {
            r#ref: Some(legacy_ref.clone()),
            name: "Legacy Title".to_owned(),
            workspace_ref: Some(tx.make_ref(IMPORTED_WORKSPACE_KIND, "Legacy Title", 0)),
            created_at: Some(ts(tx.now)),
            settings: None,
        });
        seed_committed_t3_row(
            tx,
            "import-pre-upgrade",
            &t3_dir,
            &format!("project:{uuid}"),
            legacy_ref,
            None,
            "thread:t-old",
        );

        let (preview_items, committed_items) =
            run_snapshot_wave(tx, SourceKind::T3Code, &pstr(&t3_dir), &state_dir)?;
        let proj_preview = items_of_kind(&preview_items, "project");
        assert_eq!(proj_preview.len(), 1);
        assert_eq!(
            proj_preview[0].disposition,
            Some(v1::ImportItemDisposition::Duplicate as i32)
        );
        let proj_committed = items_of_kind(&committed_items, "project");
        assert_eq!(
            proj_committed[0].disposition,
            Some(v1::ImportItemDisposition::Skipped as i32)
        );
        assert_eq!(proj_committed[0].verified_existing_copy, Some(true));

        let projects: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        let missions: Vec<v1::Mission> = tx.rows::<v1::Mission>().values().cloned().collect();
        assert_eq!((projects.len(), missions.len()), (1, 1));
        assert_eq!(projects[0].r#ref.as_ref().expect("ref").id, legacy_id);
        assert_eq!((missions[0].title.as_str(), missions[0].project_id.as_str()), ("New Thread", legacy_id.as_str()));

        let conn = rusqlite::Connection::open(t3_dir.join("statev2.sqlite")).expect("open t3");
        conn.execute_batch(&format!(
            "INSERT INTO projection_threads VALUES
                ('t-third', '{uuid}', 'Third Thread', NULL, '2026-04-03T01:00:00Z', '2026-04-03T01:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                ('m3', 't-third', 'user', 'third msg', '2026-04-03T01:00:00Z');"
        ))
        .expect("insert third thread");
        drop(conn);

        run_snapshot_wave(tx, SourceKind::T3Code, &pstr(&t3_dir), &state_dir)?;
        assert_eq!(tx.rows::<v1::Project>().len(), 1);
        let third = tx
            .rows::<v1::Mission>()
            .values()
            .find(|m| m.title == "Third Thread")
            .expect("third mission");
        assert_eq!(third.project_id, legacy_id);
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn direct_repo_import_rejects_retargeted_or_replaced_worktree_parent_on_commit() {
    let tmp = TempDir::new("direct-wt-retarget");
    let state_dir = tmp.state_dir();
    let parent_a = tmp.path().join("repos/parent-a");
    let parent_b = tmp.path().join("repos/parent-b");
    let wt_dir = tmp.path().join("wt/retarget-wt");
    make_live_worktree(&parent_a, &wt_dir, "a");
    fs::create_dir_all(parent_b.join(".git/worktrees/b")).expect("parent_b git");
    fs::write(parent_b.join(".git/worktrees/b/commondir"), "../..\n").expect("commondir");
    fs::write(
        parent_b.join(".git/worktrees/b/gitdir"),
        format!("{}\n", pstr(&wt_dir.join(".git"))),
    )
    .expect("gitdir");

    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let sref = preview_and_stage_direct(tx, SourceKind::Repo, &wt_dir, &state_dir)?;
        #[cfg(unix)]
        let before = {
            use std::os::unix::fs::MetadataExt;
            let dm = fs::symlink_metadata(&wt_dir).unwrap();
            let gm = fs::symlink_metadata(wt_dir.join(".git")).unwrap();
            ((dm.dev(), dm.ino()), (gm.dev(), gm.ino()))
        };
        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", pstr(&parent_b.join(".git/worktrees/b"))),
        )
        .expect("retarget .git in place");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let dm = fs::symlink_metadata(&wt_dir).unwrap();
            let gm = fs::symlink_metadata(wt_dir.join(".git")).unwrap();
            assert_eq!(before, ((dm.dev(), dm.ino()), (gm.dev(), gm.ino())));
        }
        let c_adm = Admitted::from_scan(source::scan(SourceKind::Repo, &pstr(&wt_dir), &state_dir));
        let err = commit_import(tx, &commit_req(sref), c_adm)
            .expect_err("commit must reject retargeted worktree parent");
        assert_eq!(
            err.into_issue().code,
            Some(v1::IssueCode::RevisionConflict as i32)
        );
        assert!(tx.rows::<v1::Project>().is_empty());
        assert!(project_bound_to(tx.sql(), &pstr(&parent_b))?.is_none());
        Ok(())
    })
    .expect("detached")
    .expect("ok");

    #[cfg(unix)]
    {
        let parent_c = tmp.path().join("repos/parent-c");
        let parent_c_old = tmp.path().join("repos/parent-c-old");
        let wt2 = tmp.path().join("wt/replaced-parent-wt");
        make_live_worktree(&parent_c, &wt2, "c");
        let mut state2 = DaemonState::default();
        run_detached(&mut state2, "env", chrono::Utc::now(), |tx| {
            let sref = preview_and_stage_direct(tx, SourceKind::Repo, &wt2, &state_dir)?;
            fs::rename(&parent_c, &parent_c_old).expect("move parent_c");
            make_live_worktree(&parent_c, &wt2, "c");
            let c2 = Admitted::from_scan(source::scan(SourceKind::Repo, &pstr(&wt2), &state_dir));
            let err = commit_import(tx, &commit_req(sref), c2)
                .expect_err("commit must reject replaced parent repo inode");
            assert_eq!(
                err.into_issue().code,
                Some(v1::IssueCode::RevisionConflict as i32)
            );
            assert!(tx.rows::<v1::Project>().is_empty());
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }
}

#[cfg(unix)]
#[test]
fn cached_claude_manifest_with_legacy_posix_windows_key_reconciles_to_canonical_project() {
    let tmp = TempDir::new("claude-legacy-win-key");
    let state_dir = tmp.state_dir();
    let win_cwd = r"C:\Users\dev\horizonmc";
    let legacy_key =
        akort_host_fs::worktree::legacy_posix_cwd_project_key(win_cwd).expect("legacy");
    let (canon_key, canon_title) = snapshots::project_key_from_cwd(win_cwd);
    assert_eq!(canon_title, "horizonmc");
    assert_ne!(legacy_key, canon_key);

    let claude_root = tmp.path().join("claude-win");
    write_claude_session(
        &claude_root.join("projects/p1/s-win.jsonl"),
        "s-win",
        win_cwd,
        "Windows task",
    );

    let mut state = DaemonState::default();
    let stage_adm = Admitted::from_scan(source::scan(
        SourceKind::ClaudeCode,
        &pstr(&claude_root),
        &state_dir,
    ));
    let commit_adm = admit_with_turns(SourceKind::ClaudeCode, &pstr(&claude_root), &state_dir);
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let (mref, _, _) = seed_cached_claude_manifest_custom(
            tx,
            &claude_root,
            &state_dir,
            None,
            &legacy_key,
            win_cwd,
            win_cwd,
            "thread:projects/p1/s-win.jsonl",
            "Windows task",
            store::State::Previewed,
        );
        let sref = stage_import(
            tx,
            &stage_req(
                mref,
                vec![
                    format!("project:{legacy_key}"),
                    "thread:projects/p1/s-win.jsonl".into(),
                ],
            ),
            stage_adm,
        )?
        .result
        .expect("staged");
        let staged = list_manifest_items(tx, &sref.id);
        let proj_item = items_of_kind(&staged, "project")[0];
        assert_eq!(proj_item.source_path, format!("project:{canon_key}"));
        assert_eq!(proj_item.title.as_deref(), Some("horizonmc"));
        assert_eq!(proj_item.selected, Some(true));
        commit_import(tx, &commit_req(sref), commit_adm)?;
        let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        let missions: Vec<v1::Mission> = tx.rows::<v1::Mission>().values().cloned().collect();
        assert_eq!((projs.len(), missions.len()), (1, 1));
        assert_eq!(projs[0].name, "horizonmc");
        assert_eq!(projs[0].workspace_ref.as_ref().expect("ws").id, win_cwd);
        assert_eq!(
            missions[0].project_id,
            projs[0].r#ref.as_ref().expect("ref").id
        );
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

fn write_t3_worktree_reimport_db(t3_dir: &Path, wt_dir: &Path) {
    write_t3_db(
        t3_dir,
        "title",
        &format!(
            "INSERT INTO projection_projects VALUES
                ('p-wt', 'akort-feat', '{wt}', 'gpt-5', '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
             INSERT INTO projection_threads VALUES
                ('t-old', 'p-wt', 'Old Thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z'),
                ('t-new', 'p-wt', 'New Thread', NULL, '2026-04-02T01:00:00Z', '2026-04-02T01:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                ('m1', 't-old', 'user', 'old', '2026-04-01T01:00:00Z'),
                ('m2', 't-new', 'user', 'new', '2026-04-02T01:00:00Z');",
            wt = pstr(wt_dir),
        ),
    );
}

#[test]
fn pre_upgrade_t3_worktree_copy_does_not_suppress_canonical_parent_project_creation() {
    let tmp = TempDir::new("t3-pre-upgrade-wt-copy");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("projects/akort");
    let wt_dir = tmp.path().join("wt/akort-feat");
    make_live_worktree(&main_repo, &wt_dir, "feat");
    let t3_dir = tmp.path().join("t3-wt-reimport");
    write_t3_worktree_reimport_db(&t3_dir, &wt_dir);

    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let (old_wt_ref, _) = create_project(tx, &pstr(&wt_dir), REPO_BINDING_KIND)?;
        seed_committed_t3_row(
            tx,
            "import-pre-wt",
            &t3_dir,
            "project:p-wt",
            old_wt_ref,
            Some(pstr(&wt_dir)),
            "thread:t-old",
        );

        let copied = store::copied_item_paths(tx.sql(), SourceKind::T3Code)?;
        assert!(copied.contains("project:p-wt"));
        let scan = source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir).expect("scan");
        let plan = scan.migration.as_ref().expect("plan");
        let scanned_proj = scan
            .items
            .iter()
            .find(|i| i.source_path == "project:p-wt")
            .expect("p-wt");
        assert_eq!(
            snapshot_item_disposition(tx, scanned_proj, plan, &copied)?,
            v1::ImportItemDisposition::New
        );
        let probe = v1::ImportItem {
            source_path: "project:p-wt".into(),
            item_kind: Some("project".into()),
            ..Default::default()
        };
        assert!(!verify_snapshot_existing_copy(
            tx,
            &pstr(&t3_dir),
            &probe,
            plan,
            &copied,
            &(HashSet::new(), HashSet::new()),
        )?);

        let (preview_items, _) =
            run_snapshot_wave(tx, SourceKind::T3Code, &pstr(&t3_dir), &state_dir)?;
        let proj_preview = items_of_kind(&preview_items, "project")[0];
        assert_eq!(
            proj_preview.disposition,
            Some(v1::ImportItemDisposition::New as i32)
        );
        assert_eq!(
            proj_preview.workspace_root.as_deref(),
            Some(pstr(&main_repo).as_str())
        );

        let canonical = tx
            .rows::<v1::Project>()
            .values()
            .find(|p| {
                p.workspace_ref
                    .as_ref()
                    .is_some_and(|w| w.id == pstr(&main_repo))
            })
            .expect("canonical parent project must be created");
        assert_eq!(canonical.name, "akort");
        assert!(
            tx.rows::<v1::Project>()
                .values()
                .all(|p| p.name != "Imported (T3 Code)")
        );
        let new_mission = tx
            .rows::<v1::Mission>()
            .values()
            .find(|m| m.title == "New Thread")
            .expect("new mission");
        assert_eq!(
            new_mission.project_id,
            canonical.r#ref.as_ref().expect("ref").id
        );
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn direct_repo_import_of_live_worktree_binds_parent_repo_root() {
    let tmp = TempDir::new("direct-repo-wt");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let wt_dir = tmp.path().join("wt/horizonmc-direct");
    make_live_worktree(&main_repo, &wt_dir, "direct");
    let (main_s, wt_s) = (pstr(&main_repo), pstr(&wt_dir));
    for kind in [SourceKind::Repo, SourceKind::Dir] {
        let scan = source::scan(kind, &wt_s, &state_dir).expect("scan wt");
        assert_eq!(scan.path, wt_s);
        assert_eq!(
            scan.resolved_workspace_root.as_deref(),
            Some(main_s.as_str())
        );
    }
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let req = preview_req(SourceKind::Repo, &wt_s);
        let scan_adm = || Admitted::from_scan(source::scan(SourceKind::Repo, &wt_s, &state_dir));
        let mref = preview_import(tx, &req, scan_adm())?
            .result
            .expect("manifest");
        let items = list_manifest_items(tx, &mref.id);
        assert_eq!(items[0].source_path, wt_s);
        assert_eq!(items[0].workspace_root.as_deref(), Some(main_s.as_str()));
        let sref = stage_import(tx, &stage_req(mref, Vec::new()), scan_adm())?
            .result
            .expect("staged");
        commit_import(tx, &commit_req(sref), scan_adm())?;
        let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        assert_eq!((projs.len(), projs[0].name.as_str()), (1, "horizonmc"));
        assert_eq!(projs[0].workspace_ref.as_ref().expect("ws").id, main_s);
        assert!(project_bound_to(tx.sql(), &main_s)?.is_some());
        assert!(project_bound_to(tx.sql(), &wt_s)?.is_none());
        let dup_ref = preview_import(tx, &req, scan_adm())?.result.expect("dup");
        let disp = list_manifest_items(tx, &dup_ref.id)[0].disposition;
        assert_eq!(disp, Some(v1::ImportItemDisposition::Duplicate as i32));
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn direct_import_rejects_worktree_whose_parent_escapes_containment() {
    let tmp = TempDir::new("direct-wt-contained");
    let state_dir = tmp.state_dir();
    let wt_outside = tmp.path().join("wt/escaped-child");
    make_live_worktree(&state_dir.join("secret-parent"), &wt_outside, "escaped");
    assert!(source::scan(SourceKind::Repo, &pstr(&wt_outside), &state_dir).is_err());
    assert!(source::scan(SourceKind::Dir, &pstr(&wt_outside), &state_dir).is_err());
}

#[test]
fn direct_import_rejects_parentless_and_dangling_linked_worktrees() {
    let tmp = TempDir::new("direct-wt-parentless");
    let state_dir = tmp.state_dir();
    let wt_bare = tmp.path().join("wt/bare-direct");
    make_bare_repo_worktree(&tmp.path().join("bare/horizonmc.git"), &wt_bare, "direct");
    let bare_dot_git = tmp.path().join("bare-named/.git");
    let wt_bare_dot = tmp.path().join("wt/bare-dotgit-direct");
    make_bare_repo_worktree(&bare_dot_git, &wt_bare_dot, "dotgit");
    fs::write(bare_dot_git.join("config"), "[core]\n\tbare = true\n").expect("write bare config");
    let wt_dangling = tmp.path().join("wt/dangling-direct");
    fs::create_dir_all(&wt_dangling).expect("dangling dir");
    let dead = pstr(&tmp.path().join("gone/.git/worktrees/dead"));
    fs::write(wt_dangling.join(".git"), format!("gitdir: {dead}\n")).expect("dangling .git");
    for wt in [&wt_bare, &wt_bare_dot, &wt_dangling] {
        assert!(source::scan(SourceKind::Repo, &pstr(wt), &state_dir).is_err());
        assert!(source::scan(SourceKind::Dir, &pstr(wt), &state_dir).is_err());
    }
}

#[test]
fn direct_dir_import_rejects_plain_dir_converted_to_worktree_after_stage() {
    let tmp = TempDir::new("dir-to-wt-after-stage");
    let state_dir = tmp.state_dir();
    let main_repo = tmp.path().join("repos/horizonmc");
    let plain_dir = tmp.path().join("dirs/workspace");
    fs::create_dir_all(&plain_dir).expect("create plain dir");
    let (main_s, plain_s) = (pstr(&main_repo), pstr(&plain_dir));
    #[cfg(unix)]
    let inode_of = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        let m = fs::symlink_metadata(p).unwrap();
        (m.dev(), m.ino())
    };
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        let sref = preview_and_stage_direct(tx, SourceKind::Dir, &plain_dir, &state_dir)?;
        #[cfg(unix)]
        let before = inode_of(&plain_dir);
        make_live_worktree(&main_repo, &plain_dir, "converted");
        #[cfg(unix)]
        assert_eq!(before, inode_of(&plain_dir));
        let scan = source::scan(SourceKind::Dir, &plain_s, &state_dir).expect("rescan");
        assert_eq!(
            scan.resolved_workspace_root.as_deref(),
            Some(main_s.as_str())
        );
        let err = commit_import(tx, &commit_req(sref), Admitted::from_scan(Ok(scan)))
            .expect_err("commit must reject plain dir converted to linked worktree after stage");
        assert_eq!(
            err.into_issue().code,
            Some(v1::IssueCode::RevisionConflict as i32)
        );
        assert!(tx.rows::<v1::Project>().is_empty());
        assert!(project_bound_to(tx.sql(), &main_s)?.is_none());
        assert!(project_bound_to(tx.sql(), &plain_s)?.is_none());
        Ok(())
    })
    .expect("detached")
    .expect("ok");
}

#[test]
fn already_staged_pre_upgrade_t3_reimport_recovers_stale_duplicate_but_respects_explicit_deselection()
 {
    use v1::ImportItemDisposition::{New, Skipped};
    let tmp = TempDir::new("t3-staged-stale-dup");
    let state_dir = tmp.state_dir();
    let (main_repo, wt_dir, t3_dir) = (
        tmp.path().join("projects/akort"),
        tmp.path().join("wt/akort-feat"),
        tmp.path().join("t3-staged"),
    );
    make_live_worktree(&main_repo, &wt_dir, "feat");
    write_t3_worktree_reimport_db(&t3_dir, &wt_dir);
    let (main_s, wt_s, t3_s) = (pstr(&main_repo), pstr(&wt_dir), pstr(&t3_dir));

    for (selected_item_ids, expect_canonical) in
        [(Vec::new(), true), (vec!["thread:t-new".to_owned()], false)]
    {
        let mut state = DaemonState::default();
        let commit_adm = admit_with_turns(SourceKind::T3Code, &t3_s, &state_dir);
        let fp = commit_adm.scan.as_ref().expect("scan").fingerprint.clone();
        run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let (old_wt_ref, _) = create_project(tx, &wt_s, REPO_BINDING_KIND)?;
            seed_committed_t3_row(
                tx,
                "import-pre-wt",
                &t3_dir,
                "project:p-wt",
                old_wt_ref,
                Some(wt_s.clone()),
                "thread:t-old",
            );
            let id = "import-staged-pre";
            let items = [
                ("s-proj", "project:p-wt", "project", Skipped, Some(&wt_s)),
                ("s-told", "thread:t-old", "thread", Skipped, None),
                ("s-tnew", "thread:t-new", "thread", New, None),
            ]
            .into_iter()
            .map(|(rid, src, kind, disp, ws)| v1::ImportItem {
                r#ref: Some(tx.make_ref(ITEMS, rid, 1)),
                manifest_id: id.into(),
                source_path: src.into(),
                disposition: Some(disp as i32),
                selected: Some(disp == New),
                item_kind: Some(kind.into()),
                workspace_root: ws.cloned(),
                ..Default::default()
            })
            .collect();
            let mut row = store::ImportRow {
                id: id.into(),
                actor: tx.actor.to_owned(),
                kind: SourceKind::T3Code,
                path: t3_s.clone(),
                state: store::State::Previewed,
                record: store::ImportRecord {
                    manifest: Some(v1::ImportManifest {
                        r#ref: Some(tx.make_ref(MANIFESTS, id, 1)),
                        source_ref: Some(tx.make_ref("t3_code", &t3_s, 0)),
                        status: Some(store::State::Previewed.status() as i32),
                        item_count: 3,
                        created_at: Some(ts(tx.now)),
                        ..Default::default()
                    }),
                    items,
                    duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                    fingerprint: Some(fp.clone()),
                    snapshot_flavor: Some("t3_code".into()),
                    selected_item_ids: selected_item_ids.clone(),
                    ..Default::default()
                },
            };
            let now_ms = tx.now.timestamp_millis();
            store::insert(tx.sql(), &row, now_ms).expect("insert staged");
            advance_row_to_staged(tx, &mut row, now_ms);
            let sref = row.record.manifest.expect("manifest").r#ref.expect("ref");
            commit_import(tx, &commit_req(sref), commit_adm)?;
            let projs = tx.rows::<v1::Project>();
            let canonical = projs
                .values()
                .find(|p| p.workspace_ref.as_ref().is_some_and(|w| w.id == main_s));
            let mission = tx
                .rows::<v1::Mission>()
                .values()
                .find(|m| m.title == "New Thread")
                .expect("new mission");
            if expect_canonical {
                let p = canonical.expect("canonical parent project must be created");
                let cid = p.r#ref.as_ref().expect("ref").id.as_str();
                assert_eq!(
                    (p.name.as_str(), mission.project_id.as_str()),
                    ("akort", cid)
                );
                assert!(projs.values().all(|p| p.name != "Imported (T3 Code)"));
            } else {
                assert!(canonical.is_none());
                assert!(project_bound_to(tx.sql(), &main_s)?.is_none());
            }
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }
}
