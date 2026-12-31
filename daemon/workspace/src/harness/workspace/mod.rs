//! Maps a `workspace_ref` id to the directory a runtime may use as its cwd; unknown ids fail closed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_proto::v1;
pub use akort_provider_types::launch_env::{
    ENV_CHECKOUT_FENCE, ENV_CHECKOUT_RW_DIRS, ENV_FOLDERS_MANIFEST, ENV_TARGET_FOLDERS,
    ENV_TRACKED_FOLDERS, MAX_LAUNCH_FOLDERS_ENV_BYTES, launch_folder_env,
};

use super::pool::{LaunchSpec, SessionKey};
use crate::authz::CanonicalRole;
pub use crate::containment::LAUNCH_CONTEXT_DIR;
use crate::state::DaemonState;

mod checkout;
mod selection;

pub use self::checkout::{
    CheckoutFence, agent_checkout_dir, agent_checkout_fence, mission_checkout_roots,
};

pub use self::selection::{ConfiguredFolders, launch_folder};
use self::selection::{SelectedFolder, ineligible_target, select_folder};
pub(crate) use self::selection::{target_candidates, target_workspace_id};

pub const DIR_BINDING_KIND: &str = "dir_binding";
/// A project imported from another app whose folder could not be bound.
pub const IMPORTED_WORKSPACE_KIND: &str = "imported_workspace";
pub const MAX_LAUNCH_FOLDERS_MANIFEST_BYTES: usize = 512 * 1024;

#[derive(serde::Serialize)]
struct LaunchFoldersManifest<'a> {
    target_folders: &'a [String],
    tracked_folders: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceOrigin {
    MissionTarget,
    Configured(String),
    LegacyBinding,
    TrackedDefault,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWorkspace {
    pub cwd: PathBuf,
    pub origin: WorkspaceOrigin,
    pub target_folders: Vec<String>,
    pub tracked_folders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkspaceError {
    #[error("unknown workspace {0:?}")]
    Unknown(String),
    #[error(
        "cannot run agents in {0:?} because it contains Akort's state folder; open a subfolder or repository instead"
    )]
    ContainsStateDir(String),
    #[error("project workspace {0:?} is read-only: it is not bound to a folder")]
    NotBound(String),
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

    /// The configured folders as they were at start, not checked again.
    pub fn configured(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.dirs
            .iter()
            .map(|(id, dir)| (id.as_str(), dir.as_path()))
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
        self.resolve_agent_folders(state, agent_id)
            .map(|resolved| resolved.cwd)
    }

    fn resolve_agent_folders(
        &self,
        state: &DaemonState,
        agent_id: &str,
    ) -> Result<ResolvedWorkspace, WorkspaceError> {
        self.resolve_agent_folders_with_checkout(state, agent_id)
            .map(|(resolved, _)| resolved)
    }

    fn resolve_agent_folders_with_checkout(
        &self,
        state: &DaemonState,
        agent_id: &str,
    ) -> Result<(ResolvedWorkspace, Option<checkout::VerifiedCheckout>), WorkspaceError> {
        let verified = checkout::resolve_verified_checkout(state, agent_id)?;
        let Some((mission_id, project_id)) = agent_mission_project(state, agent_id) else {
            return Err(WorkspaceError::NoWorkspace(agent_id.to_owned()));
        };
        let mut resolved = resolve_mission_or_project_workspace(
            state,
            None,
            Some(self),
            self.state_dir.as_deref(),
            project_id,
            Some(mission_id),
        )
        .map_err(|err| match err {
            WorkspaceError::NoWorkspace(_) => WorkspaceError::NoWorkspace(agent_id.to_owned()),
            other => other,
        })?;
        if let Some(checkout) = verified.as_ref() {
            resolved.cwd = checkout.cwd.clone();
            checkout::strip_bound_root_folders(&mut resolved, &checkout.bound_root);
        }
        Ok((resolved, verified))
    }
}

