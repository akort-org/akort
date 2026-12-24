//! Individual settings in the command palette, from the index Settings search uses.

use gpui::{Context, SharedString};

use super::{PaletteAction, PaletteEntry, active_scope, build_palette_sections};
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, SettingsAnchor, SettingsPage};
use akort_ui_settings::settings::search_index::load_values;
use akort_ui_settings::settings::{SearchEntry, SearchTarget, search_settings};

const MAX_LISTED: usize = 6;

type Sections = Vec<(String, Vec<PaletteEntry>, bool)>;

/// The palette's sections with the settings that match.
pub(super) fn sections(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> (Sections, u64) {
    let (mut sections, running) = build_palette_sections(session);
    let (scope, needle) = active_scope(&session.command_palette_query);
    if needle.trim().is_empty() || !matches!(scope, None | Some(">")) {
        return (sections, running);
    }
    load_values(session, cx);
    let is_listed = |target: &SearchTarget| {
        let action = own_action(target);
        let entries = sections.iter().flat_map(|(_, entries, _)| entries);
        action.is_some_and(|action| entries.into_iter().any(|entry| entry.action == action))
    };
    let found: Vec<PaletteEntry> = search_settings(session, needle, cx)
        .into_iter()
        .flat_map(|(_, entries)| entries)
        .filter(|entry| !is_listed(&entry.target))
        .take(MAX_LISTED)
        .map(palette_entry)
        .collect();
    if !found.is_empty() {
        let place = |name| sections.iter().position(|(label, ..)| label == name);
        // Enter runs a command that was typed, not the setting that mentions it.
        let at = place("COMMANDS")
            .map(|commands| commands + 1)
            .or_else(|| place("SEARCH"))
            .unwrap_or(sections.len());
        sections.insert(at, ("SETTINGS".to_owned(), found, false));
    }
    (sections, running)
}

/// What Enter runs for each row, in order.
pub(super) fn actions(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Vec<PaletteAction> {
    let (sections, _) = sections(session, cx);
    sections
        .into_iter()
        .flat_map(|(_, entries, _)| entries.into_iter().map(|entry| entry.action))
        .collect()
}

/// The palette's own action for the same thing.
fn own_action(target: &SearchTarget) -> Option<PaletteAction> {
    Some(match target {
        SearchTarget::Setting {
            page: SettingsPage::Provider(_),
            anchor: Some(SettingsAnchor::Account(id)),
            ..
        } => PaletteAction::OpenAccount(id.clone()),
        SearchTarget::Setting {
            page: SettingsPage::Project(id),
            anchor: None,
            ..
        } => PaletteAction::OpenProjectSettings(id.clone()),
        SearchTarget::NewThread => PaletteAction::OpenNewThread,
        SearchTarget::Docs => PaletteAction::OpenDocs,
        SearchTarget::Schedules => PaletteAction::OpenSchedules,
        SearchTarget::Import => PaletteAction::OpenImportModal,
        SearchTarget::SwitchModel => PaletteAction::OpenRoutePicker,
        SearchTarget::Setting { .. } | SearchTarget::Usage(_) => return None,
    })
}

fn palette_entry(entry: SearchEntry) -> PaletteEntry {
    let keys: Vec<&str> = entry.keys.iter().map(SharedString::as_ref).collect();
    let is_page = entry.location == "Settings";
    PaletteEntry {
        id: format!("palette-setting-{}", entry.id),
        icon: "settings",
        icon_color: theme::MUTED,
        project_icon: None,
        title: entry.title.to_string(),
        status: None,
        shortcut: (!keys.is_empty()).then(|| keys.join(" ").into()),
        metric: entry
            .value
            .map_or_else(String::new, |value| value.to_string()),
        breadcrumb: match entry.target {
            SearchTarget::Setting { .. } if !is_page => format!("Settings / {}", entry.location),
            _ => entry.location.to_string(),
        },
        action: PaletteAction::OpenSetting(entry.target),
    }
}
