// SPDX-License-Identifier: AGPL-3.0-only
use std::path::Path;

use super::super::roots::record_workspace_roots;
use super::*;
use crate::harness::workspace::{WorkspaceResolver, resolve_mission_or_project_workspace};
use crate::test_support::TempDir;

const PROJECT: &str = "p1";
const MISSION: &str = "m1";
const WORKSPACE: &str = "ws";

const A: Option<usize> = Some(0);
const B: Option<usize> = Some(1);

/// Which of the folders A and B each source of a working folder names.
#[derive(Debug, Clone, Copy)]
struct Setup {
    configured: Option<usize>,
    bound: Option<usize>,
    target: Option<usize>,
}

fn setup(configured: Option<usize>, bound: Option<usize>, target: Option<usize>) -> Setup {
    Setup {
        configured,
        bound,
        target,
    }
}

struct World {
    folders: [PathBuf; 2],
    state_dir: PathBuf,
    _dir: TempDir,
}

struct Host {
    state: DaemonState,
    sql: rusqlite::Connection,
    resolver: WorkspaceResolver,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new("gate-launch-folder");
        let base = std::fs::canonicalize(&dir.0).expect("canonical temp dir");
        let base = crate::import::strip_windows_verbatim(&base);
        let [a, b, state_dir] = ["a", "b", "state"].map(|name| base.join(name));
        for folder in [&a, &b, &state_dir] {
            std::fs::create_dir(folder).expect("folder");
        }
        Self {
            folders: [a, b],
            state_dir,
            _dir: dir,
        }
    }

    fn text(&self, folder: usize) -> &str {
        self.folders[folder].to_str().expect("utf-8")
    }

    fn start(&self, setup: Setup) -> Host {
        let configured = setup
            .configured
            .map(|folder| (WORKSPACE.to_owned(), self.folders[folder].clone()));
        let resolver = WorkspaceResolver::new(configured).expect("resolver");
        let sql = rusqlite::Connection::open_in_memory().expect("open");
        sql.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL);
             CREATE TABLE project_settings (project_id TEXT PRIMARY KEY, icon_kind, icon_value, icon_color, favicon_path, archived);
             CREATE TABLE project_tracked_folders (project_id TEXT, ordinal INTEGER, folder_path TEXT, folder_name TEXT);",
        )
        .expect("tables");
        record_workspace_roots(&sql, Some(&resolver)).expect("record");
        for folder in 0..self.folders.len() {
            sql.execute(
                "INSERT INTO project_tracked_folders VALUES (?1, ?2, ?3, '')",
                params![PROJECT, folder as i64, self.text(folder)],
            )
            .expect("track");
        }
        if let Some(folder) = setup.bound {
            sql.execute(
                "INSERT INTO project_repo_bindings VALUES (?1, ?2)",
                params![PROJECT, self.text(folder)],
            )
            .expect("bind");
        }
        let mut state = DaemonState::default();
        let workspace_ref = v1::Ref {
            kind: "workspaces".into(),
            id: WORKSPACE.into(),
            ..Default::default()
        };
        let project = v1::Project {
            r#ref: Some(v1::Ref {
                id: PROJECT.into(),
                ..Default::default()
            }),
            workspace_ref: Some(workspace_ref),
            ..Default::default()
        };
        state.tables.projects.insert(PROJECT.into(), project);
        let mission = v1::Mission {
            project_id: PROJECT.into(),
            target_folders: setup
                .target
                .map(|folder| self.text(folder).to_owned())
                .into_iter()
                .collect(),
            ..Default::default()
        };
        state.tables.missions.insert(MISSION.into(), mission);
        Host {
            state,
            sql,
            resolver,
        }
    }

    fn launch(&self, host: &Host) -> Option<PathBuf> {
        resolve_mission_or_project_workspace(
            &host.state,
            Some(&host.sql),
            Some(&host.resolver),
            Some(&self.state_dir),
            PROJECT,
            Some(MISSION),
        )
        .ok()
        .map(|resolved| crate::import::strip_windows_verbatim(&resolved.cwd))
    }
}

