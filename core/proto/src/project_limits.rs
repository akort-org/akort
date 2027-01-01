// SPDX-License-Identifier: AGPL-3.0-only
//! Wire limits and validation helpers for project settings, icons, favicons, and tracked folders.

use std::collections::HashSet;

use crate::{ConversionError, require_id, v1};

pub const PROJECT_COLORS: [&str; 18] = [
    "gray", "red", "orange", "amber", "yellow", "lime", "green", "emerald", "teal", "cyan", "sky",
    "blue", "indigo", "violet", "purple", "fuchsia", "pink", "rose",
];
pub const MAX_TRACKED_FOLDERS: usize = 128;
pub const MAX_FAVICON_BYTES: usize = 512 * 1024;
pub const MAX_FAVICON_PATH_BYTES: usize = 256;
pub const MAX_ICON_NAME_BYTES: usize = 64;
pub const MAX_ICON_EMOJI_BYTES: usize = 32;
pub const MAX_ICON_MONOGRAM_CHARS: usize = 3;
pub const MAX_TRACKED_FOLDER_NAME_BYTES: usize = 128;
pub const MAX_TRACKED_FOLDER_PATH_BYTES: usize = 1024;
pub const MAX_REPO_ROOT_BYTES: usize = 4096;
pub const MAX_MISSION_TARGET_FOLDERS: usize = MAX_TRACKED_FOLDERS;
pub const MIN_MEMORY_LIMIT_MIB: u32 = 1024;

const FAVICON_EXTENSIONS: [&str; 6] = [".svg", ".png", ".ico", ".webp", ".jpg", ".jpeg"];

fn invalid(field: &'static str, reason: &'static str) -> ConversionError {
    ConversionError::Invalid { field, reason }
}

fn above(field: &'static str, value: usize, max: usize) -> Result<(), ConversionError> {
    if value > max {
        return Err(ConversionError::AboveMaximum {
            field,
            value: value as u64,
            max: max as u64,
        });
    }
    Ok(())
}

