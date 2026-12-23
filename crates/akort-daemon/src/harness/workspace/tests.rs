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

#[tokio::test]
async fn agent_workspace_follows_mission_project_ref() {
    use std::sync::Arc;

    use crate::clock::ManualClock;
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    let dir = TempDir::new("workspace-agent");
    let ws = dir.0.join("ws");
    std::fs::create_dir(&ws).unwrap();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.0.join("state"))
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .unwrap();
    let (agent_id, workspace_id) = daemon.read(|state| {
        state
            .rows::<v1::Agent>()
            .keys()
            .find_map(|id| Some((id.clone(), agent_workspace_id(state, id)?)))
            .expect("atlas seed has an agent with a project workspace")
    });
    let resolver = WorkspaceResolver::new([(workspace_id, ws.clone())]).unwrap();
    let resolved = daemon.read(|state| resolver.resolve_agent(state, &agent_id));
    assert_eq!(resolved, Ok(std::fs::canonicalize(&ws).unwrap()));
    assert_eq!(
        daemon.read(|state| resolver.resolve_agent(state, "agent-unknown")),
        Err(WorkspaceError::NoWorkspace("agent-unknown".into()))
    );
    let key = SessionKey {
        agent_id: agent_id.clone(),
        harness_key: "h".into(),
        provider_key: "h".into(),
        account_key: "a".into(),
    };
    for (model_key, expected) in [("model-x", Some("model-x".to_owned())), ("  ", None)] {
        let (pinned, model_key) = (key.clone(), model_key.to_owned());
        crate::harness::session_store::write(&daemon, move |tx| {
            crate::harness::session_store::put_live_pin(tx, &pinned);
            let mut pin = tx.get::<v1::Pin>(&pinned.agent_id).cloned().unwrap();
            pin.route.as_mut().unwrap().model_key = model_key;
            tx.put(pin);
            Ok(())
        })
        .await
        .unwrap();
        let spec = daemon
            .read(|state| resolver.launch_spec(state, &key))
            .unwrap();
        assert_eq!(spec.cwd, std::fs::canonicalize(&ws).unwrap());
        assert_eq!(spec.model, expected);
    }
    daemon.shutdown();
}

#[tokio::test]
async fn launch_spec_populates_role_from_canonical_agent_row() {
    use std::sync::Arc;

    use crate::clock::ManualClock;
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    let dir = TempDir::new("workspace-role");
    let ws = dir.0.join("ws");
    std::fs::create_dir(&ws).unwrap();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.0.join("state"))
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .unwrap();
    let (agent_id, workspace_id) = daemon.read(|state| {
        state
            .rows::<v1::Agent>()
            .keys()
            .find_map(|id| Some((id.clone(), agent_workspace_id(state, id)?)))
            .expect("atlas seed has an agent with a project workspace")
    });
    let resolver = WorkspaceResolver::new([(workspace_id, ws)]).unwrap();
    let key = SessionKey {
        agent_id: agent_id.clone(),
        harness_key: "h".into(),
        provider_key: "h".into(),
        account_key: "a".into(),
    };
    for (role_key, expected) in [
        ("researcher", Some(CanonicalRole::Researcher)),
        ("implementer", Some(CanonicalRole::Implementer)),
        ("custom-unmapped", None),
    ] {
        let (id, role_key) = (agent_id.clone(), role_key.to_owned());
        crate::harness::session_store::write(&daemon, move |tx| {
            let mut agent = tx.get::<v1::Agent>(&id).cloned().unwrap();
            agent.role_key = role_key;
            tx.put(agent);
            Ok(())
        })
        .await
        .unwrap();
        let spec = daemon
            .read(|state| resolver.launch_spec(state, &key))
            .unwrap();
        assert_eq!(spec.role(), expected);
    }
    daemon.shutdown();
}