enum LedgerRef<'a> {
    Borrowed(&'a rusqlite::Connection),
    Owned(rusqlite::Connection),
}

impl LedgerRef<'_> {
    fn conn(&self) -> &rusqlite::Connection {
        match self {
            Self::Borrowed(conn) => conn,
            Self::Owned(conn) => conn,
        }
    }
}

fn open_ledger_ro<'a>(
    sql: Option<&'a rusqlite::Connection>,
    state_dir: &Path,
    id: &str,
    path: &Path,
    label: &str,
) -> Result<LedgerRef<'a>, WorkspaceError> {
    if let Some(conn) = sql {
        return Ok(LedgerRef::Borrowed(conn));
    }
    rusqlite::Connection::open_with_flags(
        state_dir.join(crate::storage::DATABASE_FILE),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map(LedgerRef::Owned)
    .map_err(|error| invalid(id, path, &format!("{label} unreadable: {error}")))
}

fn collect_tracked_folders(
    persisted_tracked: &[v1::TrackedFolder],
    state_dir: &Path,
) -> Vec<String> {
    let mut resolved = Vec::with_capacity(persisted_tracked.len());
    for folder in persisted_tracked {
        let norm = akort_proto::normalize_folder_path(&folder.path);
        if let Ok(canonical) = verify_contained_dir(&norm, state_dir, "tracked folder")
            && let Some(path_str) = canonical.to_str()
        {
            resolved.push(path_str.to_owned());
        }
    }
    resolved
}

impl ResolvedWorkspace {
    fn simple(cwd: PathBuf, origin: WorkspaceOrigin) -> Self {
        Self {
            cwd,
            origin,
            target_folders: Vec::new(),
            tracked_folders: Vec::new(),
        }
    }
}

/// Canonical workspace resolution shared by harness launch, design preview, and external MCP pools.
pub fn resolve_mission_or_project_workspace(
    state: &DaemonState,
    sql: Option<&rusqlite::Connection>,
    workspaces: Option<&WorkspaceResolver>,
    state_dir: Option<&Path>,
    project_id: &str,
    mission_id: Option<&str>,
) -> Result<ResolvedWorkspace, WorkspaceError> {
    let state_dir = state_dir.filter(|p| !p.as_os_str().is_empty()).or_else(|| {
        workspaces
            .and_then(|w| w.state_dir.as_deref())
            .filter(|p| !p.as_os_str().is_empty())
    });
    let selected = select_folder(
        state,
        sql,
        |id| {
            let dir = workspaces.and_then(|resolver| resolver.dirs.get(id))?;
            Some(Some(dir.clone()))
        },
        state_dir,
        project_id,
        mission_id,
    )?;
    let legacy = |cwd| ResolvedWorkspace::simple(cwd, WorkspaceOrigin::LegacyBinding);
    match selected {
        SelectedFolder::MissionTargets {
            folders,
            tracked,
            through_workspace,
        } => {
            if let Some((folder, id)) = through_workspace
                && workspaces.is_none_or(|resolver| resolver.resolve(id).is_err())
            {
                return Err(ineligible_target(folder));
            }
            resolve_multirepo_folders(project_id, folders, &tracked, state_dir)
        }
        SelectedFolder::Configured(id, _) => {
            let resolver = workspaces.ok_or_else(|| WorkspaceError::Unknown(id.to_owned()))?;
            Ok(ResolvedWorkspace::simple(
                resolver.resolve(id)?,
                WorkspaceOrigin::Configured(id.to_owned()),
            ))
        }
        SelectedFolder::RepoBinding(root) => {
            resolve_stored_binding(project_id, root, state_dir, true).map(legacy)
        }
        SelectedFolder::DirBinding(root) => {
            resolve_stored_binding(project_id, root, state_dir, false).map(legacy)
        }
        SelectedFolder::BoundRoot(root) => {
            verify_bound_root(project_id, &root, state_dir).map(legacy)
        }
        SelectedFolder::Unbound(workspace) => Err(unbound_workspace(workspace, state_dir)),
        SelectedFolder::Tracked(folders) => {
            resolve_tracked_default_folder(project_id, &folders, state_dir)
        }
    }
}

