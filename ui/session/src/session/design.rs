//! Design previews, the design gate and its artifacts.

use akort_client::Rpc;
use gpui::Context;

use super::{AgentTarget, DesktopSession, build_design_artifact_target};
use crate::v1;

impl DesktopSession {
    pub fn build_preview_target_for_agent(
        &self,
        target: Option<&AgentTarget>,
    ) -> (v1::Target, String) {
        let environment_id = if !self.snapshot.environment_id.trim().is_empty() {
            self.snapshot.environment_id.clone()
        } else {
            self.store.scope().environment_id.clone()
        };
        if let Some(agent_target) = target {
            let mission_id = (!agent_target.mission_id.trim().is_empty())
                .then(|| agent_target.mission_id.trim().to_owned())
                .or_else(|| {
                    let agent_id = agent_target.agent_id.trim();
                    if agent_id.is_empty() {
                        return None;
                    }
                    self.snapshot
                        .agent_mission(agent_id)
                        .or_else(|| self.store.snapshot().agent_mission(agent_id))
                });
            let project_id = mission_id.as_deref().and_then(|mid| {
                self.snapshot
                    .missions
                    .get(mid)
                    .map(|m| m.project_id.trim().to_owned())
                    .filter(|id| !id.is_empty())
                    .or_else(|| {
                        self.store
                            .snapshot()
                            .missions
                            .get(mid)
                            .map(|m| m.project_id.trim().to_owned())
                            .filter(|id| !id.is_empty())
                    })
            });
            let resolved_project_id = project_id.clone().unwrap_or_default();
            let proto_target = v1::Target {
                environment_id,
                project_id,
                mission_id,
                entity_id: (!agent_target.agent_id.trim().is_empty())
                    .then(|| agent_target.agent_id.trim().to_owned()),
                thread_id: (!agent_target.thread_id.trim().is_empty())
                    .then(|| agent_target.thread_id.trim().to_owned()),
                ..Default::default()
            };
            return (proto_target, resolved_project_id);
        }
        let mission_id =
            (!self.active_mission_id.trim().is_empty()).then(|| self.active_mission_id.clone());
        let project_id = self.active_project_id();
        let resolved_project_id = project_id.clone().unwrap_or_default();
        let proto_target = v1::Target {
            environment_id,
            project_id,
            mission_id,
            ..Default::default()
        };
        (proto_target, resolved_project_id)
    }

    pub fn build_preview_target(&self) -> v1::Target {
        self.build_preview_target_for_agent(None).0
    }

    pub fn render_design_preview(
        &self,
        req: v1::RenderDesignPreviewRequest,
    ) -> Rpc<v1::RenderDesignPreviewResponse> {
        self.store.client().render_design_preview(req)
    }

    pub fn design_gate(&self, node_id: &str) -> Option<&v1::DesignGate> {
        self.snapshot.design_gate(node_id)
    }

    pub fn design_artifact(&self, artifact_id: &str) -> Option<&v1::DesignArtifact> {
        self.snapshot.design_artifact(artifact_id)
    }

    pub fn design_artifacts_for_node(&self, node_id: &str) -> Vec<&v1::DesignArtifact> {
        self.snapshot.design_artifacts_for_node(node_id)
    }

    // ---- Wave 4 design gate & inspector ----------------------------------

    pub fn refresh_design_gate(&mut self, node_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.design_gate(node_id);
        self.run("refresh design gate", rpc, cx, |_, _, _| {});
    }

    /// Streams artifact bytes for a view to consume; bytes never enter the snapshot.
    pub fn fetch_artifact(
        &self,
        target: v1::Target,
        artifact_id: &str,
        expected_sha256: &str,
    ) -> Rpc<akort_client::ArtifactStream> {
        self.store
            .fetch_artifact(target, artifact_id, expected_sha256, 0)
    }

    pub fn fetch_design_artifact(
        &self,
        node_id: &str,
        artifact_id: &str,
        expected_sha256: &str,
    ) -> Rpc<akort_client::ArtifactStream> {
        let target = build_design_artifact_target(
            &self.snapshot,
            &self.store.scope().environment_id,
            &self.active_mission_id,
            node_id,
        );
        self.fetch_artifact(target, artifact_id, expected_sha256)
    }

    fn run_design_receipt(
        &mut self,
        label: &'static str,
        node_id: &str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        let node_id = node_id.to_owned();
        self.run_receipt(label, rpc, cx, move |s, _, cx| {
            s.refresh_design_gate(&node_id, cx);
            let mission_id = s
                .snapshot
                .design_gate_needs
                .get(&node_id)
                .map(|need| need.mission_id.as_str())
                .or_else(|| {
                    s.snapshot
                        .design_gate(&node_id)
                        .and_then(|gate| gate.target.as_ref())
                        .and_then(|target| target.mission_id.as_deref())
                })
                .filter(|id| !id.is_empty())
                .unwrap_or(s.active_mission_id.as_str())
                .to_owned();
            if !mission_id.is_empty() {
                crate::design_gates::reload(&mission_id, cx);
            }
        });
    }

    pub fn attach_design_path(
        &mut self,
        node_id: &str,
        path: &str,
        content_digest: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.attach_design_path(node_id, path, content_digest);
        self.run_design_receipt("attach design", node_id, rpc, cx);
    }

    pub fn attach_design_external(
        &mut self,
        node_id: &str,
        external_ref: &str,
        content_digest: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .attach_design_external(node_id, external_ref, content_digest);
        self.run_design_receipt("attach design", node_id, rpc, cx);
    }

    pub fn approve_design(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        content_digest: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.approve_design(
            node_id,
            reviewed_structural_revision,
            artifact_revision,
            content_digest,
        );
        self.run_design_receipt("approve design", node_id, rpc, cx);
    }

    pub fn revise_design(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        feedback: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.revise_design(
            node_id,
            reviewed_structural_revision,
            artifact_revision,
            feedback,
        );
        self.run_design_receipt("revise design", node_id, rpc, cx);
    }

    pub fn waive_design(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .waive_design_gate(node_id, reviewed_structural_revision, reason);
        self.run_design_receipt("waive design gate", node_id, rpc, cx);
    }

    /// The daemon revokes a waiver through `ReviseDesign` aimed at the waiver's revision.
    pub fn revoke_design_waiver(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        waiver_revision: u64,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.revise_design(
            node_id,
            reviewed_structural_revision,
            waiver_revision,
            reason,
        );
        self.run_design_receipt("revoke design waiver", node_id, rpc, cx);
    }
}
