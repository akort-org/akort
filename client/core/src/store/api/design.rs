use crate::client::Rpc;
use crate::command::Command;
use crate::store::bounded::check_row;
use crate::store::validate::require_text;
use crate::store::{AkortStore, DesignGatesRead};
use crate::v1;

impl AkortStore {
    /// Design RPCs need `node_id` and an agreeing `entity_id`; the gate guards the node's structural revision.
    pub(in crate::store) fn design_target(&self, node_id: &str) -> (v1::Target, u64) {
        let revision = self
            .snapshot()
            .plan_nodes
            .get(node_id)
            .map_or(0, |n| n.structural_revision);
        (self.design_node_target(node_id), revision)
    }

    fn design_node_target(&self, node_id: &str) -> v1::Target {
        v1::Target {
            node_id: Some(node_id.to_owned()),
            entity_id: Some(node_id.to_owned()),
            ..self.target()
        }
    }

    /// Fetches a node's design gate and caches it with its lightweight artifact metadata.
    pub fn design_gate(&self, node_id: &str) -> Rpc<v1::DesignGate> {
        let inner = self.inner.clone();
        let target = self.design_node_target(node_id);
        let key = format!("design_gate:{node_id}");
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let gate = inner.client.get_design_gate(target).await?;
            inner.reduce_fresh(&key, generation, check_row(&gate), |view| {
                view.apply_design_gate(gate.clone())
            })?;
            Ok(gate)
        })
    }

    /// Lists the design gates of a mission and publishes them all at once; rows that are not current are left as they were and reported `stale`.
    pub fn design_gates(&self, mission_id: &str) -> Rpc<DesignGatesRead> {
        let inner = self.inner.clone();
        let target = v1::Target {
            mission_id: Some(mission_id.to_owned()),
            ..self.target()
        };
        let asked = require_text("mission_id", mission_id);
        let mission_id = mission_id.to_owned();
        Box::pin(async move {
            asked?;
            inner.read_design_gates(&mission_id, target).await
        })
    }

    pub fn attach_design_path(
        &self,
        node_id: &str,
        path: &str,
        content_digest: &str,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.design_target(node_id);
        self.submit_built(Command::attach_design_path(
            self.meta(target, revision),
            path,
            content_digest,
        ))
    }

    pub fn attach_design_external(
        &self,
        node_id: &str,
        external_ref: &str,
        content_digest: &str,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.design_target(node_id);
        self.submit_built(Command::attach_design_external(
            self.meta(target, revision),
            external_ref,
            content_digest,
        ))
    }

    /// Owner decisions guard the structural revision the owner reviewed, never whatever the cache holds at submit time.
    pub fn approve_design(
        &self,
        node_id: &str,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        content_digest: &str,
    ) -> Rpc<v1::Receipt> {
        let target = self.design_node_target(node_id);
        self.submit_built(Command::approve_design(
            self.meta(target, reviewed_structural_revision),
            artifact_revision,
            content_digest,
        ))
    }

    pub fn revise_design(
        &self,
        node_id: &str,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        feedback: &str,
    ) -> Rpc<v1::Receipt> {
        let target = self.design_node_target(node_id);
        self.submit_built(Command::revise_design(
            self.meta(target, reviewed_structural_revision),
            artifact_revision,
            feedback,
        ))
    }

    pub fn waive_design_gate(
        &self,
        node_id: &str,
        reviewed_structural_revision: u64,
        reason: &str,
    ) -> Rpc<v1::Receipt> {
        let target = self.design_node_target(node_id);
        self.submit_built(Command::waive_design_gate(
            self.meta(target, reviewed_structural_revision),
            reason,
        ))
    }
}
