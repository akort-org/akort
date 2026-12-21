//! Maps a `workspace_ref` id to the directory a runtime may use as its cwd; unknown ids fail closed.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use akort_proto::v1;

use super::pool::{LaunchSpec, SessionKey};
use crate::authz::CanonicalRole;
use crate::docs::REPO_BINDING_KIND;
use crate::state::DaemonState;

pub const DIR_BINDING_KIND: &str = "dir_binding";
pub const ENV_TARGET_FOLDERS: &str = "AKORT_TARGET_FOLDERS";
pub const ENV_TRACKED_FOLDERS: &str = "AKORT_TRACKED_FOLDERS";
pub const ENV_FOLDERS_MANIFEST: &str = "AKORT_FOLDERS_MANIFEST";
pub const MAX_LAUNCH_FOLDERS_ENV_BYTES: usize = 16 * 1024;
pub const MAX_LAUNCH_FOLDERS_MANIFEST_BYTES: usize = 512 * 1024;
pub const LAUNCH_CONTEXT_DIR: &str = "launch_context";

pub fn launch_folder_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    [
        ENV_TARGET_FOLDERS,
        ENV_TRACKED_FOLDERS,
        ENV_FOLDERS_MANIFEST,
    ]
    .into_iter()
    .filter_map(|key| env.get(key).map(|value| (key.to_owned(), value.clone())))
    .collect()
}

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

    pub fn resolve_configured_workspace(
        &self,
        workspace_id: &str,
    ) -> Result<PathBuf, WorkspaceError> {
        self.resolve(workspace_id)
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
        let Some((mission_id, project_id)) = agent_mission_project(state, agent_id) else {
            return Err(WorkspaceError::NoWorkspace(agent_id.to_owned()));
        };
        resolve_mission_or_project_workspace(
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
        })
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
    let project = state
        .get::<v1::Project>(project_id)
        .ok_or_else(|| WorkspaceError::NoWorkspace(project_id.to_owned()))?;

    if let Some(mid) = mission_id.map(str::trim).filter(|s| !s.is_empty()) {
        let mission = state
            .get::<v1::Mission>(mid)
            .ok_or_else(|| invalid(mid, Path::new(mid), "mission not found in canonical state"))?;
        if mission.project_id.trim() != project_id {
            return Err(invalid(
                mid,
                Path::new(mid),
                "mission does not belong to project",
            ));
        }
        let target_folders = mission_target_folders(state, mid);
        if !target_folders.is_empty() {
            return resolve_multirepo_folders(
                project,
                project_id,
                target_folders,
                sql,
                workspaces,
                state_dir,
            );
        }
    }

    if let Some(ws) = project
        .workspace_ref
        .as_ref()
        .filter(|ws| !ws.id.trim().is_empty())
    {
        if let Some(resolver) = workspaces
            && resolver.dirs.contains_key(&ws.id)
        {
            return Ok(ResolvedWorkspace::simple(
                resolver.resolve(&ws.id)?,
                WorkspaceOrigin::Configured(ws.id.clone()),
            ));
        }
        return match ws.kind.as_str() {
            REPO_BINDING_KIND => {
                resolve_stored_binding(project_id, &ws.id, sql, state_dir, "repo", true)
                    .map(|cwd| ResolvedWorkspace::simple(cwd, WorkspaceOrigin::LegacyBinding))
            }
            DIR_BINDING_KIND => {
                resolve_stored_binding(project_id, &ws.id, sql, state_dir, "dir", false)
                    .map(|cwd| ResolvedWorkspace::simple(cwd, WorkspaceOrigin::LegacyBinding))
            }
            _ => resolve_bound_root_fallback(project_id, sql, state_dir)?
                .map(|cwd| ResolvedWorkspace::simple(cwd, WorkspaceOrigin::LegacyBinding))
                .ok_or_else(|| WorkspaceError::Unknown(ws.id.clone())),
        };
    }

    if let Some(cwd) = resolve_bound_root_fallback(project_id, sql, state_dir)? {
        return Ok(ResolvedWorkspace::simple(
            cwd,
            WorkspaceOrigin::LegacyBinding,
        ));
    }

    resolve_tracked_default_folder(project_id, sql, state_dir)
}

fn read_persisted_tracked(
    ledger: &rusqlite::Connection,
    project_id: &str,
    id: &str,
    path: &Path,
) -> Result<Vec<v1::TrackedFolder>, WorkspaceError> {
    crate::projects::read_project_settings(ledger, project_id)
        .map_err(|error| {
            invalid(
                id,
                path,
                &format!("project_tracked_folders unreadable: {error}"),
            )
        })
        .map(|settings| settings.map(|s| s.tracked_folders).unwrap_or_default())
}

