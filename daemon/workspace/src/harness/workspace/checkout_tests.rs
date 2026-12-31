use akort_daemon_kernel::state::{AgentCheckout, AgentMeta, CheckoutState};
use akort_provider_types::launch_env::{checkout_fence, checkout_rw_dirs};

use super::*;
use crate::harness::session_store::test_support::TempDir;

struct Fixture {
    _dir: TempDir,
    base: PathBuf,
    state_dir: PathBuf,
    repo: PathBuf,
    worktree: PathBuf,
    resolver: WorkspaceResolver,
    state: DaemonState,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = TempDir::new(name);
        let base = std::fs::canonicalize(&dir.0).unwrap();
        let state_dir = base.join("state");
        let repo = base.join("parent").join("repo");
        let worktree = base.join("wt-owner");
        for path in [&state_dir, &repo, &repo.join(".git"), &worktree] {
            std::fs::create_dir_all(path).unwrap();
        }
        let resolver = WorkspaceResolver::new([("ws-1".to_owned(), repo.clone())])
            .unwrap()
            .with_state_dir(&state_dir);
        let mut state = DaemonState::default();
        state.tables.projects.insert(
            "p1".into(),
            v1::Project {
                workspace_ref: Some(v1::Ref {
                    kind: crate::projects::WORKSPACE_REF_KIND.into(),
                    id: "ws-1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        state.tables.missions.insert(
            "m1".into(),
            v1::Mission {
                project_id: "p1".into(),
                ..Default::default()
            },
        );
        Self {
            _dir: dir,
            base,
            state_dir,
            repo,
            worktree,
            resolver,
            state,
        }
    }

    fn add_agent(&mut self, agent_id: &str, checkout: Option<AgentCheckout>, from: Option<&str>) {
        self.state.internal.agents.insert(
            agent_id.into(),
            AgentMeta {
                mission_id: "m1".into(),
                checkout,
                checkout_from: from.map(str::to_owned),
                ..Default::default()
            },
        );
    }

    fn ready_checkout(&self, path: &Path, cwd: &Path, generation: u64) -> AgentCheckout {
        AgentCheckout {
            state: CheckoutState::Ready,
            generation,
            path: path.to_str().unwrap().into(),
            cwd: cwd.to_str().unwrap().into(),
            bound_root: self.repo.to_str().unwrap().into(),
            branch: "akort/m1/owner".into(),
            ..Default::default()
        }
    }

    fn set_pin(&mut self, agent_id: &str, model_key: &str, effort_key: Option<&str>) {
        self.state.tables.pins.insert(
            agent_id.into(),
            v1::Pin {
                agent_id: agent_id.into(),
                route: Some(v1::RouteTarget {
                    model_key: model_key.into(),
                    effort_key: effort_key.map(str::to_owned),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    }

    fn session_key(agent_id: &str) -> SessionKey {
        SessionKey {
            agent_id: agent_id.into(),
            harness_key: "h".into(),
            provider_key: "p".into(),
            account_key: "a".into(),
        }
    }
}

#[test]
fn no_checkout_gives_none_and_unchanged_launch_spec() {
    let mut fx = Fixture::new("checkout-none");
    fx.add_agent("a1", None, None);

    assert_eq!(agent_checkout_fence(&fx.state, "a1"), Ok(None));
    assert_eq!(agent_checkout_dir(&fx.state, "a1"), Ok(None));
    assert!(mission_checkout_roots(&fx.state, "m1").is_empty());

    let resolved = fx.resolver.resolve_agent(&fx.state, "a1").unwrap();
    assert_eq!(resolved, fx.repo);

    let spec = fx
        .resolver
        .launch_spec(&fx.state, &Fixture::session_key("a1"))
        .unwrap();
    assert_eq!(spec.cwd, fx.repo);
    assert!(!spec.env.contains_key(ENV_CHECKOUT_RW_DIRS));
    assert!(!spec.env.contains_key(ENV_CHECKOUT_FENCE));
    assert_eq!(checkout_rw_dirs(&spec.env), Ok(Vec::new()));
    assert_eq!(checkout_fence(&spec.env), None);
}

#[test]
fn ready_own_and_shared_checkouts_give_owners_cwd_and_fence() {
    let mut fx = Fixture::new("checkout-ready");
    let checkout = fx.ready_checkout(&fx.worktree, &fx.worktree, 7);
    fx.add_agent("owner", Some(checkout), None);
    fx.add_agent("sharer", None, Some("owner"));
    fx.state.internal.agents.insert(
        "other-mission-owner".into(),
        AgentMeta {
            mission_id: "m2".into(),
            checkout: Some(fx.ready_checkout(&fx.worktree, &fx.worktree, 1)),
            ..Default::default()
        },
    );

    let expected_fence = CheckoutFence {
        owner_agent_id: "owner".into(),
        generation: 7,
        cwd: fx.worktree.clone(),
    };
    for agent_id in ["owner", "sharer"] {
        assert_eq!(
            agent_checkout_fence(&fx.state, agent_id),
            Ok(Some(expected_fence.clone()))
        );
        assert_eq!(
            agent_checkout_dir(&fx.state, agent_id),
            Ok(Some(fx.worktree.clone()))
        );
        assert_eq!(
            fx.resolver.resolve_agent(&fx.state, agent_id),
            Ok(fx.worktree.clone())
        );
        let spec = fx
            .resolver
            .launch_spec(&fx.state, &Fixture::session_key(agent_id))
            .unwrap();
        assert_eq!(spec.cwd, fx.worktree);
        assert_eq!(checkout_rw_dirs(&spec.env), Ok(vec![fx.repo.join(".git")]));
        assert_eq!(checkout_fence(&spec.env), Some("owner:7".into()));
    }
    assert_eq!(
        mission_checkout_roots(&fx.state, "m1"),
        vec![expected_fence]
    );
}

#[test]
fn project_in_subfolder_adds_worktree_root_to_mounts() {
    let mut fx = Fixture::new("checkout-subfolder");
    let sub_cwd = fx.worktree.join("packages/app");
    std::fs::create_dir_all(&sub_cwd).unwrap();
    let checkout = fx.ready_checkout(&fx.worktree, &sub_cwd, 3);
    fx.add_agent("owner", Some(checkout), None);

    assert_eq!(
        agent_checkout_dir(&fx.state, "owner"),
        Ok(Some(sub_cwd.clone()))
    );
    let spec = fx
        .resolver
        .launch_spec(&fx.state, &Fixture::session_key("owner"))
        .unwrap();
    assert_eq!(spec.cwd, sub_cwd);
    assert_eq!(
        checkout_rw_dirs(&spec.env),
        Ok(vec![fx.repo.join(".git"), fx.worktree.clone()])
    );
    assert_eq!(checkout_fence(&spec.env), Some("owner:3".into()));
}

#[test]
fn non_ready_states_and_missing_owner_error_and_never_return_mission_folder() {
    let mut fx = Fixture::new("checkout-non-ready");
    let states = [
        ("prov", CheckoutState::Provisioning),
        ("rem", CheckoutState::Removing),
        ("gone", CheckoutState::Removed),
        ("fail", CheckoutState::Failed),
    ];
    for (id, state) in states {
        let mut checkout = fx.ready_checkout(&fx.worktree, &fx.worktree, 2);
        checkout.state = state;
        checkout.error = Some("git exploded".into());
        fx.add_agent(id, Some(checkout), None);
        let sharer = format!("{id}-sharer");
        fx.add_agent(&sharer, None, Some(id));
    }
    fx.add_agent("orphan-sharer", None, Some("does-not-exist"));
    fx.add_agent("plain-owner", None, None);
    fx.add_agent("checkoutless-sharer", None, Some("plain-owner"));

    assert!(mission_checkout_roots(&fx.state, "m1").is_empty());

    let ids = [
        "prov",
        "prov-sharer",
        "rem",
        "rem-sharer",
        "gone",
        "gone-sharer",
        "fail",
        "fail-sharer",
        "orphan-sharer",
        "checkoutless-sharer",
    ];
    for agent_id in ids {
        assert!(
            matches!(
                agent_checkout_fence(&fx.state, agent_id),
                Err(WorkspaceError::Invalid { .. })
            ),
            "fence {agent_id}"
        );
        assert!(
            matches!(
                agent_checkout_dir(&fx.state, agent_id),
                Err(WorkspaceError::Invalid { .. })
            ),
            "dir {agent_id}"
        );
        assert!(
            matches!(
                fx.resolver.resolve_agent(&fx.state, agent_id),
                Err(WorkspaceError::Invalid { .. })
            ),
            "resolve_agent {agent_id}"
        );
        assert!(
            matches!(
                fx.resolver
                    .launch_spec(&fx.state, &Fixture::session_key(agent_id)),
                Err(WorkspaceError::Invalid { .. })
            ),
            "launch_spec {agent_id}"
        );
    }
}

#[test]
fn deleted_folder_and_git_file_bound_root_error_without_fallback() {
    let mut fx = Fixture::new("checkout-disk-errors");
    let checkout = fx.ready_checkout(&fx.worktree, &fx.worktree, 4);
    fx.add_agent("owner", Some(checkout), None);

    std::fs::remove_dir_all(&fx.worktree).unwrap();
    assert!(matches!(
        fx.resolver.resolve_agent(&fx.state, "owner"),
        Err(WorkspaceError::Invalid { .. })
    ));
    assert!(matches!(
        fx.resolver
            .launch_spec(&fx.state, &Fixture::session_key("owner")),
        Err(WorkspaceError::Invalid { .. })
    ));

    std::fs::create_dir_all(&fx.worktree).unwrap();
    let git_path = fx.repo.join(".git");
    std::fs::remove_dir_all(&git_path).unwrap();
    std::fs::write(&git_path, b"gitdir: /somewhere/else\n").unwrap();
    assert!(matches!(
        fx.resolver.resolve_agent(&fx.state, "owner"),
        Err(WorkspaceError::Invalid { .. })
    ));
    assert!(matches!(
        fx.resolver
            .launch_spec(&fx.state, &Fixture::session_key("owner")),
        Err(WorkspaceError::Invalid { .. })
    ));
}

#[test]
fn project_checkout_is_stripped_from_target_and_tracked_folders() {
    let mut fx = Fixture::new("checkout-strip-folders");
    let repo_sub = fx.repo.join("sub");
    let outside_target = fx.base.join("other-target");
    let outside_tracked = fx.base.join("other-tracked");
    for path in [&repo_sub, &outside_target, &outside_tracked] {
        std::fs::create_dir_all(path).unwrap();
    }
    let db_path = fx.state_dir.join(crate::storage::DATABASE_FILE);
    let sql = rusqlite::Connection::open(&db_path).unwrap();
    sql.execute_batch(
        "CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL);
         CREATE TABLE project_settings (project_id TEXT, icon_kind, icon_value, icon_color, favicon_path, archived, memory_max_mib INTEGER NOT NULL DEFAULT 0, memory_high_mib INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE project_tracked_folders (project_id TEXT, ordinal INTEGER, folder_path TEXT, folder_name TEXT);",
    )
    .unwrap();
    let repo_str = fx.repo.to_str().unwrap().to_owned();
    let sub_str = repo_sub.to_str().unwrap().to_owned();
    let parent_str = fx.repo.parent().unwrap().to_str().unwrap().to_owned();
    let outside_target_str = outside_target.to_str().unwrap().to_owned();
    let outside_tracked_str = outside_tracked.to_str().unwrap().to_owned();
    for (ordinal, folder) in [
        &repo_str,
        &sub_str,
        &parent_str,
        &outside_target_str,
        &outside_tracked_str,
    ]
    .into_iter()
    .enumerate()
    {
        sql.execute(
            "INSERT INTO project_tracked_folders VALUES ('p1', ?1, ?2, '')",
            rusqlite::params![ordinal as i64, folder],
        )
        .unwrap();
    }
    fx.state
        .tables
        .missions
        .get_mut("m1")
        .unwrap()
        .target_folders = vec![
        repo_str.clone(),
        sub_str.clone(),
        parent_str.clone(),
        outside_target_str.clone(),
    ];
    let checkout = fx.ready_checkout(&fx.worktree, &fx.worktree, 5);
    fx.add_agent("owner", Some(checkout), None);

    let spec = fx
        .resolver
        .launch_spec(&fx.state, &Fixture::session_key("owner"))
        .unwrap();
    assert_eq!(spec.cwd, fx.worktree);
    let targets: Vec<String> =
        serde_json::from_str(spec.env.get(ENV_TARGET_FOLDERS).unwrap()).unwrap();
    assert_eq!(targets, vec![outside_target_str.clone()]);
    let tracked: Vec<String> =
        serde_json::from_str(spec.env.get(ENV_TRACKED_FOLDERS).unwrap()).unwrap();
    assert_eq!(tracked, vec![outside_target_str, outside_tracked_str]);

    fx.state
        .tables
        .missions
        .get_mut("m1")
        .unwrap()
        .target_folders = vec![repo_str];
    let only_repo_spec = fx
        .resolver
        .launch_spec(&fx.state, &Fixture::session_key("owner"))
        .unwrap();
    assert!(!only_repo_spec.env.contains_key(ENV_TARGET_FOLDERS));
}

#[test]
fn effort_is_copied_when_non_blank_and_omitted_when_blank() {
    let mut fx = Fixture::new("checkout-effort");
    fx.add_agent("a1", None, None);

    fx.set_pin("a1", "model-x", Some("high"));
    let spec = fx
        .resolver
        .launch_spec(&fx.state, &Fixture::session_key("a1"))
        .unwrap();
    assert_eq!(spec.effort.as_deref(), Some("high"));

    for blank in [None, Some(""), Some("   ")] {
        fx.set_pin("a1", "model-x", blank);
        let spec = fx
            .resolver
            .launch_spec(&fx.state, &Fixture::session_key("a1"))
            .unwrap();
        assert_eq!(spec.effort, None, "effort_key={blank:?}");
    }
}
