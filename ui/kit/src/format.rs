//! Relative ages and home-shortened paths as shown to the owner.

use std::path::{Path, PathBuf};

/// `None` when the time is missing or in the future, so the card omits it.
pub fn relative_age(created_at_secs: Option<i64>, now_secs: i64) -> Option<String> {
    let age = now_secs - created_at_secs.filter(|secs| *secs > 0)?;
    Some(match age {
        ..0 => return None,
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{}m ago", age / 60),
        3_600..86_400 => format!("{}h ago", age / 3_600),
        _ => format!("{}d ago", age / 86_400),
    })
}

#[doc(hidden)]
pub fn canonical_home_dir(home: &Path) -> PathBuf {
    std::fs::canonicalize(home).map_or_else(
        |_| home.to_path_buf(),
        |canonical| {
            canonical.to_str().map_or_else(
                || canonical.clone(),
                |path| PathBuf::from(akort_proto::strip_windows_verbatim_drive(path)),
            )
        },
    )
}

/// `HOME`, or `USERPROFILE` where Windows sets no `HOME`.
#[doc(hidden)]
pub fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

pub fn shorten_home_path(path: &str) -> String {
    let Some(home) = user_home_dir() else {
        return path.to_owned();
    };
    let raw_home = home.to_string_lossy().into_owned();
    let canon_home = canonical_home_dir(&home).to_string_lossy().into_owned();
    for prefix in [canon_home, raw_home] {
        let trimmed = prefix.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            continue;
        }
        if path == trimmed {
            return "~".to_owned();
        }
        if let Some(rest) = path.strip_prefix(trimmed)
            && (rest.starts_with('/') || rest.starts_with('\\'))
        {
            return format!("~{rest}");
        }
    }
    path.to_owned()
}