fn unbound_workspace(ws: &v1::Ref, state_dir: Option<&Path>) -> WorkspaceError {
    if ws.kind != IMPORTED_WORKSPACE_KIND {
        return WorkspaceError::Unknown(ws.id.clone());
    }
    let state = state_dir.and_then(|dir| std::fs::canonicalize(dir).ok());
    let root = Path::new(&ws.id);
    let root = root.is_absolute().then(|| std::fs::canonicalize(root).ok());
    match (state, root.flatten()) {
        (Some(state), Some(root)) if state.starts_with(&root) => {
            WorkspaceError::ContainsStateDir(ws.id.clone())
        }
        _ => WorkspaceError::NotBound(ws.id.clone()),
    }
}

fn resolve_tracked_default_folder(
    project_id: &str,
    tracked: &[v1::TrackedFolder],
    state_dir: Option<&Path>,
) -> Result<ResolvedWorkspace, WorkspaceError> {
    let (Some(state_dir), Some(first)) = (state_dir, tracked.first()) else {
        return Err(WorkspaceError::NoWorkspace(project_id.to_owned()));
    };
    let norm = akort_proto::normalize_folder_path(&first.path);
    let cwd = verify_contained_dir(&norm, state_dir, "tracked folder")?;
    Ok(ResolvedWorkspace {
        cwd,
        origin: WorkspaceOrigin::TrackedDefault,
        target_folders: Vec::new(),
        tracked_folders: collect_tracked_folders(tracked, state_dir),
    })
}

fn resolve_multirepo_folders(
    project_id: &str,
    target_folders: &[String],
    tracked: &[v1::TrackedFolder],
    state_dir: Option<&Path>,
) -> Result<ResolvedWorkspace, WorkspaceError> {
    let state_dir = state_dir.ok_or_else(|| WorkspaceError::NoWorkspace(project_id.to_owned()))?;
    let mut resolved_targets = Vec::with_capacity(target_folders.len());
    let mut primary_cwd = None;
    for raw in target_folders {
        let norm = akort_proto::normalize_folder_path(raw);
        let canonical = verify_contained_dir(&norm, state_dir, "target folder")?;
        let path_str = canonical
            .to_str()
            .ok_or_else(|| invalid(raw, &canonical, "target folder path is not valid UTF-8"))?
            .to_owned();
        if primary_cwd.is_none() {
            primary_cwd = Some(canonical);
        }
        resolved_targets.push(path_str);
    }

    Ok(ResolvedWorkspace {
        cwd: primary_cwd.expect("target_folders is non-empty"),
        origin: WorkspaceOrigin::MissionTarget,
        target_folders: resolved_targets,
        tracked_folders: collect_tracked_folders(tracked, state_dir),
    })
}

fn resolve_stored_binding(
    project_id: &str,
    root: &str,
    state_dir: Option<&Path>,
    require_git: bool,
) -> Result<PathBuf, WorkspaceError> {
    let path = Path::new(root);
    let state_dir = state_dir.ok_or_else(|| WorkspaceError::NoWorkspace(project_id.to_owned()))?;
    if require_git {
        akort_daemon_kernel::fsutil::contained_repo(path, state_dir).map_err(|reason| {
            invalid(
                root,
                path,
                &format!(
                    "repo binding is not contained: {reason:?}{}",
                    symlink_suffix(path)
                ),
            )
        })
    } else {
        verify_contained_dir(root, state_dir, "dir binding")
    }
}

