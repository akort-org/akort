// SPDX-License-Identifier: AGPL-3.0-only
//! The folders that a verdict may depend on, as one value that a page token can bind.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::clock::fnv64;
use akort_daemon_kernel::fsutil::strip_windows_verbatim;
use akort_proto::v1;
use rusqlite::Connection;

use super::native::Runner;
use super::roots::configured_folders;
use crate::harness::workspace::{ConfiguredFolders, launch_folder, mission_checkout_roots};
use crate::state::DaemonState;

#[cfg(test)]
mod tests;

/// Everything outside the plan that decides whether a design's folder is still the one that launch uses.
#[derive(Debug, Default)]
pub(super) struct FolderView {
    pub(super) project: Option<String>,
    pub(super) workspace_ref: Option<v1::Ref>,
    /// The target folders of the mission, from its settings and then from its row; `launch` applies the rule between them.
    pub(super) targets: Vec<String>,
    /// The project's tracked folders; only [`Self::for_list`] reads them, because `launch` already obeys them.
    pub(super) tracked: Vec<String>,
    pub(super) bound_root: Option<PathBuf>,
    /// `None` when nobody can name them, which closes every gate.
    pub(super) configured: Option<ConfiguredFolders>,
    /// What `launch_folder` answers, for each runner's mission and project.
    pub(super) launch: BTreeMap<(String, String), Option<PathBuf>>,
    /// `cwd` and `generation` of the mission's ready checkouts; none while agents work in the mission's folder.
    pub(super) checkouts: Vec<(PathBuf, u64)>,
}

impl FolderView {
    /// The view for one runner of one node's mission, as admission needs it.
    pub(super) fn for_runner(
        state: &DaemonState,
        sql: &Connection,
        node_mission_id: &str,
        runner: Runner<'_>,
    ) -> Result<Self, rusqlite::Error> {
        Self::read(state, sql, node_mission_id, [runner])
    }

