//! The chosen theme, a device-local preference in `$STATE_DIR/desktop-theme`.

use std::path::Path;

use akort_gpui::theme::ThemeId;

use crate::storage::write_private_atomic;

const THEME_FILE: &str = "desktop-theme";

/// A missing or unrecognized preference falls back to the default theme.
pub fn load(state_dir: &Path) -> ThemeId {
    std::fs::read_to_string(state_dir.join(THEME_FILE))
        .ok()
        .and_then(|raw| ThemeId::from_key(raw.trim()))
        .unwrap_or_default()
}

pub fn save(state_dir: &Path, theme: ThemeId) -> Result<(), String> {
    write_private_atomic(&state_dir.join(THEME_FILE), theme.key().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::tests::TempDir;

    #[test]
    fn preference_round_trips_and_defaults_when_unreadable() {
        let dir = TempDir::new("theme-pref");
        assert_eq!(load(dir.path()), ThemeId::Oled);
        save(dir.path(), ThemeId::Midnight).unwrap();
        assert_eq!(load(dir.path()), ThemeId::Midnight);
        std::fs::write(dir.path().join(THEME_FILE), "neon").unwrap();
        assert_eq!(load(dir.path()), ThemeId::Oled);
    }
}