fn verify_bound_root(
    project_id: &str,
    root: &Path,
    state_dir: Option<&Path>,
) -> Result<PathBuf, WorkspaceError> {
    let state_dir = state_dir.ok_or_else(|| WorkspaceError::NoWorkspace(project_id.to_owned()))?;
    let root = root
        .to_str()
        .ok_or_else(|| invalid(project_id, root, "bound root path is not valid UTF-8"))?;
    verify_contained_dir(root, state_dir, "bound root")
}

fn symlink_suffix(path: &Path) -> &'static str {
    let crosses = path.ancestors().any(|ancestor| {
        std::fs::symlink_metadata(ancestor)
            .ok()
            .is_some_and(|meta| meta.file_type().is_symlink())
    });
    if crosses { " (crosses symlink)" } else { "" }
}

fn verify_contained_dir(
    root: &str,
    state_dir: &Path,
    label: &str,
) -> Result<PathBuf, WorkspaceError> {
    let path = Path::new(root);
    let canonical =
        akort_daemon_kernel::fsutil::contained_path(path, state_dir).map_err(|reason| {
            invalid(
                root,
                path,
                &format!(
                    "{label} is not contained: {reason:?}{}",
                    symlink_suffix(path)
                ),
            )
        })?;
    if !std::fs::symlink_metadata(&canonical).is_ok_and(|meta| meta.is_dir()) {
        return Err(invalid(root, path, &format!("{label} is not a directory")));
    }
    Ok(canonical)
}

fn invalid(id: &str, path: &Path, reason: &str) -> WorkspaceError {
    WorkspaceError::Invalid {
        id: id.to_owned(),
        path: path.to_owned(),
        reason: reason.to_owned(),
    }
}

fn encode_folders_json(
    env_name: &str,
    cwd: &Path,
    folders: &[String],
) -> Result<String, WorkspaceError> {
    serde_json::to_string(folders).map_err(|err| {
        invalid(
            env_name,
            cwd,
            &format!("failed to encode {env_name}: {err}"),
        )
    })
}

fn sanitize_agent_id_for_filename(agent_id: &str) -> String {
    let sanitized: String = agent_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    if sanitized.is_empty() {
        "agent".to_owned()
    } else {
        sanitized
    }
}

