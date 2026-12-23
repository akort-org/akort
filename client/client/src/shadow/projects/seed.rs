//! Project folders the demo shows without having them on disk.

use super::PROJECTS_KIND;
use crate::shadow::world::{World, ref_rev};
use crate::v1;
use crate::v1::event::Change;

/// False when the demo has no such project.
pub(in crate::shadow) fn seed_tracked_folders(
    w: &mut World,
    project_id: &str,
    folders: &[(&str, &str)],
) -> bool {
    let Some(mut project) = w.projects.get(project_id).cloned() else {
        return false;
    };
    let settings = project.settings.get_or_insert_default();
    settings.tracked_folders = folders
        .iter()
        .map(|(name, path)| v1::TrackedFolder {
            name: (*name).to_owned(),
            path: (*path).to_owned(),
        })
        .collect();
    let revision = ref_rev(&project.r#ref) + 1;
    project.r#ref = Some(w.r(PROJECTS_KIND, project_id, revision));
    w.projects.insert(project_id.to_owned(), project.clone());
    w.emit(Change::Project(project));
    true
}