fn has_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_verbatim_or_device_path(path: &str) -> bool {
    path.starts_with(r"\\?\")
        || path.starts_with("//?/")
        || path.starts_with(r"\\.\")
        || path.starts_with("//./")
}

fn is_unc_path(path: &str) -> bool {
    path.starts_with(r"\\")
}

/// Strips `\\?\` or `//?/` from a verbatim drive path such as `\\?\C:\repo`; every other path is unchanged.
pub fn strip_windows_verbatim_drive(path: &str) -> &str {
    path.strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix("//?/"))
        .filter(|rest| !rest.starts_with('/') && is_absolute_folder_path(rest))
        .unwrap_or(path)
}

/// A POSIX (`/srv`) or Windows drive (`C:\srv`, `c:/srv`) absolute path on any host; never a verbatim, device or UNC one.
pub fn is_absolute_folder_path(path: &str) -> bool {
    if is_verbatim_or_device_path(path) {
        return false;
    }
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

/// Whether `path` can be stored as a project's root; the `project_repo_bindings.repo_root` CHECK mirrors this rule.
pub fn is_repo_root_path(path: &str) -> bool {
    path.len() <= MAX_REPO_ROOT_BYTES && !path.contains('\0') && is_absolute_folder_path(path)
}

/// An absolute secret-file path without control characters or `.`/`..` segments.
pub fn is_valid_secret_path(path: &str) -> bool {
    is_absolute_folder_path(path)
        && !path.chars().any(char::is_control)
        && !path.split(['/', '\\']).any(|seg| matches!(seg, "." | ".."))
}

fn validate_folder_path(field: &'static str, path: &str) -> Result<(), ConversionError> {
    require_id(field, path)?;
    above(field, path.len(), MAX_TRACKED_FOLDER_PATH_BYTES)?;
    if path.chars().any(char::is_control) {
        return Err(invalid(field, "must not contain control characters"));
    }
    if is_verbatim_or_device_path(path) || is_unc_path(path) {
        return Err(invalid(
            field,
            "must not use a verbatim, device, or UNC path prefix",
        ));
    }
    if !is_absolute_folder_path(path) {
        return Err(invalid(field, "must be an absolute path"));
    }
    if path.split(['/', '\\']).any(|seg| matches!(seg, "." | "..")) {
        return Err(invalid(field, "must not contain '.' or '..' segments"));
    }
    Ok(())
}

/// Strips trailing path separators while preserving POSIX `/` and Windows drive roots.
pub fn normalize_folder_path(path: &str) -> String {
    let trimmed = path.trim();
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        if trimmed.starts_with('/') {
            return "/".to_owned();
        }
        return trimmed.to_owned();
    }
    let bytes = stripped.as_bytes();
    if bytes.len() == 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && let Some(&sep) = trimmed.as_bytes().get(2)
    {
        return format!("{stripped}{}", sep as char);
    }
    stripped.to_owned()
}

/// Returns a trimmed explicit folder name, or derives the basename from `path` when empty.
pub fn normalize_tracked_folder_name(path: &str, name: &str) -> String {
    let trimmed = name.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let normalized = normalize_folder_path(path);
    if normalized.ends_with(['/', '\\']) {
        return normalized;
    }
    normalized
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(normalized.as_str())
        .to_owned()
}

pub fn validate_project_color(color: &str) -> Result<(), ConversionError> {
    require_id("color", color)?;
    if !PROJECT_COLORS.contains(&color) {
        return Err(invalid(
            "color",
            "must be one of the 18 project palette colors",
        ));
    }
    Ok(())
}

pub fn validate_project_icon(icon: &v1::ProjectIcon) -> Result<(), ConversionError> {
    use v1::project_icon::Kind;
    match icon.kind.as_ref() {
        None => Err(ConversionError::Missing { field: "icon.kind" }),
        Some(Kind::Lucide(lucide)) => {
            require_id("icon.lucide.name", &lucide.name)?;
            above("icon.lucide.name", lucide.name.len(), MAX_ICON_NAME_BYTES)?;
            if lucide.name.starts_with('-')
                || lucide.name.ends_with('-')
                || lucide.name.contains("--")
                || !lucide
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                return Err(invalid(
                    "icon.lucide.name",
                    "must match [a-z0-9-] without leading, trailing, or consecutive hyphens",
                ));
            }
            validate_project_color(&lucide.color)
        }
        Some(Kind::Emoji(emoji)) => {
            require_id("icon.emoji.emoji", &emoji.emoji)?;
            if emoji.emoji.chars().any(char::is_control) {
                return Err(invalid(
                    "icon.emoji.emoji",
                    "must not contain control characters",
                ));
            }
            if emoji.emoji.trim().is_empty() {
                return Err(invalid("icon.emoji.emoji", "must not be whitespace-only"));
            }
            above("icon.emoji.emoji", emoji.emoji.len(), MAX_ICON_EMOJI_BYTES)?;
            validate_project_color(&emoji.color)
        }
        Some(Kind::Monogram(monogram)) => {
            require_id("icon.monogram.text", &monogram.text)?;
            if monogram.text.chars().any(char::is_control) {
                return Err(invalid(
                    "icon.monogram.text",
                    "must not contain control characters",
                ));
            }
            let trimmed = monogram.text.trim();
            if trimmed.is_empty() {
                return Err(invalid("icon.monogram.text", "must not be whitespace-only"));
            }
            above(
                "icon.monogram.text",
                trimmed.chars().count(),
                MAX_ICON_MONOGRAM_CHARS,
            )?;
            above(
                "icon.monogram.text",
                monogram.text.len(),
                MAX_ICON_EMOJI_BYTES,
            )?;
            validate_project_color(&monogram.color)
        }
    }
}

