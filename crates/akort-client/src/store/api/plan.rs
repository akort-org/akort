use std::sync::Arc;

use crate::client::Rpc;
use crate::command::Command;
use crate::store::bounded::{check_row, remove_row, rrev};
use crate::store::{AkortStore, INLINE_COMPACT_SELECTION, Inner, PendingPreview};
use crate::{ClientError, staging, v1};

impl AkortStore {
    pub fn run_ready(&self, mission_id: &str, node_ids: Vec<String>) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let mission_id = mission_id.to_owned();
        Box::pin(async move {
            let target = store.mission_target(&mission_id);
            let selection_ref = if node_ids.is_empty() {
                None
            } else {
                let snapshot = store.snapshot();
                let selection: Vec<v1::NodeRevisionPrecondition> = node_ids
                    .into_iter()
                    .map(|node_id| {
                        let expected_revision =
                            snapshot.plan_nodes.get(&node_id).map_or(0, |n| n.revision);
                        v1::NodeRevisionPrecondition {
                            node_id,
                            expected_revision,
                        }
                    })
                    .collect();
                Some(
                    store
                        .stage_for(
                            v1::StagePurpose::RunSelection,
                            target.clone(),
                            staging::encode_rows(&selection),
                        )
                        .await?,
                )
            };
            let request = v1::RunReadyRequest {
                meta: store.meta(target, store.mission_revision(&mission_id)),
                selection_ref,
            };
            store.submit(Command::RunReady(request)).await
        })
    }

    pub fn triage_finding(
        &self,
        finding_id: &str,
        disposition: v1::TriageDisposition,
        reason: Option<String>,
        prerequisite: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        let snapshot = self.snapshot();
        let finding = snapshot.findings.get(finding_id);
        let target = v1::Target {
            entity_id: Some(finding_id.to_owned()),
            node_id: finding.map(|f| f.lane_id.clone()),
            ..self.target()
        };
        let request = v1::TriageFindingRequest {
            meta: self.meta(target, finding.map_or(0, |f| rrev(&f.r#ref))),
            disposition: Some(disposition as i32),
            reason,
            revisit_when: None,
            assignee: None,
            prerequisite,
        };
        let preview = PendingPreview::Triage {
            finding_id: finding_id.to_owned(),
            disposition,
        };
        Inner::submit(self.inner.clone(), Command::TriageFinding(request), preview)
    }

    fn node_target(&self, node_id: &str) -> (v1::Target, u64) {
        let revision = self
            .snapshot()
            .plan_nodes
            .get(node_id)
            .map_or(0, |n| n.revision);
        (
            v1::Target {
                node_id: Some(node_id.to_owned()),
                ..self.target()
            },
            revision,
        )
    }

    pub fn review_submit(
        &self,
        node_id: &str,
        reviewed_sha: &str,
        review_slot_id: &str,
        verdict: v1::ReviewVerdict,
    ) -> Rpc<v1::Receipt> {
        let generation = self
            .snapshot()
            .plan_nodes
            .get(node_id)
            .map_or(0, |n| n.review_generation);
        let (target, revision) = self.node_target(node_id);
        let request = v1::ReviewSubmitRequest {
            meta: self.meta(target, revision),
            reviewed_sha: reviewed_sha.to_owned(),
            review_slot_id: review_slot_id.to_owned(),
            review_generation: generation,
            review_round: 0,
            verdict: Some(verdict),
        };
        self.submit(Command::ReviewSubmit(request))
    }

    pub fn mark_done(&self, node_id: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        self.submit(Command::MarkDone(v1::MarkDoneRequest {
            meta: self.meta(target, revision),
            attestation: None,
        }))
    }

    pub fn land_lane(&self, node_id: &str, head_sha: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        let request = v1::LandLaneRequest {
            meta: self.meta(target, revision),
            head_sha: head_sha.to_owned(),
            attestation_ref: None,
        };
        self.submit(Command::LandLane(request))
    }

    /// Compacts `selection`; more than `INLINE_COMPACT_SELECTION` rows go through a staged manifest.
    pub fn compact_plan(
        &self,
        milestone_id: &str,
        selection: Vec<v1::NodeRevisionPrecondition>,
    ) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let milestone_id = milestone_id.to_owned();
        Box::pin(async move {
            let target = v1::Target {
                entity_id: Some(milestone_id.clone()),
                ..store.target()
            };
            let (selection, selection_ref) = if selection.len() > INLINE_COMPACT_SELECTION {
                let staged = store
                    .stage_for(
                        v1::StagePurpose::PlanCompactSelection,
                        target.clone(),
                        staging::encode_rows(&selection),
                    )
                    .await?;
                (Vec::new(), Some(staged))
            } else {
                (selection, None)
            };
            let request = v1::CompactPlanRequest {
                meta: store.meta(target, 0),
                milestone_id,
                selection,
                selection_ref,
            };
            store.submit(Command::CompactPlan(request)).await
        })
    }

    /// Fetches the lane gate and caches it until a plan, finding or PR change invalidates it.
    pub fn lane_gate(&self, node_id: &str) -> Rpc<v1::LaneGate> {
        let inner = self.inner.clone();
        let (target, _) = self.node_target(node_id);
        let node_id = node_id.to_owned();
        Box::pin(async move {
            let gate = inner.client.get_lane_gate(target).await?;
            let mut state = inner.state.lock();
            Arc::make_mut(&mut state.view.lane_gates).insert(node_id, gate.clone());
            inner.publish(&mut state);
            Ok(gate)
        })
    }

    /// Fetches a lane inspection and caches its gate and adoption; an inspection without an adoption evicts the cached one.
    pub fn lane_inspection(&self, node_id: &str) -> Rpc<v1::LaneInspection> {
        let inner = self.inner.clone();
        let (target, _) = self.node_target(node_id);
        let node_id = node_id.to_owned();
        Box::pin(async move {
            let generation = inner.state.lock().begin_refresh();
            let inspection = inner.client.lane_inspect(target).await?;
            let checked = inspection.adoption.as_ref().map_or(Ok(()), check_row);
            inner.reduce_fresh(
                &format!("lane_inspection:{node_id}"),
                generation,
                checked,
                |view| {
                    match inspection.adoption.clone() {
                        Some(adoption) => view.apply_plan_adoption(adoption)?,
                        None => remove_row(&mut view.plan_adoptions, node_id.as_str()),
                    }
                    if let Some(gate) = inspection.gate.clone() {
                        Arc::make_mut(&mut view.lane_gates).insert(node_id, gate);
                    }
                    Ok(())
                },
            )?;
            Ok(inspection)
        })
    }

    pub fn adopt_agent(&self, node_id: &str, agent_id: &str) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        self.submit_built(Command::adopt_agent(self.meta(target, revision), agent_id))
    }

    /// Patches a lead's scope ledger, addressed by mission and agent; an empty `mission_id` falls back to the cached agent's.
    pub fn update_scope(
        &self,
        agent_id: &str,
        mission_id: &str,
        expected_revision: u64,
        patch: v1::LeadScopePatch,
    ) -> Rpc<v1::Receipt> {
        let mission_id = match mission_id {
            "" => self.snapshot().agent_mission(agent_id).unwrap_or_default(),
            mission_id => mission_id.to_owned(),
        };
        if mission_id.is_empty() {
            return Box::pin(async {
                Err(ClientError::InvalidArgument(
                    "update_scope requires mission_id".into(),
                ))
            });
        }
        let target = v1::Target {
            mission_id: Some(mission_id),
            ..self.agent_target(agent_id)
        };
        self.submit_built(Command::update_scope(
            self.meta(target, expected_revision),
            expected_revision,
            patch,
        ))
    }

    pub fn open_wave(
        &self,
        parent_id: &str,
        wave_id: &str,
        rule: Option<v1::WaveRule>,
        expected_count: Option<u64>,
        failure_policy: Option<v1::WaveFailurePolicy>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::open_wave(
            self.meta(self.agent_target(parent_id), 0),
            wave_id,
            parent_id,
            rule,
            expected_count,
            failure_policy,
        ))
    }

    pub fn seal_wave(&self, wave_id: &str, expected_generation: u64) -> Rpc<v1::Receipt> {
        let target = v1::Target {
            entity_id: Some(wave_id.to_owned()),
            ..self.target()
        };
        self.submit_built(Command::seal_wave(
            self.meta(target, 0),
            wave_id,
            expected_generation,
        ))
    }

    pub fn notify_watcher_parent(
        &self,
        watcher_id: &str,
        watcher_generation: u64,
        trigger_key: &str,
        notification_idempotency_key: &str,
        result_ref: Option<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::notify_watcher_parent(
            self.meta(self.target(), 0),
            watcher_id,
            watcher_generation,
            trigger_key,
            notification_idempotency_key,
            result_ref,
        ))
    }

    pub fn declare_resource(&self, resource_key: &str, capacity: u32) -> Rpc<v1::Receipt> {
        self.submit_built(Command::declare_resource(
            self.meta(self.target(), 0),
            resource_key,
            capacity,
        ))
    }

    pub fn mark_done_with_attestation(
        &self,
        node_id: &str,
        attestation: v1::LaneAttestation,
    ) -> Rpc<v1::Receipt> {
        let (target, revision) = self.node_target(node_id);
        self.submit_built(Command::mark_done_with_attestation(
            self.meta(target, revision),
            attestation,
        ))
    }
}