    /// The complete view for all `runners` of a mission's steps, so that [`Self::add_to`] covers every folder.
    pub(super) fn for_list<'a>(
        state: &DaemonState,
        sql: &Connection,
        mission_id: &str,
        runners: impl IntoIterator<Item = Runner<'a>>,
    ) -> Result<Self, rusqlite::Error> {
        let mut view = Self::read(state, sql, mission_id, runners)?;
        if let Some(project_id) = &view.project {
            let settings = crate::projects::read_project_settings(sql, project_id)?;
            let tracked = settings.into_iter().flat_map(|s| s.tracked_folders);
            view.tracked = tracked.map(|folder| folder.path).collect();
        }
        Ok(view)
    }

    fn read<'a>(
        state: &DaemonState,
        sql: &Connection,
        node_mission_id: &str,
        runners: impl IntoIterator<Item = Runner<'a>>,
    ) -> Result<Self, rusqlite::Error> {
        let mission = state.get::<v1::Mission>(node_mission_id);
        let project_id = mission.map(|mission| mission.project_id.as_str());
        let settings = state.internal.missions.get(node_mission_id);
        let targets = settings
            .into_iter()
            .flat_map(|settings| &settings.target_folders)
            .chain(mission.into_iter().flat_map(|row| &row.target_folders));
        let bound_root = match project_id {
            Some(project_id) => crate::docs::bound_root(sql, project_id)?,
            None => None,
        };
        let mut view = Self {
            project: project_id.map(str::to_owned),
            workspace_ref: project_id
                .and_then(|id| state.get::<v1::Project>(id))
                .and_then(|project| project.workspace_ref.clone()),
            targets: targets.cloned().collect(),
            tracked: Vec::new(),
            bound_root,
            configured: configured_folders(sql)?,
            launch: BTreeMap::new(),
            checkouts: mission_checkout_roots(state, node_mission_id)
                .into_iter()
                .map(|fence| (fence.cwd, fence.generation))
                .collect(),
        };
        let Some(configured) = &view.configured else {
            return Ok(view);
        };
        for runner in runners {
            let Some((mission_id, project_id)) = runner.mission_and_project(state) else {
                tracing::warn!(
                    code = "design_runner_unknown",
                    ?runner,
                    "design gate stays closed: launch has no mission for this session"
                );
                continue;
            };
            let key = (mission_id.to_owned(), project_id.to_owned());
            if let Entry::Vacant(entry) = view.launch.entry(key) {
                entry.insert(launch_folder(
                    state, sql, configured, project_id, mission_id,
                )?);
            }
        }
        Ok(view)
    }

    /// The folder launch uses for a runner's mission and project; none if launch would refuse or cannot be asked.
    pub(super) fn launch_folder(&self, (mission_id, project_id): (&str, &str)) -> Option<&Path> {
        self.configured.as_ref()?;
        let key = (mission_id.to_owned(), project_id.to_owned());
        let Some(folder) = self.launch.get(&key) else {
            tracing::warn!(
                code = "design_runner_not_in_view",
                mission_id,
                "design gate stays closed: its folders were read for other sessions"
            );
            return None;
        };
        folder.as_deref()
    }

    /// Whether `root` matches a ready checkout `cwd` of the node's mission; false if `configured` is unknown.
    pub(super) fn has_checkout(&self, root: &Path) -> bool {
        self.configured.is_some()
            && self
                .checkouts
                .iter()
                .any(|(cwd, _)| strip_windows_verbatim(cwd).as_path() == root)
    }

    /// Adds every field; the pattern names them all, so a new one cannot be left out.
    pub(super) fn add_to(&self, parts: &mut Parts) {
        let Self {
            project,
            workspace_ref,
            targets,
            tracked,
            bound_root,
            configured,
            launch,
            checkouts,
        } = self;
        parts.optional(project.as_deref());
        parts.flag(workspace_ref.is_some());
        if let Some(workspace) = workspace_ref {
            parts.text(&workspace.kind);
            parts.text(&workspace.id);
            parts.number(workspace.revision);
            parts.text(&workspace.environment_id);
        }
        for folders in [targets, tracked] {
            parts.count(folders.len());
            folders.iter().for_each(|folder| parts.text(folder));
        }
        parts.path(bound_root.as_deref());
        parts.flag(configured.is_some());
        if let Some(configured) = configured {
            parts.count(configured.len());
            for (id, folder) in configured {
                parts.text(id);
                parts.path(folder.as_deref());
            }
        }
        parts.count(launch.len());
        for ((mission_id, project_id), folder) in launch {
            parts.text(mission_id);
            parts.text(project_id);
            parts.path(folder.as_deref());
        }
        parts.count(checkouts.len());
        for (cwd, generation) in checkouts {
            parts.path(Some(cwd));
            parts.number(*generation);
        }
    }
}

/// What a revision is made of; each part has its length in front, so two different lists never look alike.
#[derive(Default)]
pub(super) struct Parts(Vec<u8>);

impl Parts {
    fn bytes(&mut self, part: &[u8]) {
        self.0.extend_from_slice(&(part.len() as u64).to_le_bytes());
        self.0.extend_from_slice(part);
    }

    pub(super) fn text(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    pub(super) fn number(&mut self, number: u64) {
        self.bytes(&number.to_le_bytes());
    }

    pub(super) fn count(&mut self, count: usize) {
        self.number(count as u64);
    }

    pub(super) fn flag(&mut self, flag: bool) {
        self.bytes(&[u8::from(flag)]);
    }

    pub(super) fn optional(&mut self, text: Option<&str>) {
        self.flag(text.is_some());
        self.text(text.unwrap_or_default());
    }

    fn path(&mut self, path: Option<&Path>) {
        self.flag(path.is_some());
        self.bytes(path.map_or(&[], |path| path.as_os_str().as_encoded_bytes()));
    }

    pub(super) fn revision(self) -> u64 {
        fnv64(&[&self.0])
    }
}
