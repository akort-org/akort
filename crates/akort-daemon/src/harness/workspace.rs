//! Maps a `workspace_ref` id to the directory a runtime may use as its cwd; unknown ids fail closed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_proto::v1;

use super::pool::{LaunchSpec, SessionKey};
use crate::authz::CanonicalRole;
use crate::docs::REPO_BINDING_KIND;
use crate::state::DaemonState;

pub const DIR_BINDING_KIND: &str = "dir_binding";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceError {
    #[error("unknown workspace {0:?}")]
    Unknown(String),
    #[error("workspace {id:?} at {path:?} is unusable: {reason}")]
    Invalid {
        id: String,
        path: PathBuf,
        reason: String,
    },
    #[error("agent {0:?} has no workspace in canonical state")]
    NoWorkspace(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceResolver {
    dirs: BTreeMap<String, PathBuf>,
    state_dir: Option<PathBuf>,
}

impl WorkspaceResolver {
    pub fn with_state_dir(mut self, state_dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(state_dir.into());
        self
    }

    /// Canonicalizes every entry and rejects blank or duplicate ids, missing paths and non-directories.
    pub fn new(
        entries: impl IntoIterator<Item = (String, PathBuf)>,
    ) -> Result<Self, WorkspaceError> {
        let mut dirs = BTreeMap::new();
        for (id, path) in entries {
            if id.trim().is_empty() {
                return Err(invalid(&id, &path, "blank workspace id"));
            }
            if dirs.contains_key(&id) {
                return Err(invalid(&id, &path, "duplicate workspace id"));
            }
            let canonical = canonical_dir(&path).map_err(|reason| invalid(&id, &path, &reason))?;
            dirs.insert(id, canonical);
        }
        Ok(Self {
            dirs,
            state_dir: None,
        })
    }

    /// The configured directory, re-verified so a path that moved or stopped being a directory fails closed.
    pub fn resolve(&self, workspace_id: &str) -> Result<PathBuf, WorkspaceError> {
        let dir = self
            .dirs
            .get(workspace_id)
            .ok_or_else(|| WorkspaceError::Unknown(workspace_id.to_owned()))?;
        match canonical_dir(dir) {
            Ok(now) if now == *dir => Ok(now),
            Ok(now) => Err(invalid(
                workspace_id,
                dir,
                &format!("now resolves to {}", now.display()),
            )),
            Err(reason) => Err(invalid(workspace_id, dir, &reason)),
        }
    }

    /// The directory of `agent_id`'s project workspace per [`agent_workspace_id`].
    pub fn resolve_agent(
        &self,
        state: &DaemonState,
        agent_id: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let (project_id, workspace) = agent_workspace(state, agent_id)
            .ok_or_else(|| WorkspaceError::NoWorkspace(agent_id.to_owned()))?;
        if self.dirs.contains_key(&workspace.id) {
            return self.resolve(&workspace.id);
        }
        match workspace.kind.as_str() {
            REPO_BINDING_KIND => self.resolve_repo_binding(project_id, &workspace.id),
            DIR_BINDING_KIND => self.resolve_dir_binding(project_id, &workspace.id),
            _ => self.resolve(&workspace.id),
        }
    }

    fn verify_stored_binding<'a>(
        &'a self,
        project_id: &str,
        root: &'a str,
        label: &str,
    ) -> Result<(&'a Path, &'a Path), WorkspaceError> {
        let path = Path::new(root);
        let state_dir = self.state_dir.as_deref().ok_or_else(|| {
            invalid(
                root,
                path,
                &format!("no daemon state dir to fence a {label} binding"),
            )
        })?;
        let stored = rusqlite::Connection::open_with_flags(
            state_dir.join(crate::storage::DATABASE_FILE),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .and_then(|ledger| crate::docs::bound_root(&ledger, project_id))
        .map_err(|error| invalid(root, path, &format!("{label} binding unreadable: {error}")))?;
        if stored.as_deref() != Some(path) {
            return Err(invalid(
                root,
                path,
                &format!("not the project's stored {label} binding"),
            ));
        }
        Ok((path, state_dir))
    }

    fn resolve_repo_binding(
        &self,
        project_id: &str,
        root: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        let (path, state_dir) = self.verify_stored_binding(project_id, root, "repo")?;
        crate::import::contained_repo(path, state_dir).map_err(|reason| {
            invalid(
                root,
                path,
                &format!("repo binding is not contained: {reason:?}"),
            )
        })
    }

    fn resolve_dir_binding(&self, project_id: &str, root: &str) -> Result<PathBuf, WorkspaceError> {
        let (path, state_dir) = self.verify_stored_binding(project_id, root, "dir")?;
        let canonical = crate::import::contained_path(path, state_dir).map_err(|reason| {
            invalid(
                root,
                path,
                &format!("dir binding is not contained: {reason:?}"),
            )
        })?;
        if !std::fs::symlink_metadata(&canonical).is_ok_and(|meta| meta.is_dir()) {
            return Err(invalid(root, path, "dir binding is not a directory"));
        }
        Ok(canonical)
    }
}

fn invalid(id: &str, path: &Path, reason: &str) -> WorkspaceError {
    WorkspaceError::Invalid {
        id: id.to_owned(),
        path: path.to_owned(),
        reason: reason.to_owned(),
    }
}

fn canonical_dir(path: &Path) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
    if canonical.is_dir() {
        Ok(canonical)
    } else {
        Err("not a directory".into())
    }
}

/// The one rule for how a session of `key` is launched: shared by fresh dispatch launches and hibernation resumes.
pub trait LaunchSpecSource: Send + Sync {
    fn launch_spec(
        &self,
        state: &DaemonState,
        key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError>;
}

/// cwd from the agent's project workspace; model from the live pin's route and role from the agent row when set.
impl LaunchSpecSource for WorkspaceResolver {
    fn launch_spec(
        &self,
        state: &DaemonState,
        key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        let model = state
            .get::<v1::Pin>(&key.agent_id)
            .and_then(|pin| pin.route.as_ref())
            .map(|route| route.model_key.clone())
            .filter(|model| !model.trim().is_empty());
        let mut spec = LaunchSpec {
            cwd: self.resolve_agent(state, &key.agent_id)?,
            model,
            ..LaunchSpec::default()
        };
        if let Some(role) = state
            .get::<v1::Agent>(&key.agent_id)
            .and_then(|agent| CanonicalRole::parse(&agent.role_key))
        {
            spec = spec.with_role(role);
        }
        Ok(spec)
    }
}

/// agent → mission → project → `workspace_ref.id`; `None` when any link is missing or the id is blank.
pub fn agent_workspace_id(state: &DaemonState, agent_id: &str) -> Option<String> {
    agent_workspace(state, agent_id).map(|(_, workspace)| workspace.id.clone())
}

fn agent_workspace<'s>(state: &'s DaemonState, agent_id: &str) -> Option<(&'s str, &'s v1::Ref)> {
    let mission_id = &state.internal.agents.get(agent_id)?.mission_id;
    let project_id = &state.get::<v1::Mission>(mission_id)?.project_id;
    let workspace = state
        .get::<v1::Project>(project_id)?
        .workspace_ref
        .as_ref()
        .filter(|workspace| !workspace.id.trim().is_empty())?;
    Some((project_id, workspace))
}

#[cfg(test)]
mod tests {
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
}
