//! What a save sends: only the fields that changed, checked here first with the host's rules.

use akort_proto::ConversionError;

use super::ProjectSettingsDraft;
use super::icon_picker::draft_icon;
use super::memory;
use crate::v1;

/// The host's `MAX_PROJECT_NAME_BYTES`; the store and the daemon trim the name first.
const MAX_NAME_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectSettingsPatch {
    pub name: Option<String>,
    pub archived: Option<bool>,
    pub set_icon: bool,
    pub icon: Option<v1::ProjectIcon>,
    pub favicon_path: Option<String>,
    pub set_tracked_folders: bool,
    pub tracked_folders: Vec<v1::TrackedFolder>,
    pub memory_max_mib: Option<u32>,
    pub memory_high_mib: Option<u32>,
}

/// Why the host would refuse this project name.
pub fn name_problem(raw: &str) -> Option<&'static str> {
    let name = raw.trim();
    if name.is_empty() {
        Some("Enter a name for this project.")
    } else if name.len() > MAX_NAME_BYTES {
        Some("This name is too long. Use a shorter one.")
    } else if name.chars().any(char::is_control) {
        Some("This name has a character that cannot be used.")
    } else {
        None
    }
}

/// The host's reason in the words of the page.
pub(super) fn plain_error(error: &ConversionError) -> String {
    let label = |field: &str| match field {
        "tracked_folders.path" => "The folder path",
        "tracked_folders.name" => "The folder name",
        "favicon_path" => "The favicon path",
        "icon.emoji.emoji" => "The emoji",
        "icon.monogram.text" => "The letters field",
        "icon.lucide.name" => "The icon",
        _ => "A value",
    };
    match error {
        ConversionError::AboveMaximum {
            field: "tracked_folders",
            max,
            ..
        } => format!("A project can have up to {max} folders."),
        ConversionError::BelowMinimum {
            field: "memory_max_mib",
            ..
        } => "Memory limit must be at least 1 GB.".to_owned(),
        ConversionError::AboveMaximum {
            field: "memory_high_mib",
            ..
        } => "Slow down at cannot be higher than the memory limit.".to_owned(),
        ConversionError::Invalid {
            field: "memory_high_mib",
            ..
        } => "Set a memory limit before setting Slow down at.".to_owned(),
        ConversionError::AboveMaximum { field, .. } => format!("{} is too long.", label(field)),
        ConversionError::Missing { field } => format!("{} is required.", label(field)),
        ConversionError::Invalid { field, reason } => format!("{} {reason}.", label(field)),
        other => other.to_string(),
    }
}

pub fn build_settings_patch(
    draft: &ProjectSettingsDraft,
) -> Result<Option<ProjectSettingsPatch>, String> {
    if !draft.is_dirty() {
        return Ok(None);
    }
    let plain = |error| plain_error(&error);
    let (memory_max_mib, memory_high_mib) =
        if draft.memory_max_dirty || draft.memory_high_dirty {
            let max_mib = if draft.memory_max_dirty {
                memory::parse_limit_gb(&draft.memory_max)?
            } else {
                draft.stored_memory_max_mib()
            };
            let high_mib = if max_mib == 0 {
                0
            } else if draft.memory_high_dirty {
                memory::parse_limit_gb(&draft.memory_high)?
            } else {
                draft.stored_memory_high_mib()
            };
            akort_proto::validate_memory_limits(max_mib, high_mib).map_err(plain)?;
            let send_max = draft.memory_max_dirty.then_some(max_mib);
            let send_high = if max_mib == 0 {
                None
            } else {
                draft.memory_high_dirty.then_some(high_mib)
            };
            (send_max, send_high)
        } else {
            (None, None)
        };
    let patch = ProjectSettingsPatch {
        name: draft.name_dirty.then(|| draft.name.trim().to_owned()),
        archived: draft.archived_dirty.then_some(draft.archived),
        set_icon: draft.icon_dirty,
        icon: draft.icon_dirty.then(|| draft_icon(draft, None)).flatten(),
        favicon_path: draft
            .favicon_path_dirty
            .then(|| draft.favicon_path.trim().to_owned()),
        set_tracked_folders: draft.folders_dirty,
        tracked_folders: if draft.folders_dirty {
            draft.tracked_folders.clone()
        } else {
            Vec::new()
        },
        memory_max_mib,
        memory_high_mib,
    };
    if let Some(problem) = patch.name.as_deref().and_then(name_problem) {
        return Err(problem.to_owned());
    }
    if let Some(icon) = &patch.icon {
        akort_proto::validate_project_icon(icon).map_err(plain)?;
    }
    if let Some(path) = &patch.favicon_path {
        akort_proto::validate_favicon_path(path).map_err(plain)?;
    }
    akort_proto::validate_tracked_folders(&patch.tracked_folders).map_err(plain)?;
    Ok(Some(patch))
}

pub fn validate_draft(draft: &ProjectSettingsDraft) -> Result<v1::ProjectSettings, String> {
    let _ = build_settings_patch(draft)?;
    let max_mib = memory::parse_limit_gb(&draft.memory_max)?;
    let high_mib = if max_mib == 0 {
        0
    } else {
        memory::parse_limit_gb(&draft.memory_high)?
    };
    akort_proto::validate_memory_limits(max_mib, high_mib).map_err(|e| plain_error(&e))?;
    Ok(v1::ProjectSettings {
        archived: draft.archived,
        icon: draft_icon(draft, None),
        favicon_path: draft.favicon_path.trim().to_owned(),
        tracked_folders: draft.tracked_folders.clone(),
        memory_max_mib: max_mib,
        memory_high_mib: high_mib,
        ..Default::default()
    })
}