#[tokio::test]
async fn dir_binding_resolves_non_git_dir_and_enforces_containment() {
    use std::sync::Arc;

    use crate::clock::ManualClock;
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    let dir = TempDir::new("workspace-dir-binding");
    let base = std::fs::canonicalize(&dir.0).unwrap();
    let state_dir = base.join("state");
    let plain_dir = base.join("plain-workspace");
    std::fs::create_dir(&plain_dir).unwrap();
    let plain_str = plain_dir.to_str().unwrap().to_owned();

    let daemon = AkortDaemon::open(
        DaemonConfig::new(&state_dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .unwrap();
    let (agent_id, project_id) = daemon.read(|state| {
        state
            .rows::<v1::Agent>()
            .keys()
            .find_map(|id| {
                let (pid, _) = agent_workspace(state, id)?;
                Some((id.clone(), pid.to_owned()))
            })
            .expect("atlas seed has an agent with a project")
    });

    let bind_project = |kind: &'static str, root: String, store_root: Option<String>| {
        let daemon = daemon.clone();
        let project_id = project_id.clone();
        async move {
            crate::harness::session_store::write(&daemon, move |tx| {
                let mut project = tx.get::<v1::Project>(&project_id).cloned().unwrap();
                project.workspace_ref = Some(tx.make_ref(kind, &root, 0));
                tx.put(project);
                if let Some(bound) = store_root {
                    crate::docs::bind_repo(tx, &project_id, &bound).expect("store bound root");
                }
                Ok(())
            })
            .await
            .unwrap();
        }
    };

    bind_project(DIR_BINDING_KIND, plain_str.clone(), Some(plain_str.clone())).await;

    let no_state_resolver = WorkspaceResolver::new([]).unwrap();
    assert!(matches!(
        daemon.read(|state| no_state_resolver.resolve_agent(state, &agent_id)),
        Err(WorkspaceError::Invalid { reason, .. }) if reason.contains("no daemon state dir")
    ));

    let resolver = WorkspaceResolver::new([])
        .unwrap()
        .with_state_dir(&state_dir);
    assert_eq!(
        daemon.read(|state| resolver.resolve_agent(state, &agent_id)),
        Ok(plain_dir.clone())
    );

    bind_project(
        REPO_BINDING_KIND,
        plain_str.clone(),
        Some(plain_str.clone()),
    )
    .await;
    assert!(matches!(
        daemon.read(|state| resolver.resolve_agent(state, &agent_id)),
        Err(WorkspaceError::Invalid { reason, .. }) if reason.contains("repo binding is not contained")
    ));

    let other_dir = base.join("other-workspace");
    std::fs::create_dir(&other_dir).unwrap();
    bind_project(
        DIR_BINDING_KIND,
        other_dir.to_str().unwrap().to_owned(),
        Some(plain_str.clone()),
    )
    .await;
    assert!(matches!(
        daemon.read(|state| resolver.resolve_agent(state, &agent_id)),
        Err(WorkspaceError::Invalid { reason, .. }) if reason.contains("not the project's stored dir binding")
    ));

    let dotted = format!("{}/../plain-workspace", plain_dir.display());
    bind_project(DIR_BINDING_KIND, dotted.clone(), Some(dotted)).await;
    assert!(matches!(
        daemon.read(|state| resolver.resolve_agent(state, &agent_id)),
        Err(WorkspaceError::Invalid { reason, .. }) if reason.contains("dir binding is not contained")
    ));

    let regular_file = base.join("just-a-file");
    std::fs::write(&regular_file, b"hello").unwrap();
    let file_str = regular_file.to_str().unwrap().to_owned();
    bind_project(DIR_BINDING_KIND, file_str.clone(), Some(file_str)).await;
    assert!(matches!(
        daemon.read(|state| resolver.resolve_agent(state, &agent_id)),
        Err(WorkspaceError::Invalid { reason, .. }) if reason.contains("not a directory")
    ));

    let inside_state = state_dir.join("nested");
    std::fs::create_dir_all(&inside_state).unwrap();
    let inside_str = inside_state.to_str().unwrap().to_owned();
    bind_project(DIR_BINDING_KIND, inside_str.clone(), Some(inside_str)).await;
    assert!(matches!(
        daemon.read(|state| resolver.resolve_agent(state, &agent_id)),
        Err(WorkspaceError::Invalid { reason, .. }) if reason.contains("dir binding is not contained")
    ));

    #[cfg(unix)]
    {
        let link = base.join("symlink-workspace");
        std::os::unix::fs::symlink(&plain_dir, &link).unwrap();
        let link_str = link.to_str().unwrap().to_owned();
        bind_project(DIR_BINDING_KIND, link_str.clone(), Some(link_str)).await;
        assert!(matches!(
            daemon.read(|state| resolver.resolve_agent(state, &agent_id)),
            Err(WorkspaceError::Invalid { reason, .. }) if reason.contains("dir binding is not contained")
        ));
    }

    daemon.shutdown();
}

#[tokio::test]
async fn launch_spec_spills_oversized_folder_lists_to_secure_manifest() {
    use std::sync::Arc;

    use crate::clock::ManualClock;
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    let dir = TempDir::new("workspace-env-budget");
    let base = crate::import::strip_windows_verbatim(&std::fs::canonicalize(&dir.0).unwrap());
    let state_dir = base.join("state");
    let nested = base.join("a".repeat(80)).join("b".repeat(80));
    std::fs::create_dir_all(&nested).unwrap();
    let mut folders = Vec::new();
    for i in 0..128 {
        let p = nested.join(format!("repo-{i:03}"));
        std::fs::create_dir(&p).unwrap();
        folders.push(v1::TrackedFolder {
            path: p.to_str().unwrap().to_owned(),
            name: format!("r{i}"),
        });
    }
    let target_paths: Vec<String> = folders.iter().map(|f| f.path.clone()).collect();
    assert!(serde_json::to_string(&target_paths).unwrap().len() > MAX_LAUNCH_FOLDERS_ENV_BYTES);

    let daemon = AkortDaemon::open(
        DaemonConfig::new(&state_dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .unwrap();
    let (agent_id, mission_id, project_id) = daemon.read(|state| {
        state
            .rows::<v1::Agent>()
            .keys()
            .find_map(|id| {
                let (mid, pid) = agent_mission_project(state, id)?;
                Some((id.clone(), mid.to_owned(), pid.to_owned()))
            })
            .expect("atlas seed agent")
    });
    let target_paths_for_write = target_paths.clone();
    crate::harness::session_store::write(&daemon, move |tx| {
        let settings = v1::ProjectSettings {
            tracked_folders: folders,
            ..Default::default()
        };
        crate::projects::write_project_settings(tx.sql(), &project_id, &settings, tx.now).unwrap();
        let mut project = tx.get::<v1::Project>(&project_id).cloned().unwrap();
        project.workspace_ref = None;
        project.settings = Some(settings);
        tx.put(project);
        tx.internal()
            .missions
            .get_mut(&mission_id)
            .unwrap()
            .target_folders = target_paths_for_write.clone();
        let mut mission = tx.get::<v1::Mission>(&mission_id).cloned().unwrap();
        mission.target_folders = target_paths_for_write;
        tx.put(mission);
        Ok(())
    })
    .await
    .unwrap();

    let resolver = WorkspaceResolver::new([])
        .unwrap()
        .with_state_dir(&state_dir);
    let key = SessionKey {
        agent_id,
        harness_key: "h".into(),
        provider_key: "p".into(),
        account_key: "a".into(),
    };
    let spec = daemon
        .read(|state| resolver.launch_spec(state, &key))
        .expect("128-folder launch must spill cleanly to manifest");
    assert!(!spec.env.contains_key(ENV_TARGET_FOLDERS));
    assert!(!spec.env.contains_key(ENV_TRACKED_FOLDERS));
    assert!(
        spec.env
            .values()
            .all(|v| v.len() <= MAX_LAUNCH_FOLDERS_ENV_BYTES)
    );
    let manifest_path = PathBuf::from(spec.env.get(ENV_FOLDERS_MANIFEST).expect("manifest env"));
    assert!(manifest_path.starts_with(state_dir.join(LAUNCH_CONTEXT_DIR)));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&manifest_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let body: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    assert_eq!(
        body["target_folders"],
        serde_json::Value::from(target_paths.clone())
    );
    assert_eq!(
        body["tracked_folders"],
        serde_json::Value::from(target_paths)
    );
    daemon.shutdown();
}
