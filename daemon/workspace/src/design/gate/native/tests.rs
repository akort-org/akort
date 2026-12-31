// SPDX-License-Identifier: AGPL-3.0-only
use std::path::Path;

use super::super::roots::record_workspace_roots;
use super::*;
use crate::harness::workspace::{WorkspaceResolver, resolve_mission_or_project_workspace};
use crate::state::{AgentCheckout, AgentMeta, CheckoutState};
use crate::test_support::TempDir;

const PROJECT: &str = "p1";
const MISSION: &str = "m1";
const OTHER_MISSION: &str = "m2";
const OTHER_AGENT: &str = "a2";
const WORKSPACE: &str = "ws";

const A: Option<usize> = Some(0);
const B: Option<usize> = Some(1);

/// Which of the folders A and B each source of a working folder names.
#[derive(Debug, Clone, Copy)]
struct Setup {
    configured: Option<usize>,
    bound: Option<usize>,
    targets: &'static [usize],
    tracked: &'static [usize],
    /// The targets of [`OTHER_MISSION`], if one of its agents owns the node.
    other_mission: Option<&'static [usize]>,
}

/// Tracks both folders.
fn setup(configured: Option<usize>, bound: Option<usize>, targets: &'static [usize]) -> Setup {
    Setup {
        configured,
        bound,
        targets,
        tracked: &[0, 1],
        other_mission: None,
    }
}

impl Setup {
    fn tracking(self, tracked: &'static [usize]) -> Self {
        Self { tracked, ..self }
    }