pub fn validate_favicon_path(path: &str) -> Result<(), ConversionError> {
    if path.is_empty() {
        return Ok(());
    }
    above("favicon_path", path.len(), MAX_FAVICON_PATH_BYTES)?;
    if path.chars().any(char::is_control) {
        return Err(invalid(
            "favicon_path",
            "must not contain control characters",
        ));
    }
    if path.starts_with('/') || path.starts_with('\\') || has_windows_drive_prefix(path) {
        return Err(invalid("favicon_path", "must be a relative path"));
    }
    if path.contains('\\') {
        return Err(invalid("favicon_path", "must use forward slashes only"));
    }
    if path
        .split('/')
        .any(|seg| seg.is_empty() || matches!(seg, "." | ".."))
    {
        return Err(invalid(
            "favicon_path",
            "must not contain empty, '.' or '..' segments",
        ));
    }
    let file_name = path.rsplit('/').next().unwrap_or_default();
    let lower = file_name.to_ascii_lowercase();
    let has_allowed_ext = FAVICON_EXTENSIONS
        .iter()
        .any(|ext| lower.strip_suffix(ext).is_some_and(|stem| !stem.is_empty()));
    if !has_allowed_ext {
        return Err(invalid(
            "favicon_path",
            "must end with .svg, .png, .ico, .webp, .jpg, or .jpeg",
        ));
    }
    Ok(())
}

pub fn validate_tracked_folder(folder: &v1::TrackedFolder) -> Result<(), ConversionError> {
    validate_folder_path("tracked_folders.path", &folder.path)?;
    if folder.name.chars().any(char::is_control) {
        return Err(invalid(
            "tracked_folders.name",
            "must not contain control characters",
        ));
    }
    above(
        "tracked_folders.name",
        folder.name.len(),
        MAX_TRACKED_FOLDER_NAME_BYTES,
    )
}

pub fn validate_tracked_folders(folders: &[v1::TrackedFolder]) -> Result<(), ConversionError> {
    above("tracked_folders", folders.len(), MAX_TRACKED_FOLDERS)?;
    let mut seen = HashSet::with_capacity(folders.len());
    for folder in folders {
        validate_tracked_folder(folder)?;
        let normalized = normalize_folder_path(&folder.path);
        if !seen.insert(normalized) {
            return Err(invalid(
                "tracked_folders.path",
                "duplicate tracked folder path",
            ));
        }
    }
    Ok(())
}

pub fn validate_memory_limits(
    memory_max_mib: u32,
    memory_high_mib: u32,
) -> Result<(), ConversionError> {
    if memory_max_mib == 0 {
        if memory_high_mib != 0 {
            return Err(invalid(
                "memory_high_mib",
                "requires memory_max_mib to be set",
            ));
        }
        return Ok(());
    }
    if memory_max_mib < MIN_MEMORY_LIMIT_MIB {
        return Err(ConversionError::BelowMinimum {
            field: "memory_max_mib",
            value: u64::from(memory_max_mib),
            min: u64::from(MIN_MEMORY_LIMIT_MIB),
        });
    }
    if memory_high_mib > memory_max_mib {
        return Err(ConversionError::AboveMaximum {
            field: "memory_high_mib",
            value: u64::from(memory_high_mib),
            max: u64::from(memory_max_mib),
        });
    }
    Ok(())
}

/// Applies optional memory-limit updates; clearing max also clears high unless high is sent too.
pub fn apply_memory_limit_update(
    settings: &mut v1::ProjectSettings,
    memory_max_mib: Option<u32>,
    memory_high_mib: Option<u32>,
) {
    if let Some(max_mib) = memory_max_mib {
        settings.memory_max_mib = max_mib;
        if max_mib == 0 && memory_high_mib.is_none() {
            settings.memory_high_mib = 0;
        }
    }
    if let Some(high_mib) = memory_high_mib {
        settings.memory_high_mib = high_mib;
    }
}

pub fn validate_project_settings(settings: &v1::ProjectSettings) -> Result<(), ConversionError> {
    if let Some(icon) = settings.icon.as_ref() {
        validate_project_icon(icon)?;
    }
    validate_favicon_path(&settings.favicon_path)?;
    validate_tracked_folders(&settings.tracked_folders)?;
    validate_memory_limits(settings.memory_max_mib, settings.memory_high_mib)
}

pub fn validate_target_folders(folders: &[String]) -> Result<(), ConversionError> {
    above("target_folders", folders.len(), MAX_MISSION_TARGET_FOLDERS)?;
    let mut seen = HashSet::with_capacity(folders.len());
    for folder in folders {
        validate_folder_path("target_folders", folder)?;
        let normalized = normalize_folder_path(folder);
        if !seen.insert(normalized) {
            return Err(invalid("target_folders", "duplicate target folder path"));
        }
    }
    Ok(())
}
