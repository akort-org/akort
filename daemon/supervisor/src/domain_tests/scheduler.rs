mod capacity_waiter;
mod model_approval;
mod review;
mod rollover;
mod spawn;

use std::sync::Arc;

use akort_daemon_kernel::staging::STAGED_BATCH_KIND;
use akort_daemon_mission::scheduler::*;
use akort_daemon_routing::capacity::now_ms;
use akort_proto::v1::{
    self, AgentState, ContextPolicy, IssueCode, RouteApplyTiming, RouteEventKind,
    RouteExecutionMode,
};

use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::issue;
use crate::fixture::{at, ids};
use crate::state::{DaemonState, agent_state, ref_id};
use crate::storage::Tx;

fn spawn_request(role_key: &str, owned: usize, action: v1::SpawnAction) -> v1::SpawnRequest {
    v1::SpawnRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: format!("spawn-{role_key}-{owned}-{}", action as i32),
            target: Some(v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                mission_id: Some(ids::MISSION_LIVE.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        parent_id: ids::AGENT_COORDINATOR.into(),
        role_key: role_key.into(),
        owned_files: (0..owned).map(|i| format!("src/f{i}.rs")).collect(),
        action: Some(action as i32),
        ..Default::default()
    }
}

fn stage_task(target: v1::Target, text: &str) -> v1::StageBatchRequest {
    v1::StageBatchRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            target: Some(target),
            device_id: "desktop-local".into(),
            ..Default::default()
        }),
        batch_id: format!("task-{}", uuid::Uuid::now_v7()),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
    }
}

fn phase(receipt: &v1::Receipt) -> Option<v1::ReceiptPhase> {
    receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())
}

fn seeded_daemon(label: &str) -> (Arc<AkortDaemon>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    (daemon, dir)
}

fn fresh_spawn(role_key: &str, owned: usize, action: v1::SpawnAction) -> v1::SpawnRequest {
    let mut request = spawn_request(role_key, owned, action);
    let meta = request.meta.as_mut().expect("meta");
    meta.client_request_id = uuid::Uuid::now_v7().to_string();
    meta.device_id = "desktop-local".into();
    request
}

async fn submit_spawn(daemon: &AkortDaemon, request: v1::SpawnRequest) -> v1::Receipt {
    daemon
        .submit(&crate::daemon::Actor::owner(), request)
        .await
        .expect("submit spawn")
}

fn rejected_with(receipt: &v1::Receipt) -> Option<IssueCode> {
    (phase(receipt) == Some(v1::ReceiptPhase::Rejected))
        .then(|| receipt.issue.as_ref().and_then(|i| i.code))
        .flatten()
        .and_then(|raw| IssueCode::try_from(raw).ok())
}

fn thread_queue(state: &DaemonState, agent_id: &str) -> Vec<String> {
    let thread = &state.tables.agents[agent_id].thread_id;
    state
        .tables
        .queue_items
        .values()
        .filter(|item| &item.thread_id == thread)
        .map(|item| item.text_preview.clone())
        .collect()
}
