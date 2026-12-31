//! What the owner changed about each project and has not saved: one draft per project, kept across navigation.

use std::collections::HashMap;

use gpui::{App, Context, EntityId, Global, Subscription};

use super::icon_picker;
use super::inputs::InputSlot;
use super::memory;
use super::patch::build_settings_patch;
use crate::v1;
use akort_ui_kit::project_icon::project_monogram;
use akort_ui_kit::project_palette::ProjectColor;
use akort_ui_session::session::DesktopSession;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectIconMode {
    #[default]
    AutoFavicon,
    Lucide,
    Emoji,
    Monogram,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ProjectSettingsBaseline {
    name: String,
    icon: Option<v1::ProjectIcon>,
    favicon_path: String,
    archived: bool,
    tracked_folders: Vec<v1::TrackedFolder>,
    memory_max_mib: u32,
    memory_high_mib: u32,
}

#[derive(Clone, Debug, Default)]
pub struct ProjectSettingsDraft {
    pub project_id: String,
    pub base_revision: u64,
    pub last_seen_revision: u64,
    pub name: String,
    pub mode: ProjectIconMode,
    pub color: ProjectColor,
    pub lucide_name: String,
    pub emoji: String,
    pub monogram: String,
    pub favicon_path: String,
    pub tracked_folders: Vec<v1::TrackedFolder>,
    pub new_folder_name: String,
    pub new_folder_path: String,
    pub archived: bool,
    pub memory_max: String,
    pub memory_high: String,
    pub name_dirty: bool,
    pub icon_dirty: bool,
    pub favicon_path_dirty: bool,
    pub archived_dirty: bool,
    pub folders_dirty: bool,
    pub memory_max_dirty: bool,
    pub memory_high_dirty: bool,
    pub saving: bool,
    pub stale_remote_notice: Option<String>,
    pub error: Option<String>,
    /// Why the typed folder was not added.
    pub folder_error: Option<String>,
    baseline: ProjectSettingsBaseline,
}

impl ProjectSettingsDraft {
    pub fn sync_dirty_flags(&mut self) {
        self.name_dirty = self.name.trim() != self.baseline.name.trim();
        self.icon_dirty = icon_picker::draft_icon(self, None) != self.baseline.icon;
        self.favicon_path_dirty = self.favicon_path.trim() != self.baseline.favicon_path.trim();
        self.archived_dirty = self.archived != self.baseline.archived;
        self.folders_dirty = self.tracked_folders != self.baseline.tracked_folders;
        self.memory_max_dirty =
            memory::parse_limit_gb(&self.memory_max) != Ok(self.baseline.memory_max_mib);
        self.memory_high_dirty = if self.memory_max.trim().is_empty() {
            false
        } else {
            memory::parse_limit_gb(&self.memory_high) != Ok(self.baseline.memory_high_mib)
        };
    }

    /// What the host stores, whatever the draft says.
    pub(super) fn stored_archived(&self) -> bool {
        self.baseline.archived
    }

    pub(super) fn stored_memory_max_mib(&self) -> u32 {
        self.baseline.memory_max_mib
    }

    pub(super) fn stored_memory_high_mib(&self) -> u32 {
        self.baseline.memory_high_mib
    }

    pub fn is_dirty(&self) -> bool {
        self.name_dirty
            || self.icon_dirty
            || self.favicon_path_dirty
            || self.archived_dirty
            || self.folders_dirty
            || self.memory_max_dirty
            || self.memory_high_dirty
    }

    /// Also true for a folder that is typed but not added yet.
    pub fn is_unsaved(&self) -> bool {
        self.is_dirty() || !self.new_folder_name.is_empty() || !self.new_folder_path.is_empty()
    }
}

#[derive(Default)]
struct ProjectEntry {
    draft: ProjectSettingsDraft,
    pending_save: Option<u64>,
    /// True while the snapshot is still older than our last save.
    awaiting_snapshot: bool,
}

impl ProjectEntry {
    fn is_behind(&self, stored_revision: u64) -> bool {
        self.awaiting_snapshot && stored_revision < self.draft.last_seen_revision
    }
}

#[derive(Default)]
struct SessionDrafts {
    projects: HashMap<String, ProjectEntry>,
    /// The project whose values the shared input fields hold.
    shown: Option<String>,
    subs: HashMap<InputSlot, (EntityId, Subscription)>,
}

#[derive(Default)]
struct ProjectDrafts {
    sessions: HashMap<EntityId, SessionDrafts>,
    save_attempts: u64,
}

impl Global for ProjectDrafts {}

fn drafts(session_id: EntityId, cx: &mut App) -> &mut SessionDrafts {
    cx.default_global::<ProjectDrafts>()
        .sessions
        .entry(session_id)
        .or_default()
}

pub(super) fn hydrate_draft(
    draft: &mut ProjectSettingsDraft,
    project_id: &str,
    project_name: &str,
    revision: u64,
    settings: Option<&v1::ProjectSettings>,
) {
    let favicon_path = settings.map(|s| s.favicon_path.clone()).unwrap_or_default();
    let tracked_folders = settings
        .map(|s| s.tracked_folders.clone())
        .unwrap_or_default();
    let archived = settings.is_some_and(|s| s.archived);
    let memory_max_mib = settings.map_or(0, |s| s.memory_max_mib);
    let memory_high_mib = settings.map_or(0, |s| s.memory_high_mib);
    *draft = ProjectSettingsDraft {
        project_id: project_id.to_owned(),
        base_revision: revision,
        last_seen_revision: revision,
        name: project_name.to_owned(),
        lucide_name: "folder".to_owned(),
        emoji: "🚀".to_owned(),
        monogram: project_monogram(project_name),
        favicon_path: favicon_path.clone(),
        tracked_folders: tracked_folders.clone(),
        archived,
        memory_max: memory::format_mib_as_gb(memory_max_mib),
        memory_high: memory::format_mib_as_gb(memory_high_mib),
        ..Default::default()
    };
    match settings
        .and_then(|s| s.icon.as_ref())
        .and_then(|i| i.kind.as_ref())
    {
        Some(v1::project_icon::Kind::Lucide(l)) => {
            draft.mode = ProjectIconMode::Lucide;
            draft.lucide_name = l.name.clone();
            draft.color = ProjectColor::from_key(&l.color).unwrap_or_default();
        }
        Some(v1::project_icon::Kind::Emoji(e)) => {
            draft.mode = ProjectIconMode::Emoji;
            draft.emoji = e.emoji.clone();
            draft.color = ProjectColor::from_key(&e.color).unwrap_or_default();
        }
        Some(v1::project_icon::Kind::Monogram(m)) => {
            draft.mode = ProjectIconMode::Monogram;
            draft.monogram = m.text.clone();
            draft.color = ProjectColor::from_key(&m.color).unwrap_or_default();
        }
        None => {}
    }
    draft.baseline = ProjectSettingsBaseline {
        name: project_name.to_owned(),
        icon: icon_picker::draft_icon(draft, None),
        favicon_path,
        archived,
        tracked_folders,
        memory_max_mib,
        memory_high_mib,
    };
    draft.sync_dirty_flags();
}

fn stored_project(
    session: &DesktopSession,
    project_id: &str,
) -> (String, u64, Option<v1::Project>) {
    let project = session.project_by_id(project_id);
    let revision = project
        .as_ref()
        .and_then(|p| p.r#ref.as_ref())
        .map_or(0, |r| r.revision);
    (session.project_name(project_id), revision, project)
}

/// Replaces the project's draft with what the host stores: our last save while the snapshot is older.
pub(super) fn load(session: &DesktopSession, project_id: &str, cx: &mut App) {
    let (name, revision, project) = stored_project(session, project_id);
    let entry = drafts(session.entity_id, cx)
        .projects
        .entry(project_id.to_owned())
        .or_default();
    entry.pending_save = None;
    if entry.is_behind(revision) {
        let (saved, revision) = (entry.draft.baseline.clone(), entry.draft.base_revision);
        let settings = v1::ProjectSettings {
            icon: saved.icon,
            favicon_path: saved.favicon_path,
            archived: saved.archived,
            tracked_folders: saved.tracked_folders,
            memory_max_mib: saved.memory_max_mib,
            memory_high_mib: saved.memory_high_mib,
            ..Default::default()
        };
        hydrate_draft(
            &mut entry.draft,
            project_id,
            &saved.name,
            revision,
            Some(&settings),
        );
        return;
    }
    entry.awaiting_snapshot = false;
    hydrate_draft(
        &mut entry.draft,
        project_id,
        &name,
        revision,
        project.as_ref().and_then(|p| p.settings.as_ref()),
    );
}

/// Makes `project_id` the project on screen; returns true when the input fields must be filled again.
pub(super) fn show(session: &DesktopSession, project_id: &str, cx: &mut App) -> bool {
    let (_, revision, _) = stored_project(session, project_id);
    let own = drafts(session.entity_id, cx);
    let switched = own.shown.as_deref() != Some(project_id);
    if switched {
        own.shown = Some(project_id.to_owned());
        own.projects.retain(|id, entry| {
            id == project_id
                || entry.draft.saving
                || entry.awaiting_snapshot
                || entry.draft.is_unsaved()
        });
    }
    let reload = match own.projects.get_mut(project_id) {
        None => true,
        Some(entry) if entry.draft.saving || entry.is_behind(revision) => false,
        Some(entry) => {
            let caught_up = std::mem::take(&mut entry.awaiting_snapshot);
            let draft = &mut entry.draft;
            let moved = draft.last_seen_revision != revision;
            if moved && draft.is_unsaved() {
                draft.last_seen_revision = revision;
                draft.stale_remote_notice = Some(
                    "This project changed somewhere else. Saving may fail. Discard to load the latest version."
                        .to_owned(),
                );
            }
            (moved || caught_up) && !draft.is_unsaved()
        }
    };
    if reload {
        load(session, project_id, cx);
    }
    switched || reload
}

pub(super) fn shown_project(session_id: EntityId, cx: &mut App) -> Option<String> {
    drafts(session_id, cx).shown.clone()
}

/// The draft of the project on screen.
pub fn draft_for_session(
    session_id: EntityId,
    cx: &mut Context<DesktopSession>,
) -> ProjectSettingsDraft {
    let own = drafts(session_id, cx);
    own.shown
        .as_ref()
        .and_then(|shown| own.projects.get(shown))
        .map(|entry| entry.draft.clone())
        .unwrap_or_default()
}

/// Edits the draft of the project on screen; a draft being saved does not change.
pub fn mutate_draft(
    session_id: EntityId,
    cx: &mut Context<DesktopSession>,
    f: impl FnOnce(&mut ProjectSettingsDraft),
) {
    let own = drafts(session_id, cx);
    let Some(entry) = own
        .shown
        .as_ref()
        .and_then(|shown| own.projects.get_mut(shown))
    else {
        tracing::warn!("a project edit arrived while no project is on screen");
        return;
    };
    if entry.draft.saving {
        return;
    }
    f(&mut entry.draft);
    entry.draft.sync_dirty_flags();
}

pub(crate) fn has_unsaved(session_id: EntityId, project_id: &str, cx: &App) -> bool {
    cx.try_global::<ProjectDrafts>()
        .and_then(|all| all.sessions.get(&session_id))
        .and_then(|own| own.projects.get(project_id))
        .is_some_and(|entry| entry.draft.is_unsaved())
}

/// The unsaved draft of any project, on screen or not.
pub(super) fn unsaved_draft<'a>(
    session_id: EntityId,
    project_id: &str,
    cx: &'a App,
) -> Option<&'a ProjectSettingsDraft> {
    let own = cx
        .try_global::<ProjectDrafts>()?
        .sessions
        .get(&session_id)?;
    let draft = &own.projects.get(project_id)?.draft;
    draft.is_unsaved().then_some(draft)
}

