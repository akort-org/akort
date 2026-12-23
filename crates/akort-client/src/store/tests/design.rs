use std::sync::Arc;

use parking_lot::Mutex;

use super::helpers::{model_request, reference, seed};
use crate::client::Rpc;
use crate::command::Command;
use crate::outbox::{DeviceScope, DeviceStorage, LocalBatch, MemoryDeviceStorage, PendingIntent};
use crate::store::{AkortStore, MAX_DESIGN_ARTIFACT_ROW_BYTES, StoreSnapshot};
use crate::v1;
use crate::v1::event::Change;

pub(super) fn decision_only_gate(state: v1::DesignGateState) -> v1::DesignGate {
    v1::DesignGate {
        target: Some(v1::Target {
            entity_id: Some("n".into()),
            node_id: Some("n".into()),
            ..Default::default()
        }),
        state: Some(state as i32),
        reason: Some("owner waiver".into()),
        artifact: Some(v1::DesignArtifact {
            r#ref: reference("design_artifact", "n@gate", 0),
            node_id: "n".into(),
            source: None,
            content_digest: String::new(),
            revision: 7,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn f727_artifact_free_waivers_and_revisions_are_admitted_with_their_gate_revision() {
    let mut view = StoreSnapshot::default();
    for state in [v1::DesignGateState::Waived, v1::DesignGateState::Revise] {
        view.apply_design_gate(decision_only_gate(state)).unwrap();
        let gate = view.design_gate("n").expect("gate admitted");
        assert_eq!(gate.artifact.as_ref().map(|a| a.revision), Some(7));
    }
    assert!(
        view.design_artifacts.is_empty(),
        "sourceless artifacts never cache"
    );
    assert!(
        view.apply_design_artifact(
            decision_only_gate(v1::DesignGateState::Waived)
                .artifact
                .unwrap()
        )
        .is_err(),
        "standalone sourceless artifacts stay refused"
    );
    let mut pending = decision_only_gate(v1::DesignGateState::Pending);
    assert!(
        view.apply_design_gate(pending.clone()).is_err(),
        "only decisions skip the source"
    );
    pending.state = Some(v1::DesignGateState::Waived as i32);
    if let Some(a) = pending.artifact.as_mut() {
        a.content_digest = "b".repeat(64);
    }
    assert!(
        view.apply_design_gate(pending).is_err(),
        "a digest needs a source"
    );
    let mut nodeless = decision_only_gate(v1::DesignGateState::Waived);
    if let Some(a) = nodeless.artifact.as_mut() {
        a.node_id.clear();
    }
    assert!(view.apply_design_gate(nodeless).is_err());
    let mut oversized = decision_only_gate(v1::DesignGateState::Waived);
    if let Some(a) = oversized.artifact.as_mut() {
        a.plan_id = "p".repeat(MAX_DESIGN_ARTIFACT_ROW_BYTES);
    }
    assert!(view.apply_design_gate(oversized).is_err());
    let mut long_reason = decision_only_gate(v1::DesignGateState::Waived);
    long_reason.reason = Some("r".repeat(akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES + 1));
    assert!(view.apply_design_gate(long_reason).is_err());
    let mut bad_state = decision_only_gate(v1::DesignGateState::Waived);
    bad_state.state = Some(99);
    assert!(view.apply_design_gate(bad_state).is_err());
}

#[test]
fn f728_model_approvals_without_a_primary_model_are_admitted() {
    let mut view = StoreSnapshot::default();
    let mut request = model_request("m");
    if let Some(v1::owner_request::Body::ModelApproval(body)) = request.body.as_mut() {
        body.primary_model.clear();
    }
    view.try_apply_change(Change::OwnerRequest(request.clone()))
        .unwrap();
    assert_eq!(view.open_model_approvals().len(), 1);
    if let Some(v1::owner_request::Body::ModelApproval(body)) = request.body.as_mut() {
        body.role_key.clear();
    }
    assert!(
        view.try_apply_change(Change::OwnerRequest(request))
            .is_err()
    );
}

#[derive(Default)]
struct CapturingStorage {
    memory: MemoryDeviceStorage,
    intents: Mutex<Vec<PendingIntent>>,
}

impl DeviceStorage for CapturingStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<crate::outbox::LocalState> {
        self.memory.load(scope)
    }
    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        self.intents
            .lock()
            .extend(batch.put_intents.iter().cloned());
        self.memory.commit(batch)
    }
}

#[tokio::test]
async fn f709_design_decisions_guard_the_reviewed_structural_revision() {
    let (client, _) = crate::shadow::ShadowBackend::atlas();
    let storage = Arc::new(CapturingStorage::default());
    let store = AkortStore::with_storage(
        Arc::new(client),
        DeviceScope {
            environment_id: "env-local".into(),
            principal_id: "owner".into(),
            device_id: "dev".into(),
        },
        storage.clone(),
    );
    seed(&store, |view| {
        Arc::make_mut(&mut view.plan_nodes).insert(
            "n".into(),
            v1::PlanNode {
                id: "n".into(),
                structural_revision: 9,
                ..Default::default()
            },
        );
    });
    let _ = store.approve_design("n", 3, 1, &"b".repeat(64)).await;
    let _ = store.revise_design("n", 4, 1, "tighten").await;
    let _ = store.waive_design_gate("n", 5, "accepted").await;
    let sent: Vec<(String, u64)> = storage
        .intents
        .lock()
        .iter()
        .map(|intent| {
            let command = Command::decode(&intent.method, &intent.payload).unwrap();
            let meta = command.meta().unwrap();
            let target = meta.target.clone().unwrap();
            assert_eq!(target.node_id.as_deref(), Some("n"));
            assert_eq!(target.entity_id.as_deref(), Some("n"));
            (intent.method.clone(), meta.expected_revision)
        })
        .collect();
    assert_eq!(
        sent,
        [
            ("approve_design".to_owned(), 3),
            ("revise_design".to_owned(), 4),
            ("waive_design_gate".to_owned(), 5)
        ],
        "the reviewed revision, never the cached structural_revision 9"
    );
}
