use super::*;
use crate::harness::session_store::test_support::TempDir;

#[test]
fn resolves_known_ids_to_canonical_dirs() {
    let dir = TempDir::new("workspace-resolve");
    std::fs::create_dir(dir.0.join("ws")).unwrap();
    let dotted = dir.0.join("ws").join("..").join("ws");
    let resolver = WorkspaceResolver::new([("ws-1".to_owned(), dotted)]).unwrap();
    let resolved = resolver.resolve("ws-1").unwrap();
    assert_eq!(resolved, std::fs::canonicalize(dir.0.join("ws")).unwrap());
    assert!(resolved.is_absolute());
}

#[test]
fn unknown_id_fails_closed() {
    let resolver = WorkspaceResolver::new([]).unwrap();
    assert_eq!(
        resolver.resolve("ws-x"),
        Err(WorkspaceError::Unknown("ws-x".into()))
    );
}

#[test]
fn construction_rejects_missing_paths_files_and_blank_ids() {
    let dir = TempDir::new("workspace-invalid");
    let file = dir.0.join("file");
    std::fs::write(&file, b"x").unwrap();
    for (id, path) in [
        ("missing", dir.0.join("nope")),
        ("file", file),
        (" ", dir.0.clone()),
    ] {
        assert!(
            matches!(
                WorkspaceResolver::new([(id.to_owned(), path)]),
                Err(WorkspaceError::Invalid { .. })
            ),
            "{id:?}"
        );
    }
}

#[test]
fn construction_rejects_duplicate_ids() {
    let dir = TempDir::new("workspace-dup");
    let entries = [
        ("ws".to_owned(), dir.0.clone()),
        ("ws".to_owned(), dir.0.clone()),
    ];
    assert!(matches!(
        WorkspaceResolver::new(entries),
        Err(WorkspaceError::Invalid { reason, .. }) if reason == "duplicate workspace id"
    ));
}

#[test]
fn resolve_fails_closed_when_the_dir_drifts() {
    let dir = TempDir::new("workspace-drift");
    let ws = dir.0.join("ws");
    std::fs::create_dir(&ws).unwrap();
    let resolver = WorkspaceResolver::new([("ws".to_owned(), ws.clone())]).unwrap();
    std::fs::remove_dir(&ws).unwrap();
    std::fs::write(&ws, b"now a file").unwrap();
    assert!(matches!(
        resolver.resolve("ws"),
        Err(WorkspaceError::Invalid { .. })
    ));
    std::fs::remove_file(&ws).unwrap();
    assert!(matches!(
        resolver.resolve("ws"),
        Err(WorkspaceError::Invalid { .. })
    ));
}

fn launch_error_of_imported_project(id: &Path, state_dir: Option<&Path>) -> WorkspaceError {
    let workspace = v1::Ref {
        kind: IMPORTED_WORKSPACE_KIND.into(),
        id: id.to_str().unwrap().into(),
        ..Default::default()
    };
    let project = v1::Project {
        workspace_ref: Some(workspace),
        ..Default::default()
    };
    let mut state = DaemonState::default();
    state.tables.projects.insert("p1".into(), project);
    let sql = rusqlite::Connection::open_in_memory().unwrap();
    sql.execute_batch(
        "CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL);",
    )
    .unwrap();
    resolve_mission_or_project_workspace(&state, Some(&sql), None, state_dir, "p1", None)
        .unwrap_err()
}

#[test]
fn an_imported_folder_around_the_state_dir_says_so() {
    let dir = TempDir::new("workspace-imported");
    let home = std::fs::canonicalize(&dir.0).unwrap();
    let state_dir = home.join(".local/state/akort");
    std::fs::create_dir_all(&state_dir).unwrap();
    let error = launch_error_of_imported_project(&home, Some(&state_dir));
    assert_eq!(
        error,
        WorkspaceError::ContainsStateDir(home.to_str().unwrap().into())
    );
    assert_eq!(
        error.to_string(),
        format!(
            "cannot run agents in {home:?} because it contains Akort's state folder; open a subfolder or repository instead"
        )
    );
}

#[test]
fn any_other_unbound_imported_project_says_it_is_not_bound() {
    let dir = TempDir::new("workspace-imported-other");
    let base = std::fs::canonicalize(&dir.0).unwrap();
    let state_dir = base.join("state");
    let other = base.join("other");
    for path in [&state_dir, &other] {
        std::fs::create_dir(path).unwrap();
    }
    for (id, state_dir) in [
        (other.as_path(), Some(state_dir.as_path())),
        (&base.join("gone"), Some(&state_dir)),
        (Path::new("imported:t3_code"), Some(&state_dir)),
        (&base, None),
    ] {
        let error = launch_error_of_imported_project(id, state_dir);
        assert_eq!(error, WorkspaceError::NotBound(id.to_str().unwrap().into()));
        assert!(error.to_string().contains("not bound to a folder"));
    }
}

