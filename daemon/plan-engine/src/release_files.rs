use crate::mesh::interlock::lane_settled;
use crate::storage::{Decision, Tx};
use crate::{plan_engine, v1};

/// The `ReleaseFilesRequest` route (`daemon.rs:413`): both S8 guards, then the unchanged release.
#[doc(hidden)]
pub fn guarded_release_files(tx: &mut Tx, request: &v1::ReleaseFilesRequest) -> Decision {
    let grant_id = request.grant_ref.as_ref().map(|grant| grant.id.as_str());
    let lane = tx
        .rows::<v1::FileLock>()
        .values()
        .find(|lock| lock.grant_ref.as_ref().map(|grant| grant.id.as_str()) == grant_id)
        .map(|lock| lock.holder_lane_id.clone());
    if let Some(lane) = lane {
        lane_settled(tx, &lane)?;
    }
    plan_engine::release_files(tx, request)
}
