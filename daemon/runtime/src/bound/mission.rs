use akort_daemon_mission::mission::rotation::apply_rotation_in_tx;
use akort_proto::v1;
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::issue_status;

pub(crate) async fn admit_create_mission(
    daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &v1::CreateMissionRequest,
) -> Option<std::sync::Arc<akort_daemon_mission::harness::workspace::WorkspaceResolver>> {
    daemon.workspaces().cloned()
}

impl AkortDaemon {
    /// Applies a Pending rotation intent once the turn settled (harness hook H3).
    pub async fn apply_rotation(&self, agent_id: &str, rotation_gen: u64) -> Result<(), Status> {
        let agent = agent_id.to_owned();
        self.host(move |tx| apply_rotation_in_tx(tx, &agent, rotation_gen))
            .await?
            .map(|_| ())
            .map_err(issue_status)
    }
}
