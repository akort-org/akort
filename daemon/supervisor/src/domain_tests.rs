//! Unit tests that need a crate above the module they test; one file per module.

mod docs;
mod harness_workspace;
mod import;
mod ipc;
mod mcp_catalog;
mod mcp_pipelining;
mod mesh_interlock;
mod mission;
mod owner_only_refusal;
mod pipelining;
mod plan_engine;
mod pr_sync;
mod projects;
mod retention;
mod revoked_reads;
mod rotation;
#[cfg(unix)]
mod routing_accounts;
mod scheduled_tasks;
mod scheduler;
mod session_store;
mod staging;
mod state_agents;
mod transcript_scale;
mod transcript_write;
mod updater_control;
mod watchers;

use std::sync::Arc;

use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::DaemonError;

/// Opens a daemon, on the run's database template, that checks every queue after every commit. Domain tests open theirs
/// only here or below.
fn open(config: DaemonConfig) -> Result<Arc<AkortDaemon>, DaemonError> {
    akort_daemon_mission::mission::test_support::check_queues_on_commit();
    crate::daemon::test_support::template::open(config)
}

fn open_seeded(dir: &crate::daemon::test_support::TempDir) -> Arc<AkortDaemon> {
    akort_daemon_mission::mission::test_support::check_queues_on_commit();
    crate::daemon::test_support::open_seeded(dir)
}

/// [`crate::daemon::test_support::open`], checked.
fn open_at(
    dir: &crate::daemon::test_support::TempDir,
    clock: Arc<crate::clock::ManualClock>,
) -> Arc<AkortDaemon> {
    open(DaemonConfig::new(&dir.0).with_clock(clock)).expect("open daemon")
}

fn retention_rig(seeded: bool) -> crate::retention::test_support::Rig {
    akort_daemon_mission::mission::test_support::check_queues_on_commit();
    crate::retention::test_support::Rig::open(seeded)
}

async fn command_fixture() -> crate::plan_engine::pipelining::command::test_support::Fixture {
    akort_daemon_mission::mission::test_support::check_queues_on_commit();
    crate::plan_engine::pipelining::command::test_support::Fixture::new().await
}

/// What opens a daemon without the check. The glob brings an `open` of its own, which only `open_at` may replace.
fn opens_unchecked(source: &str) -> bool {
    [
        concat!("AkortDaemon::", "open("),
        concat!("template::", "open("),
        concat!("Rig::", "open("),
        concat!("command::test_support::{", "Fixture"),
        concat!("test_support::", "open"),
    ]
    .iter()
    .any(|call| source.contains(call))
        || source.contains(concat!("daemon::test_support::", "*"))
            && !source.contains("use crate::domain_tests::open_at as open;")
}

#[test]
fn every_domain_test_opens_a_checked_daemon() {
    let mut folders =
        vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/domain_tests")];
    let (mut files, mut unchecked) = (0, Vec::new());
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("read folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            files += 1;
            let text = std::fs::read_to_string(&path).expect("source");
            if opens_unchecked(&text) {
                unchecked.push(path);
            }
        }
    }
    assert!(files > 20, "found {files} files");
    assert_eq!(unchecked, Vec::<std::path::PathBuf>::new());
}

/// Takes the agent's task out of its queue and the outbox, as if its first turn had delivered it.
fn forget_delivered_task(tx: &mut crate::storage::Tx, agent_id: &str) {
    use crate::v1;
    let agent = tx.get::<v1::Agent>(agent_id).cloned().expect("agent");
    let sql = "DELETE FROM outbox WHERE kind = 'send_agent' AND target_id = ?1";
    tx.sql.execute(sql, [agent_id]).expect("delete the Send");
    let items: Vec<String> = tx
        .rows::<v1::QueueItem>()
        .iter()
        .filter(|(_, item)| item.thread_id == agent.thread_id)
        .map(|(id, _)| id.clone())
        .collect();
    for id in items {
        tx.internal().queued_send_meta.remove(&id);
        tx.remove::<v1::QueueItem>(&id);
    }
}