#[test]
fn a_mission_may_target_the_configured_folder_only_while_it_is_there() {
    let dir = TempDir::new("workspace-eligible");
    let base = std::fs::canonicalize(&dir.0).unwrap();
    let folders = ["bound", "configured", "tracked"].map(|name| base.join(name));
    std::fs::create_dir(&folders[1]).unwrap();
    let resolver = WorkspaceResolver::new([("ws".to_owned(), folders[1].clone())]).unwrap();
    let [bound, configured, tracked] = folders.each_ref().map(|folder| {
        let folder = akort_daemon_kernel::fsutil::strip_windows_verbatim(folder);
        folder.to_str().unwrap().to_owned()
    });
    let sql = rusqlite::Connection::open_in_memory().unwrap();
    sql.execute_batch(
        "CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL);
         CREATE TABLE project_settings (project_id TEXT, icon_kind, icon_value, icon_color, favicon_path, archived, memory_max_mib INTEGER NOT NULL DEFAULT 0, memory_high_mib INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE project_tracked_folders (project_id TEXT, ordinal INTEGER, folder_path TEXT, folder_name TEXT);",
    )
    .unwrap();
    sql.execute(
        "INSERT INTO project_repo_bindings VALUES ('p1', ?1)",
        [&bound],
    )
    .unwrap();
    for (ordinal, folder) in [&tracked, &configured].into_iter().enumerate() {
        sql.execute(
            "INSERT INTO project_tracked_folders VALUES ('p1', ?1, ?2, '')",
            rusqlite::params![ordinal as i64, folder],
        )
        .unwrap();
    }
    let mut project = v1::Project {
        r#ref: Some(v1::Ref {
            id: "p1".into(),
            ..Default::default()
        }),
        workspace_ref: Some(v1::Ref {
            kind: crate::projects::WORKSPACE_REF_KIND.into(),
            id: "ws".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let eligible = |project: &v1::Project| {
        crate::projects::eligible_project_folders(&sql, Some(&resolver), project)
    };
    let in_order = [bound.clone(), configured.clone(), tracked.clone()];
    assert_eq!(eligible(&project), in_order, "each folder once");

    sql.execute("DELETE FROM project_tracked_folders WHERE ordinal = 1", [])
        .unwrap();
    assert_eq!(eligible(&project), in_order);
    std::fs::remove_dir(&folders[1]).unwrap();
    assert_eq!(eligible(&project), [bound.clone(), tracked.clone()]);
    std::fs::create_dir(&folders[1]).unwrap();
    project.workspace_ref.as_mut().unwrap().kind = DIR_BINDING_KIND.into();
    assert_eq!(eligible(&project), [bound, tracked]);
}

#[cfg(unix)]
#[test]
fn a_vanished_configured_folder_does_not_vouch_for_its_unspaced_sibling() {
    let dir = TempDir::new("workspace-spaced");
    let base = std::fs::canonicalize(&dir.0).unwrap();
    let [state_dir, spaced, sibling] = ["state", "ws ", "ws"].map(|name| base.join(name));
    for folder in [&state_dir, &spaced, &sibling] {
        std::fs::create_dir(folder).unwrap();
    }
    let resolver = WorkspaceResolver::new([("ws-1".to_owned(), spaced.clone())]).unwrap();
    let sql = rusqlite::Connection::open_in_memory().unwrap();
    sql.execute_batch(
        "CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL);
         CREATE TABLE project_settings (project_id TEXT, icon_kind, icon_value, icon_color, favicon_path, archived, memory_max_mib INTEGER NOT NULL DEFAULT 0, memory_high_mib INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE project_tracked_folders (project_id TEXT, ordinal INTEGER, folder_path TEXT, folder_name TEXT);",
    )
    .unwrap();
    let mut state = DaemonState::default();
    let project = v1::Project {
        workspace_ref: Some(v1::Ref {
            kind: crate::projects::WORKSPACE_REF_KIND.into(),
            id: "ws-1".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    state.tables.projects.insert("p1".into(), project);
    let target = sibling.to_str().unwrap().to_owned();
    let mission = v1::Mission {
        project_id: "p1".into(),
        target_folders: vec![target.clone()],
        ..Default::default()
    };
    state.tables.missions.insert("m1".into(), mission);
    let resolve = || {
        resolve_mission_or_project_workspace(
            &state,
            Some(&sql),
            Some(&resolver),
            Some(&state_dir),
            "p1",
            Some("m1"),
        )
    };
    assert_eq!(resolve().unwrap().cwd, sibling);
    std::fs::remove_dir(&spaced).unwrap();
    assert_eq!(resolve().unwrap_err(), ineligible_target(&target));

    sql.execute(
        "INSERT INTO project_tracked_folders VALUES ('p1', 0, ?1, '')",
        [&target],
    )
    .unwrap();
    assert_eq!(resolve().unwrap().cwd, sibling, "tracked on its own");
}