fn write_launch_folders_manifest(
    state_dir: Option<&Path>,
    agent_id: &str,
    cwd: &Path,
    target_folders: &[String],
    tracked_folders: &[String],
) -> Result<String, WorkspaceError> {
    let state_dir = state_dir.ok_or_else(|| {
        invalid(
            ENV_FOLDERS_MANIFEST,
            cwd,
            "no daemon state dir to write launch folders manifest",
        )
    })?;
    let bytes = serde_json::to_vec(&LaunchFoldersManifest {
        target_folders,
        tracked_folders,
    })
    .map_err(|err| {
        invalid(
            ENV_FOLDERS_MANIFEST,
            cwd,
            &format!("failed to encode {ENV_FOLDERS_MANIFEST}: {err}"),
        )
    })?;
    if bytes.len() > MAX_LAUNCH_FOLDERS_MANIFEST_BYTES {
        return Err(invalid(
            ENV_FOLDERS_MANIFEST,
            cwd,
            &format!(
                "{ENV_FOLDERS_MANIFEST} exceeds {MAX_LAUNCH_FOLDERS_MANIFEST_BYTES} bytes ({} bytes)",
                bytes.len()
            ),
        ));
    }
    let filename = format!("folders-{}.json", sanitize_agent_id_for_filename(agent_id));
    let manifest_path = state_dir.join(LAUNCH_CONTEXT_DIR).join(filename);
    akort_daemon_kernel::fsutil::atomic_write_secure_file(&manifest_path, &bytes).map_err(
        |err| {
            invalid(
                ENV_FOLDERS_MANIFEST,
                &manifest_path,
                &format!("failed to write launch folders manifest: {err}"),
            )
        },
    )?;
    let manifest_path = std::fs::canonicalize(&manifest_path)
        .map(|p| akort_daemon_kernel::fsutil::strip_windows_verbatim(&p))
        .unwrap_or(manifest_path);
    manifest_path.to_str().map(str::to_owned).ok_or_else(|| {
        invalid(
            ENV_FOLDERS_MANIFEST,
            &manifest_path,
            "manifest path is not valid UTF-8",
        )
    })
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
        let route = state
            .get::<v1::Pin>(&key.agent_id)
            .and_then(|pin| pin.route.as_ref());
        let model = route
            .map(|route| route.model_key.clone())
            .filter(|model| !model.trim().is_empty());
        let effort = route
            .and_then(|route| route.effort_key.as_deref())
            .filter(|effort| !effort.trim().is_empty())
            .map(str::to_owned);
        let (resolved, verified) =
            self.resolve_agent_folders_with_checkout(state, &key.agent_id)?;
        let mut spec = LaunchSpec {
            cwd: resolved.cwd,
            model,
            effort,
            ..LaunchSpec::default()
        };
        if let Some(checkout) = verified.as_ref() {
            checkout::apply_launch_env(&mut spec.env, checkout)?;
        }
        let target_json = (!resolved.target_folders.is_empty())
            .then(|| encode_folders_json(ENV_TARGET_FOLDERS, &spec.cwd, &resolved.target_folders))
            .transpose()?;
        let tracked_json = (!resolved.tracked_folders.is_empty())
            .then(|| encode_folders_json(ENV_TRACKED_FOLDERS, &spec.cwd, &resolved.tracked_folders))
            .transpose()?;
        let target_exceeds = target_json
            .as_ref()
            .is_some_and(|encoded| encoded.len() > MAX_LAUNCH_FOLDERS_ENV_BYTES);
        let tracked_exceeds = tracked_json
            .as_ref()
            .is_some_and(|encoded| encoded.len() > MAX_LAUNCH_FOLDERS_ENV_BYTES);
        if let Some(encoded) = target_json
            && !target_exceeds
        {
            spec.env.insert(ENV_TARGET_FOLDERS.to_owned(), encoded);
        }
        if let Some(encoded) = tracked_json
            && !tracked_exceeds
        {
            spec.env.insert(ENV_TRACKED_FOLDERS.to_owned(), encoded);
        }
        if target_exceeds || tracked_exceeds {
            let manifest_path = write_launch_folders_manifest(
                self.state_dir.as_deref(),
                &key.agent_id,
                &spec.cwd,
                &resolved.target_folders,
                &resolved.tracked_folders,
            )?;
            spec.env
                .insert(ENV_FOLDERS_MANIFEST.to_owned(), manifest_path);
        }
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

/// The mission and project whose folder a session of `agent_id` starts in.
pub(crate) fn agent_mission_project<'s>(
    state: &'s DaemonState,
    agent_id: &str,
) -> Option<(&'s str, &'s str)> {
    let mission_id = state.internal.agents.get(agent_id)?.mission_id.as_str();
    let project_id = state.get::<v1::Mission>(mission_id)?.project_id.as_str();
    Some((mission_id, project_id))
}

fn mission_target_folders<'s>(state: &'s DaemonState, mission_id: &str) -> &'s [String] {
    if let Some(meta) = state.internal.missions.get(mission_id)
        && !meta.target_folders.is_empty()
    {
        return &meta.target_folders;
    }
    state
        .get::<v1::Mission>(mission_id)
        .map(|mission| mission.target_folders.as_slice())
        .unwrap_or(&[])
}

fn agent_workspace<'s>(state: &'s DaemonState, agent_id: &str) -> Option<(&'s str, &'s v1::Ref)> {
    let (_, project_id) = agent_mission_project(state, agent_id)?;
    let workspace = state
        .get::<v1::Project>(project_id)?
        .workspace_ref
        .as_ref()
        .filter(|workspace| !workspace.id.trim().is_empty())?;
    Some((project_id, workspace))
}

#[cfg(test)]
mod checkout_tests;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
