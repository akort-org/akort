//! What a project's page shows, as plain values for Settings search.

use gpui::App;

use super::{ProjectSettingsDraft, draft, folders, icon_picker};
use akort_ui_session::project_index::ProjectFace;
use akort_ui_session::session::DesktopSession;

pub(crate) struct ProjectFacts {
    pub(crate) icon: &'static str,
    pub(crate) folders: String,
    pub(crate) archived: bool,
}

/// The project's values as its page would show them, unsaved changes included.
pub(crate) fn project_facts(
    session: &DesktopSession,
    project: &ProjectFace,
    cx: &App,
) -> ProjectFacts {
    let facts = |draft: &ProjectSettingsDraft| ProjectFacts {
        icon: icon_picker::mode_label(draft.mode),
        folders: folders::count_text(draft),
        archived: draft.archived,
    };
    if let Some(unsaved) = draft::unsaved_draft(session.entity_id, &project.id, cx) {
        return facts(unsaved);
    }
    let mut stored = ProjectSettingsDraft::default();
    draft::hydrate_draft(
        &mut stored,
        &project.id,
        &project.name,
        project.revision,
        project.settings.as_ref(),
    );
    facts(&stored)
}
