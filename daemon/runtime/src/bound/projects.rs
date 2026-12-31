use akort_daemon_workspace::projects::{AdmittedProjectFolders, admit_tracked_folders};
use akort_proto::v1;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{Rejection, invalid, unsupported};

async fn admit_folders_off_writer(
    daemon: &AkortDaemon,
    folders: Vec<v1::TrackedFolder>,
) -> Result<Option<Vec<v1::TrackedFolder>>, Rejection> {
    let state_dir = daemon.state_dir().to_path_buf();
    match tokio::task::spawn_blocking(move || admit_tracked_folders(&state_dir, &folders)).await {
        Ok(Ok(admitted)) => Ok(Some(admitted)),
        Ok(Err(_)) => Err(invalid()),
        Err(_) => Err(unsupported()),
    }
}

pub async fn admit_upsert_project(
    daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::UpsertProjectRequest,
) -> AdmittedProjectFolders {
    let folders = match req.settings.as_ref() {
        Some(settings) => admit_folders_off_writer(daemon, settings.tracked_folders.clone()).await,
        None => Ok(None),
    };
    AdmittedProjectFolders {
        folders,
        resources: daemon.resources().cloned(),
    }
}

pub async fn admit_update_project(
    daemon: &AkortDaemon,
    _actor: &Actor,
    req: &v1::UpdateProjectRequest,
) -> AdmittedProjectFolders {
    let folders = if req.set_tracked_folders {
        admit_folders_off_writer(daemon, req.tracked_folders.clone()).await
    } else {
        Ok(None)
    };
    AdmittedProjectFolders {
        folders,
        resources: daemon.resources().cloned(),
    }
}