pub fn pending_save_attempt_id(
    session_id: EntityId,
    project_id: &str,
    cx: &mut Context<DesktopSession>,
) -> Option<u64> {
    drafts(session_id, cx)
        .projects
        .get(project_id)
        .and_then(|entry| entry.pending_save)
}

pub(super) fn is_bound(
    session_id: EntityId,
    slot: InputSlot,
    input_id: EntityId,
    cx: &mut App,
) -> bool {
    drafts(session_id, cx)
        .subs
        .get(&slot)
        .is_some_and(|(id, _)| *id == input_id)
}

pub(super) fn keep_subscription(
    session_id: EntityId,
    slot: InputSlot,
    input_id: EntityId,
    subscription: Subscription,
    cx: &mut App,
) {
    drafts(session_id, cx)
        .subs
        .insert(slot, (input_id, subscription));
}

/// Settles the save `attempt` of a project, whether or not the project is still on screen.
fn apply_save_receipt(
    session: &DesktopSession,
    project_id: &str,
    attempt: u64,
    result: Result<Option<u64>, String>,
    cx: &mut Context<DesktopSession>,
) {
    let (_, revision, _) = stored_project(session, project_id);
    let own = drafts(session.entity_id, cx);
    let Some(entry) = own
        .projects
        .get_mut(project_id)
        .filter(|entry| entry.pending_save == Some(attempt))
    else {
        return;
    };
    entry.pending_save = None;
    let draft = &mut entry.draft;
    draft.saving = false;
    match result {
        Ok(committed) if revision >= committed.unwrap_or(draft.base_revision + 1) => {
            // A folder still being typed was not part of the save.
            let typed = (draft.new_folder_name.clone(), draft.new_folder_path.clone());
            load(session, project_id, cx);
            if let Some(entry) = drafts(session.entity_id, cx).projects.get_mut(project_id) {
                (entry.draft.new_folder_name, entry.draft.new_folder_path) = typed;
            }
            if shown_project(session.entity_id, cx).as_deref() == Some(project_id) {
                super::inputs::fill(session.entity_id, cx);
            }
        }
        Ok(committed) => {
            if let Some(committed) = committed {
                draft.base_revision = committed;
                draft.last_seen_revision = committed;
                entry.awaiting_snapshot = true;
            }
            draft.error = None;
            draft.stale_remote_notice = None;
            let next_max_mib = if draft.memory_max_dirty {
                memory::parse_limit_gb(&draft.memory_max).unwrap_or(draft.baseline.memory_max_mib)
            } else {
                draft.baseline.memory_max_mib
            };
            let next_high_mib = if next_max_mib == 0 {
                0
            } else if draft.memory_high_dirty {
                memory::parse_limit_gb(&draft.memory_high).unwrap_or(draft.baseline.memory_high_mib)
            } else {
                draft.baseline.memory_high_mib
            };
            if next_max_mib == 0 {
                draft.memory_high.clear();
            }
            draft.baseline = ProjectSettingsBaseline {
                name: draft.name.clone(),
                icon: icon_picker::draft_icon(draft, None),
                favicon_path: draft.favicon_path.clone(),
                archived: draft.archived,
                tracked_folders: draft.tracked_folders.clone(),
                memory_max_mib: next_max_mib,
                memory_high_mib: next_high_mib,
            };
            draft.sync_dirty_flags();
        }
        Err(message) => draft.error = Some(message),
    }
    cx.notify();
}