fn attached(root: &Path, host: &Host) -> NativeBindingMeta {
    NativeBindingMeta {
        project_id: PROJECT.into(),
        root: root.to_owned(),
        repo_root: crate::docs::bound_root(&host.sql, PROJECT).expect("bound root"),
        witness: SourceWitness::default(),
    }
}

fn is_open(binding: &NativeBindingMeta, host: &Host) -> bool {
    binding
        .is_current(&host.state, &host.sql, MISSION)
        .expect("ledger")
}

#[test]
fn a_design_stays_open_only_while_launch_uses_its_folder_and_the_repo_binding_is_the_same() {
    let world = World::new();
    let cases = [
        (
            "repo only, rebound",
            (None, A, None),
            (None, B, None),
            false,
        ),
        (
            "repo only, unbound",
            (None, A, None),
            (None, None, None),
            false,
        ),
        (
            "repo only, now configured alike",
            (None, A, None),
            (A, A, None),
            true,
        ),
        (
            "repo only, now configured elsewhere",
            (None, A, None),
            (B, A, None),
            false,
        ),
        (
            "configured only, moved",
            (A, None, None),
            (B, None, None),
            false,
        ),
        (
            "configured only, removed",
            (A, None, None),
            (None, None, None),
            false,
        ),
        (
            "configured only, bound later",
            (A, None, None),
            (A, A, None),
            false,
        ),
        ("both, configured moved", (A, A, None), (B, A, None), false),
        (
            "both, configured removed",
            (A, A, None),
            (None, A, None),
            true,
        ),
        ("both, repo rebound", (A, A, None), (A, B, None), false),
        ("both, repo unbound", (A, A, None), (A, None, None), false),
        (
            "both apart, configured removed",
            (A, B, None),
            (None, B, None),
            false,
        ),
        (
            "mission folder, configured moved",
            (A, None, B),
            (B, None, B),
            true,
        ),
        (
            "mission folder, configured removed",
            (A, None, B),
            (None, None, B),
            true,
        ),
        (
            "mission folder, repo rebound",
            (None, A, B),
            (None, B, B),
            false,
        ),
        ("mission folder changed", (A, None, B), (A, None, A), false),
        (
            "mission folder removed",
            (A, None, B),
            (A, None, None),
            false,
        ),
        ("mission folder added", (A, None, None), (A, None, B), false),
    ];
    for (name, before, after, stays_open) in cases {
        let before = world.start(setup(before.0, before.1, before.2));
        let root = world.launch(&before).expect(name);
        let binding = attached(&root, &before);
        assert!(is_open(&binding, &before), "{name}: unchanged");

        let after = world.start(setup(after.0, after.1, after.2));
        assert_eq!(is_open(&binding, &after), stays_open, "{name}");
        if stays_open {
            assert_eq!(world.launch(&after), Some(root), "{name}: launch");
        }
    }
}

#[test]
fn an_unknown_configuration_closes_every_project() {
    let world = World::new();
    for (configured, bound) in [(A, None), (None, A), (A, A)] {
        let host = world.start(setup(configured, bound, None));
        let binding = attached(&world.launch(&host).expect("launch"), &host);
        assert!(is_open(&binding, &host));
        host.sql.execute("DELETE FROM meta", []).expect("delete");
        assert!(!is_open(&binding, &host));
    }
}

#[test]
fn a_configured_folder_that_is_briefly_gone_at_start_opens_again_without_a_restart() {
    let world = World::new();
    let host = world.start(setup(A, None, None));
    let binding = attached(&world.launch(&host).expect("launch"), &host);
    std::fs::remove_dir(&world.folders[0]).expect("unmount");
    record_workspace_roots(&host.sql, Some(&host.resolver)).expect("start");
    assert_eq!(world.launch(&host), None);
    std::fs::create_dir(&world.folders[0]).expect("mount");
    assert!(is_open(&binding, &host));
    assert!(world.launch(&host).is_some());
}
