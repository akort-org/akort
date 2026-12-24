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
    std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf())
}

pub fn shorten_home_path(path: &str) -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return path.to_owned();
    };
    let raw_home = PathBuf::from(&home).to_string_lossy().into_owned();
    let canon_home = canonical_home_dir(Path::new(&home))
        .to_string_lossy()
        .into_owned();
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