fn resolve_tracked_default_folder(
    project_id: &str,
    sql: Option<&rusqlite::Connection>,
    state_dir: Option<&Path>,
) -> Result<ResolvedWorkspace, WorkspaceError> {
    let Some(state_dir) = state_dir else {
        return Err(WorkspaceError::NoWorkspace(project_id.to_owned()));
    };
    let ledger = open_ledger_ro(sql, state_dir, project_id, state_dir, "multirepo ledger")?;
    let persisted_tracked =
        read_persisted_tracked(ledger.conn(), project_id, project_id, state_dir)?;
    let Some(first) = persisted_tracked.first() else {
        return Err(WorkspaceError::NoWorkspace(project_id.to_owned()));
    };
    let norm = akort_proto::normalize_folder_path(&first.path);
    let cwd = verify_contained_dir(&norm, state_dir, "tracked folder")?;
    Ok(ResolvedWorkspace {
        cwd,
        origin: WorkspaceOrigin::TrackedDefault,
        target_folders: Vec::new(),
        tracked_folders: collect_tracked_folders(&persisted_tracked, state_dir),
    })
}

fn resolve_multirepo_folders(
    project: &v1::Project,
    project_id: &str,
    target_folders: &[String],
    sql: Option<&rusqlite::Connection>,
    workspaces: Option<&WorkspaceResolver>,
    state_dir: Option<&Path>,
) -> Result<ResolvedWorkspace, WorkspaceError> {
    let primary = &target_folders[0];
    let primary_path = Path::new(primary);
    let state_dir = state_dir.ok_or_else(|| {
        invalid(
            primary,
            primary_path,
            "no daemon state dir to fence multirepo target folders",
        )
    })?;
    let ledger = open_ledger_ro(sql, state_dir, primary, primary_path, "multirepo ledger")?;
    let persisted_tracked =
        read_persisted_tracked(ledger.conn(), project_id, primary, primary_path)?;
    let allowed: HashSet<String> =
        crate::projects::eligible_project_folders(ledger.conn(), workspaces, project)
            .into_iter()
            .collect();

    let mut resolved_targets = Vec::with_capacity(target_folders.len());
    let mut primary_cwd = None;
    for raw in target_folders {
        let norm = akort_proto::normalize_folder_path(raw);
        if !allowed.contains(&norm) {
            return Err(invalid(
                raw,
                Path::new(raw),
                "target folder is not in the project's persisted tracked folders, configured workspace, or bound root",
            ));
        }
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
        tracked_folders: collect_tracked_folders(&persisted_tracked, state_dir),
    })
}

fn resolve_stored_binding(
    project_id: &str,
    root: &str,
    sql: Option<&rusqlite::Connection>,
    state_dir: Option<&Path>,
    label: &str,
    require_git: bool,
) -> Result<PathBuf, WorkspaceError> {
    let path = Path::new(root);
    let state_dir = state_dir.ok_or_else(|| {
        invalid(
            root,
            path,
            &format!("no daemon state dir to fence a {label} binding"),
        )
    })?;
    let ledger = open_ledger_ro(sql, state_dir, root, path, &format!("{label} binding"))?;
    let stored = crate::docs::bound_root(ledger.conn(), project_id)
        .map_err(|error| invalid(root, path, &format!("{label} binding unreadable: {error}")))?;
    if stored.as_deref() != Some(path) {
        return Err(invalid(
            root,
            path,
            &format!("not the project's stored {label} binding"),
        ));
    }
    if require_git {
        crate::import::contained_repo(path, state_dir).map_err(|reason| {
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

fn resolve_bound_root_fallback(
    project_id: &str,
    sql: Option<&rusqlite::Connection>,
    state_dir: Option<&Path>,
) -> Result<Option<PathBuf>, WorkspaceError> {
    let Some(state_dir) = state_dir else {
        return Ok(None);
    };
    let ledger = open_ledger_ro(sql, state_dir, project_id, state_dir, "bound root ledger")?;
    let Some(bound_path) = crate::docs::bound_root(ledger.conn(), project_id).map_err(|error| {
        invalid(
            project_id,
            state_dir,
            &format!("bound root unreadable: {error}"),
        )
    })?
    else {
        return Ok(None);
    };
    let bound_str = bound_path.to_str().ok_or_else(|| {
        invalid(
            project_id,
            &bound_path,
            "bound root path is not valid UTF-8",
        )
    })?;
    verify_contained_dir(bound_str, state_dir, "bound root").map(Some)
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
    let canonical = crate::import::contained_path(path, state_dir).map_err(|reason| {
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
    crate::updater::stage::atomic_write_secure_file(&manifest_path, &bytes).map_err(|err| {
        invalid(
            ENV_FOLDERS_MANIFEST,
            &manifest_path,
            &format!("failed to write launch folders manifest: {err}"),
        )
    })?;
    let manifest_path = std::fs::canonicalize(&manifest_path)
        .map(|p| crate::import::strip_windows_verbatim(&p))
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
        let model = state
            .get::<v1::Pin>(&key.agent_id)
            .and_then(|pin| pin.route.as_ref())
            .map(|route| route.model_key.clone())
            .filter(|model| !model.trim().is_empty());
        let resolved = self.resolve_agent_folders(state, &key.agent_id)?;
        let mut spec = LaunchSpec {
            cwd: resolved.cwd,
            model,
            ..LaunchSpec::default()
        };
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

fn agent_mission_project<'s>(state: &'s DaemonState, agent_id: &str) -> Option<(&'s str, &'s str)> {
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
            crate::projects::write_project_settings(tx.sql(), &project_id, &settings, tx.now)
                .unwrap();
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
        let manifest_path =
            PathBuf::from(spec.env.get(ENV_FOLDERS_MANIFEST).expect("manifest env"));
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
}
