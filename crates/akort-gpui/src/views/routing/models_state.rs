//! What the Models page keeps for each session: the open role, unsaved rules and loaded route lists.

use super::*;

#[derive(Default)]
struct ModelsUi(HashMap<EntityId, SessionModels>);

impl gpui::Global for ModelsUi {}

#[derive(Default)]
pub(super) struct SessionModels {
    /// Key of the one role that is open.
    pub(super) open_role: Option<String>,
    /// Whether the roles without rules are listed.
    pub(super) unset_open: bool,
    /// Unsaved and shown rules, by role key.
    pub(super) drafts: HashMap<String, PolicyDraft>,
    /// Route lists as loaded, by policy id.
    pub(super) entries: HashMap<String, CachedFallbackEntries>,
    pub(super) entries_fetching: HashSet<(String, u64)>,
    pub(super) entries_failed: HashSet<(String, u64)>,
    pub(super) lookup: roles::RuleLookup,
}

pub(super) fn models_ui(session_id: EntityId, cx: &mut App) -> &mut SessionModels {
    cx.default_global::<ModelsUi>()
        .0
        .entry(session_id)
        .or_default()
}

/// As [`models_ui`] for reading; `None` until the page was used.
pub(super) fn peek(session_id: EntityId, cx: &App) -> Option<&SessionModels> {
    cx.try_global::<ModelsUi>()
        .and_then(|ui| ui.0.get(&session_id))
}
