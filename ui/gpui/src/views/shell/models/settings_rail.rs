//! What the sidebar draws while Settings is open.

use std::cell::RefCell;
use std::sync::Arc;

use gpui::App;

use akort_ui_session::favicon_cache::FaviconCache;
use akort_ui_session::project_index::{ProjectFace, ProjectIndex, project_index};
use akort_ui_session::session::{DesktopSession, SettingsPage};
use akort_ui_settings::settings::page::{ADVANCED, EVERYDAY, has_unsaved};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SettingsRailModel {
    /// The name of what leaving Settings returns to.
    pub(crate) return_to: String,
    pub(crate) query: String,
    /// The highlighted row; `None` while results replace the page.
    pub(crate) active: Option<SettingsPage>,
    pub(crate) projects: Vec<Arc<ProjectFace>>,
    /// Rows whose page holds edits the host has not stored.
    pub(crate) unsaved: Vec<SettingsPage>,
    /// Icons load after the rows are drawn; a loaded one changes this.
    icons: u64,
}

type Faces = (Arc<ProjectIndex>, Option<String>, Vec<Arc<ProjectFace>>);

/// The listed projects, built again only when the projects or the open one change.
#[derive(Default)]
pub(crate) struct ProjectFaces(RefCell<Option<Faces>>);

impl ProjectFaces {
    fn get(&self, session: &DesktopSession) -> Vec<Arc<ProjectFace>> {
        let index = project_index(session);
        let open = match &session.settings_page {
            SettingsPage::Project(id) => Some(id.clone()),
            _ => None,
        };
        let mut kept = self.0.borrow_mut();
        if let Some((of, shown, faces)) = &*kept
            && Arc::ptr_eq(of, &index)
            && *shown == open
        {
            return faces.clone();
        }
        let is_open = |id: &str| open.as_deref() == Some(id);
        let active = index
            .active
            .iter()
            .filter(|g| g.recorded || is_open(&g.project.id));
        let archived = index.archived.iter().filter(|g| is_open(&g.project.id));
        let faces: Vec<_> = active
            .chain(archived)
            .map(|group| Arc::clone(&group.project))
            .collect();
        *kept = Some((index, open, faces.clone()));
        faces
    }
}

impl SettingsRailModel {
    /// `None` while Settings is closed.
    pub(crate) fn of(session: &DesktopSession, faces: &ProjectFaces, cx: &App) -> Option<Self> {
        if !session.settings_open {
            return None;
        }
        let projects = faces.get(session);
        let unsaved = EVERYDAY
            .into_iter()
            .chain(ADVANCED)
            .map(|(page, _)| page)
            .chain(projects.iter().map(|p| SettingsPage::Project(p.id.clone())))
            .filter(|page| has_unsaved(session, page, cx))
            .collect();
        Some(Self {
            return_to: session.settings_return_name(),
            query: session.settings_query.clone(),
            active: (!session.settings_searching()).then(|| session.settings_page.section()),
            projects,
            unsaved,
            icons: cx
                .try_global::<FaviconCache>()
                .map_or(0, FaviconCache::revision),
        })
    }
}
