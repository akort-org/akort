//! Steering a queued item and uploading artifacts.

use akort_client::Rpc;
use gpui::Context;

use super::{AgentTarget, DesktopSession, failures::Failure};
use crate::v1;

impl DesktopSession {
    pub fn steer_queue_item(
        &mut self,
        target: &AgentTarget,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(turn) = self.current_turn(&target.thread_id) else {
            self.report_failure(Failure::input("steer: no active turn").with_toast(), cx);
            return;
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let rpc = self.store.steer_agent(
            &target.agent_id,
            &turn,
            method,
            None,
            Some(item_id.to_owned()),
        );
        self.run_receipt_with_toast(
            "steer queued item",
            rpc,
            Some("Promoted queued item to steer"),
            cx,
            |_, _, _| {},
        );
    }

    /// Uploads raw artifact bytes for a view to attach; upload responses never enter the snapshot.
    pub fn upload_artifact(
        &self,
        media_type: &str,
        filename: &str,
        data: Vec<u8>,
        thread_id: Option<String>,
        mission_id: Option<String>,
    ) -> Rpc<v1::UploadArtifactResponse> {
        self.store
            .upload_artifact(media_type, filename, data, thread_id, mission_id)
    }
}
