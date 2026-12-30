use super::*;
use crate::ShadowBackend;
use crate::atlas::{AGENT_COORDINATOR, ENV_STUDIO, MISSION_LIVE};

const MODES: [Option<v1::SendDeliveryMode>; 5] = [
    None,
    Some(v1::SendDeliveryMode::Auto),
    Some(v1::SendDeliveryMode::Queue),
    Some(v1::SendDeliveryMode::Steer),
    Some(v1::SendDeliveryMode::Restart),
];

fn meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(target),
        expected_revision,
        device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
    })
}

fn send_request(
    mode: Option<v1::SendDeliveryMode>,
    owner_epoch: u64,
    expected_revision: u64,
) -> v1::SendRequest {
    v1::SendRequest {
        meta: meta(
            v1::Target {
                mission_id: Some(MISSION_LIVE.into()),
                entity_id: Some(AGENT_COORDINATOR.into()),
                owner_epoch,
                ..Default::default()
            },
            expected_revision,
        ),
        message_ref: Some(v1::Ref {
            kind: "message".into(),
            id: "body-queue-001".into(),
            ..Default::default()
        }),
        delivery_mode: mode.map(|mode| mode as i32),
        ..Default::default()
    }
}

fn assert_conflict(receipt: &v1::Receipt, current: u64, context: &str) {
    let issue = receipt
        .issue
        .as_ref()
        .expect("a rejection carries an issue");
    assert_eq!(
        (receipt.phase, issue.code, issue.current_revision),
        (
            Some(v1::ReceiptPhase::Rejected as i32),
            Some(v1::IssueCode::RevisionConflict as i32),
            Some(current)
        ),
        "{context}"
    );
}

#[test]
fn a_stale_owner_epoch_is_rejected_on_every_mode_before_any_change() {
    let (backend, _controls) = ShadowBackend::atlas();
    let shared = &backend.shared;
    let (queued, spoken) = {
        let mut w = shared.world.lock();
        let rec = w.missions.get_mut(MISSION_LIVE).unwrap();
        (rec.owner_epoch, rec.mission.owner_epoch) = (2, 2);
        (w.queue.len(), w.transcript.len())
    };
    for mode in MODES {
        let receipt = shared.send(send_request(mode, 1, 0)).unwrap();
        assert_conflict(&receipt, 2, &format!("{mode:?}"));
    }
    let w = shared.world.lock();
    assert_eq!((w.queue.len(), w.transcript.len()), (queued, spoken));
}

#[test]
fn a_matching_owner_epoch_queues_although_the_agent_revision_moved() {
    let (backend, _controls) = ShadowBackend::atlas();
    let shared = &backend.shared;
    bump(
        &mut shared
            .world
            .lock()
            .agents
            .get_mut(AGENT_COORDINATOR)
            .unwrap()
            .agent
            .r#ref,
    );
    let receipt = shared
        .send(send_request(Some(v1::SendDeliveryMode::Queue), 1, 0))
        .unwrap();
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let id = receipt.result.expect("the queue item").id;
    let w = shared.world.lock();
    assert_eq!(w.queue[&id].text_preview, "Add a fallback marker test");
    assert!(w.queued_send_meta.contains_key(&id));
}

#[test]
fn a_stale_expected_revision_is_rejected_on_every_mode_and_the_current_one_queues() {
    let (backend, _controls) = ShadowBackend::atlas();
    let shared = &backend.shared;
    let current = ref_rev(&shared.world.lock().agents[AGENT_COORDINATOR].agent.r#ref);
    for mode in MODES {
        let receipt = shared.send(send_request(mode, 0, current + 1)).unwrap();
        assert_conflict(&receipt, current, &format!("{mode:?}"));
    }
    let receipt = shared
        .send(send_request(Some(v1::SendDeliveryMode::Queue), 0, current))
        .unwrap();
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[test]
fn a_queued_send_keeps_its_attachments() {
    let (backend, _controls) = ShadowBackend::atlas();
    let shared = &backend.shared;
    let artifact = {
        let mut w = shared.world.lock();
        let artifact = w.artifacts.values().next().cloned().unwrap();
        let id = "artifact-note".to_owned();
        let r = w.r("artifacts", &id, 1);
        w.artifacts.insert(
            id,
            v1::Artifact {
                r#ref: Some(r.clone()),
                media_type: "text/plain".into(),
                digest: format!("sha256:{}", "a".repeat(64)),
                size_bytes: 4,
                ..artifact
            },
        );
        r
    };
    let mut request = send_request(Some(v1::SendDeliveryMode::Queue), 0, 0);
    request.attachment_refs = vec![artifact.clone()];
    let receipt = shared.send(request).unwrap();
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let id = receipt.result.expect("the queue item").id;
    let w = shared.world.lock();
    let attached: Vec<&str> = w.queued_send_meta[&id]
        .attachments
        .iter()
        .map(|attachment| attachment.id.as_str())
        .collect();
    assert_eq!(attached, [artifact.id.as_str()]);
}

#[test]
fn a_handoff_moves_the_exposed_owner_epoch_with_the_record() {
    let (backend, controls) = ShadowBackend::atlas();
    let shared = &backend.shared;
    let target = |entity_id: Option<&str>| v1::Target {
        mission_id: Some(MISSION_LIVE.into()),
        entity_id: entity_id.map(str::to_owned),
        ..Default::default()
    };
    let epochs = || {
        let w = shared.world.lock();
        assert!(
            w.missions
                .values()
                .all(|rec| rec.mission.owner_epoch == rec.owner_epoch)
        );
        w.missions[MISSION_LIVE].mission.owner_epoch
    };
    assert_eq!(epochs(), 1);
    let revision = ref_rev(&shared.world.lock().missions[MISSION_LIVE].mission.r#ref);
    shared
        .pause_tree(v1::PauseTreeRequest {
            meta: meta(target(None), revision),
        })
        .unwrap();
    let checkpoint = controls.mission_checkpoint(MISSION_LIVE);
    let prepared = shared
        .prepare_transfer(v1::PrepareTransferRequest {
            meta: meta(target(Some(ENV_STUDIO)), 0),
            transfer_ref: checkpoint.clone(),
        })
        .unwrap();
    let handoff = prepared.result.expect("the prepared handoff");
    controls.confirm_transfer(&handoff.id).unwrap();
    let moved = shared
        .handoff_mission(v1::HandoffMissionRequest {
            meta: meta(target(None), 0),
            destination_id: ENV_STUDIO.into(),
            handoff_fence: 2,
            checkpoint_ref: checkpoint,
        })
        .unwrap();
    assert_eq!(moved.phase, Some(v1::ReceiptPhase::Accepted as i32));
    assert_eq!(epochs(), 2);
}
