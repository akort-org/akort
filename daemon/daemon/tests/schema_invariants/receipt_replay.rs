//! A stored receipt replays only for its own device, owner epoch and command, also after a restart.

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;

use super::support::{DEVICE_A, DEVICE_B, PRINCIPAL_SHARED, register_shared_devices};
use crate::common::*;

fn queue_request(
    request_id: &str,
    device_id: &str,
    target: v1::Target,
    message: &v1::Ref,
) -> v1::SendRequest {
    v1::SendRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.to_owned(),
            target: Some(target),
            expected_revision: 0,
            device_id: device_id.to_owned(),
        }),
        message_ref: Some(message.clone()),
        delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
        ..Default::default()
    }
}

/// Moves the live mission to `epoch`, so a Send naming it passes the owner fence.
async fn own_at(daemon: &AkortDaemon, epoch: u64) {
    daemon
        .host(move |tx| {
            let id = ids::MISSION_LIVE;
            let mut mission = tx.get::<v1::Mission>(id).cloned().expect("live mission");
            mission.owner_epoch = epoch;
            tx.put(mission);
            let meta = tx.internal().missions.get_mut(id).expect("mission meta");
            meta.owner_epoch = epoch;
            Ok(())
        })
        .await
        .expect("host")
        .expect("move the owner epoch");
}

/// A pinned local agent of the live mission whose turn is open, so a queued message waits.
fn running_agent(daemon: &AkortDaemon) -> String {
    daemon.read(|s| {
        s.tables
            .agents
            .iter()
            .find(|(id, agent)| {
                agent.state == Some(v1::AgentState::Running as i32)
                    && (agent.execution_environment_id.is_empty()
                        || agent.execution_environment_id == ids::ENV_LOCAL)
                    && s.get::<v1::Pin>(id).is_some()
                    && s.internal
                        .agents
                        .get(*id)
                        .is_some_and(|m| m.mission_id == ids::MISSION_LIVE && !m.turn_settled)
            })
            .map(|(id, _)| id.clone())
            .expect("a running agent")
    })
}

/// The rows a refused or replayed command must leave as they were.
fn footprint(daemon: &AkortDaemon) -> (u64, usize) {
    (daemon.head(), daemon.read(|s| s.tables.queue_items.len()))
}

async fn lookup(
    daemon: &AkortDaemon,
    actor: &Actor,
    device_id: &str,
    request_id: &str,
) -> Result<v1::receipt_lookup::Lookup, tonic::Status> {
    let query = v1::ReceiptQuery {
        environment_id: ids::ENV_LOCAL.into(),
        device_id: device_id.to_owned(),
        client_request_id: request_id.to_owned(),
    };
    let found = daemon.get_receipt(actor, query).await?;
    Ok(found.lookup.expect("lookup"))
}