    fn owned_from(self, targets: &'static [usize]) -> Self {
        Self {
            other_mission: Some(targets),
            ..self
        }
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
    runner: Runner<'static>,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new("gate-launch-folder");
        let base = std::fs::canonicalize(&dir.0).expect("canonical temp dir");
        let base = akort_daemon_kernel::fsutil::strip_windows_verbatim(&base);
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
             CREATE TABLE project_settings (project_id TEXT PRIMARY KEY, icon_kind, icon_value, icon_color, favicon_path, archived, memory_max_mib INTEGER NOT NULL DEFAULT 0, memory_high_mib INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE project_tracked_folders (project_id TEXT, ordinal INTEGER, folder_path TEXT, folder_name TEXT);",
        )
        .expect("tables");
        record_workspace_roots(&sql, Some(&resolver)).expect("record");
        for &folder in setup.tracked {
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
        let mut runner = Runner::Mission(MISSION);
        let mut missions = vec![(MISSION, setup.targets)];
        if let Some(targets) = setup.other_mission {
            missions.push((OTHER_MISSION, targets));
            let agent = AgentMeta {
                mission_id: OTHER_MISSION.into(),
                ..Default::default()
            };
            state.internal.agents.insert(OTHER_AGENT.into(), agent);
            runner = Runner::Agent(OTHER_AGENT);
        }
        for (id, targets) in missions {
            let targets = targets.iter().map(|&folder| self.text(folder).to_owned());
            let mission = v1::Mission {
                project_id: PROJECT.into(),
                target_folders: targets.collect(),
                ..Default::default()
            };
            state.tables.missions.insert(id.into(), mission);
        }
        Host {
            state,
            sql,
            resolver,
            runner,
        }
    }

    fn launch(&self, host: &Host) -> Option<PathBuf> {
        let mission_id = match host.runner {
            Runner::Agent(id) => host.state.internal.agents[id].mission_id.as_str(),
            Runner::Mission(id) => id,
        };
        resolve_mission_or_project_workspace(
            &host.state,
            Some(&host.sql),
            Some(&host.resolver),
            Some(&self.state_dir),
            PROJECT,
            Some(mission_id),
        )
        .ok()
        .map(|resolved| akort_daemon_kernel::fsutil::strip_windows_verbatim(&resolved.cwd))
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
    let folders =
        FolderView::for_runner(&host.state, &host.sql, MISSION, host.runner).expect("ledger");
    binding.is_current(&folders, host.runner.mission_and_project(&host.state))
}

#[test]
fn a_design_stays_open_only_while_launch_uses_its_folder_and_the_repo_binding_is_the_same() {
    let world = World::new();
    let cases = [
        (
            "repo only, rebound",
            setup(None, A, &[]),
            setup(None, B, &[]),
            false,
        ),
        (
            "repo only, unbound",
            setup(None, A, &[]),
            setup(None, None, &[]),
            false,
        ),
        (
            "repo only, now configured alike",
            setup(None, A, &[]),
            setup(A, A, &[]),
            true,
        ),
        (
            "repo only, now configured elsewhere",
            setup(None, A, &[]),
            setup(B, A, &[]),
            false,
        ),
        (
            "configured only, moved",
            setup(A, None, &[]),
            setup(B, None, &[]),
            false,
        ),
        (
            "configured only, removed",
            setup(A, None, &[]),
            setup(None, None, &[]),
            false,
        ),
        (
            "configured only, bound later",
            setup(A, None, &[]),
            setup(A, A, &[]),
            false,
        ),
        (
            "both, configured moved",
            setup(A, A, &[]),
            setup(B, A, &[]),
            false,
        ),
        (
            "both, configured removed",
            setup(A, A, &[]),
            setup(None, A, &[]),
            true,
        ),
        (
            "both, repo rebound",
            setup(A, A, &[]),
            setup(A, B, &[]),
            false,
        ),
        (
            "both, repo unbound",
            setup(A, A, &[]),
            setup(A, None, &[]),
            false,
        ),
        (
            "both apart, configured removed",
            setup(A, B, &[]),
            setup(None, B, &[]),
            false,
        ),
        (
            "mission folder, configured moved",
            setup(A, None, &[1]),
            setup(B, None, &[1]),
            true,
        ),
        (
            "mission folder, configured removed",
            setup(A, None, &[1]),
            setup(None, None, &[1]),
            true,
        ),
        (
            "mission folder, repo rebound",
            setup(None, A, &[1]),
            setup(None, B, &[1]),
            false,
        ),
        (
            "mission folder changed",
            setup(A, None, &[1]),
            setup(A, None, &[0]),
            false,
        ),
        (
            "mission folder removed",
            setup(A, None, &[1]),
            setup(A, None, &[]),
            false,
        ),
        (
            "mission folder added",
            setup(A, None, &[]),
            setup(A, None, &[1]),
            false,
        ),
        (
            "first of two targets untracked",
            setup(None, None, &[0, 1]),
            setup(None, None, &[0, 1]).tracking(&[1]),
            false,
        ),
        (
            "second of two targets untracked",
            setup(None, None, &[0, 1]),
            setup(None, None, &[0, 1]).tracking(&[0]),
            false,
        ),
        (
            "untracked target still configured",
            setup(A, None, &[0, 1]),
            setup(A, None, &[0, 1]).tracking(&[1]),
            true,
        ),
        (
            "untracked target configured elsewhere",
            setup(A, None, &[0, 1]),
            setup(B, None, &[0, 1]).tracking(&[1]),
            false,
        ),
        (
            "owner of another mission in the same folder",
            setup(A, None, &[]),
            setup(A, None, &[]).owned_from(&[]),
            true,
        ),
        (
            "owner of another mission in another folder",
            setup(A, None, &[]),
            setup(A, None, &[]).owned_from(&[1]),
            false,
        ),
        (
            "owner of another mission in the captured folder",
            setup(A, None, &[1]),
            setup(A, None, &[0]).owned_from(&[1]),
            true,
        ),
        (
            "untracked target still bound",
            setup(None, A, &[0, 1]),
            setup(None, A, &[0, 1]).tracking(&[1]),
            true,
        ),
    ];
    for (name, before, after, stays_open) in cases {
        let before = world.start(before);
        let root = world.launch(&before).expect(name);
        let binding = attached(&root, &before);
        assert!(is_open(&binding, &before), "{name}: unchanged");

        let after = world.start(after);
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
        let host = world.start(setup(configured, bound, &[]));
        let binding = attached(&world.launch(&host).expect("launch"), &host);
        assert!(is_open(&binding, &host));
        host.sql.execute("DELETE FROM meta", []).expect("delete");
        assert!(!is_open(&binding, &host));
    }
}

#[test]
fn a_configured_folder_that_is_briefly_gone_at_start_opens_again_without_a_restart() {
    let world = World::new();
    let host = world.start(setup(A, None, &[]));
    let binding = attached(&world.launch(&host).expect("launch"), &host);
    std::fs::remove_dir(&world.folders[0]).expect("unmount");
    record_workspace_roots(&host.sql, Some(&host.resolver)).expect("start");
    assert_eq!(world.launch(&host), None);
    std::fs::create_dir(&world.folders[0]).expect("mount");
    assert!(is_open(&binding, &host));
    assert!(world.launch(&host).is_some());
}

#[test]
fn a_ledger_that_cannot_be_read_is_an_error_and_not_a_closed_gate() {
    let world = World::new();
    let host = world.start(setup(None, None, &[0]));
    let binding = attached(&world.launch(&host).expect("launch"), &host);
    assert!(is_open(&binding, &host));
    host.sql
        .execute_batch("DROP TABLE project_tracked_folders")
        .expect("drop");
    let folders = FolderView::for_runner(&host.state, &host.sql, MISSION, host.runner);
    assert!(folders.is_err(), "{folders:?}");
    assert_eq!(world.launch(&host), None);
}

#[test]
fn only_a_complete_binding_of_the_current_format_is_read() {
    let sql = rusqlite::Connection::open_in_memory().expect("open");
    sql.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .expect("meta table");
    let binding = NativeBindingMeta {
        project_id: PROJECT.into(),
        root: PathBuf::from("/work"),
        repo_root: None,
        witness: SourceWitness::default(),
    };
    let current = serde_json::to_value(&binding).expect("encode");
    assert_eq!(current.get("repo_root"), Some(&serde_json::Value::Null));
    let mut without_repo = current.clone();
    without_repo
        .as_object_mut()
        .expect("object")
        .remove("repo_root");
    let mut previous = current.clone();
    previous["workspace_id"] = WORKSPACE.into();
    previous["from_repo_binding"] = false.into();
    for (stored, expected) in [
        (current, Some(binding)),
        (without_repo, None),
        (previous, None),
    ] {
        sql.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![native_root_key(MISSION, "n1", 1), stored.to_string()],
        )
        .expect("store");
        let read = read_native_binding(&sql, MISSION, "n1", 1).expect("query");
        assert_eq!(read, expected, "{stored}");
    }
}

#[test]
fn an_owner_without_a_mission_closes_the_gate() {
    let world = World::new();
    let mut host = world.start(setup(A, None, &[]));
    let binding = attached(&world.launch(&host).expect("launch"), &host);
    assert!(is_open(&binding, &host));
    host.runner = Runner::Agent("nobody");
    assert!(!is_open(&binding, &host));
}

#[test]
fn is_current_accepts_a_ready_worktree_of_the_nodes_mission_only() {
    let world = World::new();
    let mut host = world.start(setup(A, None, &[]).owned_from(&[]));
    let own_tree = world.folders[0].parent().expect("parent").join("wt-own");
    let other_tree = world.folders[0].parent().expect("parent").join("wt-other");
    std::fs::create_dir(&own_tree).expect("own tree");
    std::fs::create_dir(&other_tree).expect("other tree");

    let ready_checkout = |cwd: &Path| AgentCheckout {
        state: CheckoutState::Ready,
        generation: 1,
        path: cwd.to_str().expect("utf-8").to_owned(),
        cwd: cwd.to_str().expect("utf-8").to_owned(),
        ..Default::default()
    };
    host.state.internal.agents.insert(
        "agent-m1".into(),
        AgentMeta {
            mission_id: MISSION.into(),
            checkout: Some(ready_checkout(&own_tree)),
            ..Default::default()
        },
    );
    host.state
        .internal
        .agents
        .get_mut(OTHER_AGENT)
        .expect("other agent")
        .checkout = Some(ready_checkout(&other_tree));

    let own_binding = attached(&own_tree, &host);
    let other_binding = attached(&other_tree, &host);
    assert!(
        is_open(&own_binding, &host),
        "ready worktree of node's mission"
    );
    assert!(
        !is_open(&other_binding, &host),
        "worktree of another mission is refused"
    );

    host.runner = Runner::Agent("nobody");
    assert!(
        !is_open(&own_binding, &host),
        "runner without mission stays closed"
    );
    host.runner = Runner::Mission(MISSION);

    for non_ready in [
        CheckoutState::Provisioning,
        CheckoutState::Removing,
        CheckoutState::Removed,
        CheckoutState::Failed,
    ] {
        host.state
            .internal
            .agents
            .get_mut("agent-m1")
            .expect("agent-m1")
            .checkout
            .as_mut()
            .expect("checkout")
            .state = non_ready;
        assert!(
            !is_open(&own_binding, &host),
            "non-ready worktree {non_ready:?} is refused"
        );
    }

    host.state
        .internal
        .agents
        .get_mut("agent-m1")
        .expect("agent-m1")
        .checkout
        .as_mut()
        .expect("checkout")
        .state = CheckoutState::Ready;
    assert!(is_open(&own_binding, &host));
    host.sql
        .execute("DELETE FROM meta", [])
        .expect("clear configured");
    assert!(
        !is_open(&own_binding, &host),
        "unknown configured folders closes worktree bindings too"
    );
}
