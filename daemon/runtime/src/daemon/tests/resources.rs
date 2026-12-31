use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_daemon_containment::resources::probe::Tools;
use akort_daemon_containment::resources::slices::{Names, SliceFs, SliceUsage};
use akort_daemon_containment::resources::{
    ProjectLimit, ResourceHost, Resources, Support, Unavailable,
};
use akort_proto::v1;
use tokio::sync::{broadcast, watch};

use super::*;
use crate::event_scope::EventScope;
use crate::resources::{DaemonResourceHost, NOT_CONFIGURED_REASON, follow_wishes};
use crate::storage::CommitBatch;

struct NullSlices;

impl SliceFs for NullSlices {
    fn read(&self, _slice: &str) -> io::Result<Option<SliceUsage>> {
        Ok(None)
    }

    fn set(&self, _slice: &str, _max: Option<u64>, _high: Option<u64>) -> io::Result<()> {
        Ok(())
    }

    fn populated(&self, _slice: &str) -> io::Result<bool> {
        Ok(false)
    }

    fn scopes_with_prefix(&self, _prefix: &str) -> io::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    fn end_scope(&self, _unit: &str, _limit: Duration) -> io::Result<bool> {
        Ok(true)
    }
}

fn fake_resources(state_dir: &Path, pool_gib: u64) -> Arc<Resources> {
    let tools = Arc::new(Tools {
        systemd_run: PathBuf::from("/usr/bin/systemd-run"),
        systemctl: PathBuf::from("/usr/bin/systemctl"),
        sh: PathBuf::from("/bin/sh"),
        sed: PathBuf::from("/usr/bin/sed"),
        grep: PathBuf::from("/usr/bin/grep"),
        mkdir: PathBuf::from("/usr/bin/mkdir"),
        cat: PathBuf::from("/usr/bin/cat"),
        sleep: PathBuf::from("/usr/bin/sleep"),
        runtime_dir: state_dir.to_path_buf(),
    });
    Resources::with(Ok(Support {
        tools,
        names: Names::new(state_dir),
        slices: Arc::new(NullSlices),
        pool_bytes: pool_gib << 30,
    }))
}

fn project_target(project_id: &str) -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        project_id: Some(project_id.into()),
        ..Default::default()
    }
}

fn update_limit_req(
    actor: &Actor,
    project_id: &str,
    rev: u64,
    max_mib: Option<u32>,
    high_mib: Option<u32>,
) -> v1::UpdateProjectRequest {
    v1::UpdateProjectRequest {
        meta: cmd_meta(actor, project_target(project_id), rev),
        memory_max_mib: max_mib,
        memory_high_mib: high_mib,
        ..Default::default()
    }
}

fn rejection_reason(receipt: &v1::Receipt) -> &str {
    receipt
        .issue
        .as_ref()
        .and_then(|issue| issue.provider.as_ref())
        .map(|provider| provider.reason_code.as_str())
        .unwrap_or("")
}

