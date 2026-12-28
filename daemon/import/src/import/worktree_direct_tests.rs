// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::Path;

use super::worktree_tests::{
    TempDir, admit_with_turns, cmd_meta, items_of_kind, make_live_worktree, pstr, write_t3_db,
};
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
                duplicate_count: 0,
                created_at: Some(ts(tx.now)),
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
            created: Vec::new(),
            mission_id: None,
            snapshot_flavor: kind.stored_flavor().map(str::to_owned),
            selected_item_ids: Vec::new(),
        },
    };
    let now_ms = tx.now.timestamp_millis();
    store::insert(tx.sql(), &row, now_ms).expect("insert cached direct manifest");
    if initial_state == store::State::Staged {
        row.state = store::State::Staged;
        if let Some(m) = row.record.manifest.as_mut() {
            m.status = Some(store::State::Staged.status() as i32);
            if let Some(r) = m.r#ref.as_mut() {
                r.revision = 2;
            }
        }
        store::update(tx.sql(), &row, store::State::Previewed, now_ms)
            .expect("advance cached direct manifest to staged");
    }
    row.record
        .manifest
        .as_ref()
        .and_then(|m| m.r#ref.clone())
        .expect("manifest ref")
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
            let mref = seed_pre_upgrade_direct_manifest(tx, kind, &wt_dir, &state_dir, initial_state);
            let commit_ref = if initial_state == store::State::Previewed {
                let sref = stage_import(
                    tx,
                    &v1::StageImportRequest {
                        meta: cmd_meta(mref.revision),
                        manifest_ref: Some(mref),
                        duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                        selected_item_ids: Vec::new(),
                    },
                    stage_adm,
                )?
                .result
                .expect("staged ref");
                let staged_items = store::list_items(tx.sql(), &sref.id, None).expect("items");
                assert_eq!(staged_items[0].1.source_path, pstr(&wt_dir));
                assert_eq!(
                    staged_items[0].1.workspace_root.as_deref(),
                    Some(pstr(&main_repo).as_str())
                );
                sref
            } else {
                mref
            };
            let copy = commit_import(
                tx,
                &v1::CommitImportRequest {
                    meta: cmd_meta(commit_ref.revision),
                    manifest_ref: Some(commit_ref.clone()),
                },
                commit_adm,
            )?
            .result
            .expect("committed project ref");
            assert_eq!(copy.kind, PROJECTS);
            let committed_items = store::list_items(tx.sql(), &commit_ref.id, None).expect("items");
            assert_eq!(
                committed_items[0].1.workspace_root.as_deref(),
                Some(pstr(&main_repo).as_str())
            );
            let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
            assert_eq!(projs.len(), 1);
            let ws = projs[0].workspace_ref.as_ref().expect("ws");
            assert_eq!((ws.kind.as_str(), ws.id.as_str()), (expected_binding, pstr(&main_repo).as_str()));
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
    fs::create_dir_all(&wt_subdir).expect("create worktree subdir");
    let standalone_subdir = main_repo.join("packages/web");
    fs::create_dir_all(&standalone_subdir).expect("create standalone subdir");

    let standalone_scan =
        source::scan(SourceKind::Dir, &pstr(&standalone_subdir), &state_dir).expect("standalone dir");
    assert_eq!(standalone_scan.path, pstr(&standalone_subdir));
    assert_eq!(standalone_scan.resolved_workspace_root, None);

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
        let req = v1::PreviewImportRequest {
            meta: None,
            source_ref: Some(v1::Ref {
                kind: "dir".into(),
                id: pstr(&wt_subdir),
                revision: 0,
                ..Default::default()
            }),
        };
        let mref = preview_import(tx, &req, p_adm)?.result.expect("manifest");
        let items = store::list_items(tx.sql(), &mref.id, None).expect("items");
        assert_eq!(items[0].1.source_path, pstr(&wt_subdir));
        assert_eq!(
            items[0].1.workspace_root.as_deref(),
            Some(pstr(&main_repo).as_str())
        );
        let sref = stage_import(
            tx,
            &v1::StageImportRequest {
                meta: cmd_meta(mref.revision),
                manifest_ref: Some(mref),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: Vec::new(),
            },
            s_adm,
        )?
        .result
        .expect("staged");
        commit_import(
            tx,
            &v1::CommitImportRequest {
                meta: cmd_meta(sref.revision),
                manifest_ref: Some(sref),
            },
            c_adm,
        )?;
        let projs: Vec<v1::Project> = tx.rows::<v1::Project>().values().cloned().collect();
        assert_eq!(projs.len(), 1);
        assert_eq!(projs[0].name, "horizonmc");
        let ws = projs[0].workspace_ref.as_ref().expect("ws");
        assert_eq!(
            (ws.kind.as_str(), ws.id.as_str()),
            (DIR_BINDING_KIND, pstr(&main_repo).as_str())
        );
        assert!(project_bound_to(tx.sql(), &pstr(&main_repo))?.is_some());
        assert!(project_bound_to(tx.sql(), &pstr(&wt_subdir))?.is_none());

        let dup_ref = preview_import(tx, &req, p2_adm)?.result.expect("dup");
        let dup_items = store::list_items(tx.sql(), &dup_ref.id, None).expect("dup items");
        assert_eq!(
            dup_items[0].1.disposition,
            Some(v1::ImportItemDisposition::Duplicate as i32)
        );
        Ok(())
    })
    .expect("detached")
    .expect("ok");

    let secret_main = state_dir.join("secret-parent");
    let escaped_wt = tmp.path().join("wt/escaped-sub");
    make_live_worktree(&secret_main, &escaped_wt, "escaped-sub");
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
    let body = format!(
        "INSERT INTO projection_projects VALUES
            ('{uuid}', 'Legacy Title', NULL, NULL, '2026-04-01T00:00:00Z', '2026-04-01T00:00:00Z');
         INSERT INTO projection_threads VALUES
            ('t-old', '{uuid}', 'Old Thread', NULL, '2026-04-01T01:00:00Z', '2026-04-01T01:00:00Z'),
            ('t-new', '{uuid}', 'New Thread', NULL, '2026-04-02T01:00:00Z', '2026-04-02T01:00:00Z');
         INSERT INTO projection_thread_messages VALUES
            ('m1', 't-old', 'user', 'old msg', '2026-04-01T01:00:00Z'),
            ('m2', 't-new', 'user', 'new msg', '2026-04-02T01:00:00Z');"
    );
    write_t3_db(&t3_dir, "title", &body);

    let mut state = DaemonState::default();
    let run_wave = |tx: &mut Tx| -> Result<(Vec<v1::ImportItem>, Vec<v1::ImportItem>), Rejection> {
        let p_adm = Admitted::from_scan(source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir));
        let s_adm = Admitted::from_scan(source::scan(SourceKind::T3Code, &pstr(&t3_dir), &state_dir));
        let c_adm = admit_with_turns(SourceKind::T3Code, &pstr(&t3_dir), &state_dir);
        let req = v1::PreviewImportRequest {
            meta: None,
            source_ref: Some(v1::Ref {
                kind: "t3_code".into(),
                id: pstr(&t3_dir),
                revision: 0,
                ..Default::default()
            }),
        };
        let mref = preview_import(tx, &req, p_adm)?.result.expect("manifest");
        let preview_items = store::list_items(tx.sql(), &mref.id, None)
            .expect("preview items")
            .into_iter()
            .map(|(_, i)| i)
            .collect();
        let sref = stage_import(
            tx,
            &v1::StageImportRequest {
                meta: cmd_meta(mref.revision),
                manifest_ref: Some(mref),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: Vec::new(),
            },
            s_adm,
        )?
        .result
        .expect("staged");
        commit_import(
            tx,
            &v1::CommitImportRequest {
                meta: cmd_meta(sref.revision),
                manifest_ref: Some(sref.clone()),
            },
            c_adm,
        )?;
        let committed_items = store::list_items(tx.sql(), &sref.id, None)
            .expect("committed items")
            .into_iter()
            .map(|(_, i)| i)
            .collect();
        Ok((preview_items, committed_items))
    };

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
        let mut prior_row = store::ImportRow {
            id: "import-pre-upgrade".into(),
            actor: tx.actor.to_owned(),
            kind: SourceKind::T3Code,
            path: pstr(&t3_dir),
            state: store::State::Previewed,
            record: store::ImportRecord {
                manifest: Some(v1::ImportManifest {
                    r#ref: Some(tx.make_ref(MANIFESTS, "import-pre-upgrade", 1)),
                    source_ref: Some(tx.make_ref("t3_code", &pstr(&t3_dir), 0)),
                    status: Some(store::State::Previewed.status() as i32),
                    item_count: 2,
                    duplicate_count: 0,
                    created_at: Some(ts(tx.now)),
                }),
                items: vec![
                    v1::ImportItem {
                        source_path: format!("project:{uuid}"),
                        disposition: Some(v1::ImportItemDisposition::Imported as i32),
                        copy_ref: Some(legacy_ref.clone()),
                        item_kind: Some("project".into()),
                        ..Default::default()
                    },
                    v1::ImportItem {
                        source_path: "thread:t-old".into(),
                        disposition: Some(v1::ImportItemDisposition::Imported as i32),
                        copy_ref: Some(tx.make_ref(MISSIONS, "mission-old", 1)),
                        item_kind: Some("thread".into()),
                        ..Default::default()
                    },
                ],
                created: vec![legacy_ref],
                snapshot_flavor: Some("t3_code".into()),
                ..Default::default()
            },
        };
        let prior_ts = tx.now.timestamp_millis() - 10_000;
        store::insert(tx.sql(), &prior_row, prior_ts).expect("seed pre-upgrade previewed manifest");
        prior_row.state = store::State::Staged;
        store::update(tx.sql(), &prior_row, store::State::Previewed, prior_ts + 1)
            .expect("advance pre-upgrade manifest to staged");
        prior_row.state = store::State::Committed;
        if let Some(m) = prior_row.record.manifest.as_mut() {
            m.status = Some(store::State::Committed.status() as i32);
            if let Some(r) = m.r#ref.as_mut() {
                r.revision = 3;
            }
        }
        store::update(tx.sql(), &prior_row, store::State::Staged, prior_ts + 2)
            .expect("advance pre-upgrade manifest to committed");

        let (preview_items, committed_items) = run_wave(tx)?;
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
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].r#ref.as_ref().expect("ref").id, legacy_id);
        let missions: Vec<v1::Mission> = tx.rows::<v1::Mission>().values().cloned().collect();
        assert_eq!(missions.len(), 1);
        assert_eq!(missions[0].title, "New Thread");
        assert_eq!(missions[0].project_id, legacy_id);

        let conn = rusqlite::Connection::open(t3_dir.join("statev2.sqlite")).expect("open t3");
        conn.execute_batch(&format!(
            "INSERT INTO projection_threads VALUES
                ('t-third', '{uuid}', 'Third Thread', NULL, '2026-04-03T01:00:00Z', '2026-04-03T01:00:00Z');
             INSERT INTO projection_thread_messages VALUES
                ('m3', 't-third', 'user', 'third msg', '2026-04-03T01:00:00Z');"
        ))
        .expect("insert third thread");
        drop(conn);

        run_wave(tx)?;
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