/// Sends the draft of the project on screen under the revision it started from.
pub fn save_project_settings(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let Some(project_id) = shown_project(session_id, cx) else {
        tracing::warn!("no project is on screen to save");
        return;
    };
    let draft = draft_for_session(session_id, cx);
    if draft.saving {
        return;
    }
    let patch = match build_settings_patch(&draft) {
        Ok(None) => {
            if draft.is_unsaved() {
                mutate_draft(session_id, cx, |d| {
                    d.folder_error =
                        Some("Add this folder first, or clear both fields.".to_owned());
                });
                cx.notify();
            }
            return;
        }
        Ok(Some(patch)) => patch,
        Err(message) => {
            mutate_draft(session_id, cx, |d| d.error = Some(message));
            cx.notify();
            return;
        }
    };
    let all = cx.default_global::<ProjectDrafts>();
    all.save_attempts += 1;
    let attempt = all.save_attempts;
    if let Some(entry) = drafts(session_id, cx).projects.get_mut(&project_id) {
        entry.pending_save = Some(attempt);
        entry.draft.saving = true;
        entry.draft.error = None;
        entry.draft.folder_error = None;
    }
    cx.notify();
    session.update_project_settings_with_memory_callback(
        project_id.clone(),
        patch.name,
        patch.archived,
        patch.set_icon,
        patch.icon,
        patch.favicon_path,
        patch.set_tracked_folders,
        patch.tracked_folders,
        patch.memory_max_mib,
        patch.memory_high_mib,
        Some(draft.base_revision),
        cx,
        move |session, result, cx| apply_save_receipt(session, &project_id, attempt, result, cx),
    );
}

/// Throws the edits of the project on screen away and shows what the host stores.
pub fn discard_project_draft(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let Some(project_id) = shown_project(session_id, cx) else {
        tracing::warn!("no project is on screen to discard");
        return;
    };
    if draft_for_session(session_id, cx).saving {
        return;
    }
    load(session, &project_id, cx);
    super::inputs::fill(session_id, cx);
    cx.notify();
}