#[tokio::test]
async fn get_resource_usage_without_resources_and_access_checks() {
    let dir = TempDir::new("resources-none");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let phone = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let agent = Actor::agent(
        "token",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
        1,
        1,
    );

    for actor in [&owner, &phone] {
        let usage = daemon
            .get_resource_usage(actor, v1::GetResourceUsageRequest::default())
            .await
            .expect("host admin read succeeds");
        assert_eq!(
            usage.unavailable_reason.as_deref(),
            Some(NOT_CONFIGURED_REASON)
        );
        assert_eq!(usage.pool_bytes, 0);
        assert!(usage.rows.is_empty());
    }

    let denied = daemon
        .get_resource_usage(&agent, v1::GetResourceUsageRequest::default())
        .await
        .expect_err("agent cannot read HostAdmin");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);

    let refused = daemon
        .submit(
            &owner,
            update_limit_req(&owner, ids::PROJECT_ATLAS, 1, Some(4096), None),
        )
        .await
        .expect("submit");
    assert_eq!(refused.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(rejection_reason(&refused), NOT_CONFIGURED_REASON);

    let cleared = daemon
        .submit(
            &owner,
            update_limit_req(&owner, ids::PROJECT_ATLAS, 1, Some(0), None),
        )
        .await
        .expect("submit");
    assert_eq!(cleared.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[tokio::test]
async fn wish_check_serializes_concurrent_updates_inside_the_writer_transaction() {
    let dir = TempDir::new("resources-pool-tx");
    let resources = fake_resources(&dir.0, 12);
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_atlas_seed()
            .with_resources(resources),
    )
    .expect("open daemon");
    let owner = Actor::owner();

    // Pool is 12 GiB and shared requires at least 4 GiB, so two 6 GiB wishes cannot both fit.
    let (a, b) = tokio::join!(
        daemon.submit(
            &owner,
            update_limit_req(&owner, ids::PROJECT_ATLAS, 1, Some(6 * 1024), None),
        ),
        daemon.submit(
            &owner,
            update_limit_req(&owner, ids::PROJECT_BEACON, 1, Some(6 * 1024), None),
        ),
    );
    let (a, b) = (a.expect("submit a"), b.expect("submit b"));
    let completed = [a.phase, b.phase]
        .into_iter()
        .filter(|phase| *phase == Some(v1::ReceiptPhase::Completed as i32))
        .count();
    let rejected = [&a, &b]
        .into_iter()
        .find(|receipt| receipt.phase == Some(v1::ReceiptPhase::Rejected as i32))
        .expect("one concurrent update must be rejected");
    assert_eq!(completed, 1, "a={a:?} b={b:?}");
    let reason = rejection_reason(rejected);
    assert!(
        !reason.is_empty() && reason.chars().any(|c| c.is_ascii_digit()),
        "refusal must carry numbers: {rejected:?}"
    );

    let host = DaemonResourceHost::for_daemon(&daemon);
    assert_eq!(
        host.agent_project(ids::AGENT_COORDINATOR).as_deref(),
        Some(ids::PROJECT_ATLAS)
    );
    let wishes = host.wishes();
    assert_eq!(wishes.len(), 1);
    let limit = wishes.values().next().copied().unwrap();
    assert_eq!(
        limit,
        ProjectLimit {
            max_bytes: Some(6 << 30),
            high_bytes: None,
        }
    );
}

#[tokio::test]
async fn clearing_limit_is_allowed_when_resources_are_unavailable() {
    let dir = TempDir::new("resources-unavailable-clear");
    let resources = Resources::with(Err(Unavailable {
        step: "platform",
        detail: "no systemd".into(),
    }));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_atlas_seed()
            .with_resources(resources),
    )
    .expect("open daemon");
    let owner = Actor::owner();

    let refused = daemon
        .submit(
            &owner,
            update_limit_req(&owner, ids::PROJECT_ATLAS, 1, Some(2048), None),
        )
        .await
        .expect("submit");
    assert_eq!(refused.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert!(
        rejection_reason(&refused).contains("no systemd"),
        "{refused:?}"
    );

    let cleared = daemon
        .submit(
            &owner,
            update_limit_req(&owner, ids::PROJECT_ATLAS, 1, Some(0), None),
        )
        .await
        .expect("submit");
    assert_eq!(cleared.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[tokio::test]
async fn wish_follower_notifies_on_project_changes_and_lagged_then_stops_on_shutdown() {
    let (tx, rx) = broadcast::channel::<Arc<CommitBatch>>(1);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let task = tokio::spawn(follow_wishes(rx, shutdown_rx, move || {
        hits_clone.fetch_add(1, Ordering::SeqCst);
    }));

    let other_batch = Arc::new(CommitBatch {
        events: vec![(
            1,
            v1::Event {
                change: Some(v1::event::Change::Mission(v1::Mission::default())),
                ..Default::default()
            },
            EventScope::default(),
        )],
        head: 1,
    });
    let project_batch = Arc::new(CommitBatch {
        events: vec![(
            2,
            v1::Event {
                change: Some(v1::event::Change::Project(v1::Project::default())),
                ..Default::default()
            },
            EventScope::default(),
        )],
        head: 2,
    });

    // Overflow the 1-slot channel before the follower drains it to trigger RecvError::Lagged.
    let _ = tx.send(Arc::clone(&other_batch));
    let _ = tx.send(Arc::clone(&other_batch));
    let _ = tx.send(Arc::clone(&other_batch));

    tokio::time::timeout(Duration::from_secs(2), async {
        while hits.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("lagged must notify keeper");
    let after_lag = hits.load(Ordering::SeqCst);

    let _ = tx.send(project_batch);
    tokio::time::timeout(Duration::from_secs(2), async {
        while hits.load(Ordering::SeqCst) <= after_lag {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("project change must notify keeper");

    let _ = shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("follower must exit on shutdown")
        .expect("follower task clean exit");
}