#[tokio::test]
async fn a_receipt_replays_only_for_its_device_epoch_and_command() {
    let dir = TestDir::new("receipt-replay");
    let daemon = open_seeded(&dir, clock());
    register_shared_devices(&daemon).await;
    let authenticate = |device: &str, secret: &str| {
        daemon.authenticate(Some(PRINCIPAL_SHARED), Some(device), Some(secret), false)
    };
    assert_eq!(
        authenticate(DEVICE_A, "wrong-secret")
            .expect_err("wrong credential must fail auth")
            .code(),
        tonic::Code::Unauthenticated
    );
    let device_a = authenticate(DEVICE_A, "secret-device-a").expect("authenticate device A");
    let device_b = authenticate(DEVICE_B, "secret-device-b").expect("authenticate device B");
    let agent = running_agent(&daemon);
    let at_epoch = |owner_epoch: u64| v1::Target {
        owner_epoch,
        ..entity(&agent)
    };

    let first = staged_message(&daemon, &device_a, local(), "message-1").await;
    let second = staged_message(&daemon, &device_a, local(), "message-2").await;

    let mut stored = Vec::new();
    for (epoch, wrong_epochs) in [(2, [1, 0]), (1, [0, 2]), (0, [1, 2])] {
        own_at(&daemon, epoch.max(1)).await;
        let request_id = rid();
        let request = queue_request(&request_id, DEVICE_A, at_epoch(epoch), &first);
        let before = footprint(&daemon);
        let receipt = daemon
            .submit(&device_a, request.clone())
            .await
            .expect("first submit");
        assert_accepted(&receipt);
        let after = footprint(&daemon);
        assert!(after.0 > before.0);
        assert_eq!(after.1, before.1 + 1, "epoch {epoch} queues one item");

        let replayed = daemon
            .submit(&device_a, request.clone())
            .await
            .expect("exact replay");
        assert_eq!(replayed, receipt, "epoch {epoch}");

        for wrong in wrong_epochs {
            let retry = queue_request(&request_id, DEVICE_A, at_epoch(wrong), &first);
            let rejected = daemon
                .submit(&device_a, retry)
                .await
                .expect("another epoch");
            assert_rejected(&rejected, v1::IssueCode::RevisionConflict);
            assert_eq!(
                rejected.issue.as_ref().and_then(|i| i.current_revision),
                Some(epoch),
                "{wrong} is not {epoch}"
            );
        }

        let conflicting = queue_request(&request_id, DEVICE_A, at_epoch(epoch), &second);
        let rejected = daemon
            .submit(&device_a, conflicting)
            .await
            .expect("another command");
        assert_rejected(&rejected, v1::IssueCode::IdempotencyConflict);

        assert_eq!(
            daemon
                .submit(&device_b, request.clone())
                .await
                .expect_err("device B cannot submit as device A")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            lookup(&daemon, &device_b, DEVICE_A, &request_id)
                .await
                .expect_err("device B cannot query device A")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert!(matches!(
            lookup(&daemon, &device_b, DEVICE_B, &request_id)
                .await
                .expect("device B asks for its own receipt"),
            v1::receipt_lookup::Lookup::Absent(_)
        ));
        assert_eq!(
            footprint(&daemon),
            after,
            "epoch {epoch}: only the first submit writes"
        );
        stored.push((request_id, request, receipt));
    }
    shutdown(daemon);

    let reopened = open_seeded(&dir, clock());
    let before = footprint(&reopened);
    for (request_id, request, receipt) in stored {
        assert_eq!(
            lookup(&reopened, &device_a, DEVICE_A, &request_id)
                .await
                .expect("device A lookup"),
            v1::receipt_lookup::Lookup::Receipt(receipt.clone())
        );
        let replayed = reopened
            .submit(&device_a, request)
            .await
            .expect("replay after a restart");
        assert_eq!(replayed, receipt);
    }
    assert_eq!(footprint(&reopened), before);
    shutdown(reopened);
}

#[tokio::test]
async fn a_whitespace_device_id_is_stored_and_replayed_verbatim() {
    const DEVICE: &str = "   ";
    let dir = TestDir::new("receipt-whitespace-device");
    let daemon = open_seeded(&dir, clock());
    let actor = Actor::owner_with("owner", DEVICE);
    let request_id = rid();
    let target = entity(&running_agent(&daemon));
    let message = staged_message(&daemon, &actor, local(), "message-1").await;
    let request = queue_request(&request_id, DEVICE, target, &message);
    let receipt = daemon
        .submit(&actor, request.clone())
        .await
        .expect("first submit");
    assert_accepted(&receipt);
    let replayed = daemon.submit(&actor, request).await.expect("replay");
    assert_eq!(replayed, receipt);
    assert_eq!(
        lookup(&daemon, &actor, DEVICE, &request_id)
            .await
            .expect("lookup"),
        v1::receipt_lookup::Lookup::Receipt(receipt)
    );
    assert_eq!(
        count(
            &daemon,
            &format!(
                "SELECT COUNT(*) FROM receipts WHERE client_request_id = '{request_id}' AND device_id = '   '"
            )
        ),
        1
    );
    shutdown(daemon);
}
