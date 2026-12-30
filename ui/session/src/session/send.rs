//! Steering a queued item, stopping thread turns and uploading artifacts.

use akort_client::{Command, Rpc};
use gpui::Context;

use super::{AgentTarget, DesktopSession, agent};
use crate::v1;

impl DesktopSession {
    pub fn steer_queue_item(
        &mut self,
        target: &AgentTarget,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(turn) = self.current_turn(&target.thread_id) else {
            self.fail("steer: no active turn", cx);
            self.push_error_toast("steer: no active turn", None, cx);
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

    pub fn stop_thread(
        &mut self,
        target: &AgentTarget,
        stop_subtree: bool,
        cx: &mut Context<Self>,
    ) {
        if stop_subtree {
            let agent_ref = self.agent(&target.agent_id).and_then(|a| a.r#ref.clone());
            let request = agent::build_stop_subtree_request(&self.store, target, agent_ref);
            let rpc = self.store.submit(Command::StopSubtree(request));
            self.run_receipt("stop subtree", rpc, cx, |_, _, _| {});
            return;
        }
        let turn = self.current_turn(&target.thread_id).unwrap_or_default();
        let rpc = self.store.stop_agent(&target.agent_id, &turn);
        self.run_receipt("stop", rpc, cx, |_, _, _| {});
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
