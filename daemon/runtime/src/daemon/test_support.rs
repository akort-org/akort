//! Seeding and whole-daemon reads for tests that open an [`AkortDaemon`].

#[doc(hidden)]
pub mod account_port;
#[doc(hidden)]
pub mod revoked_reads;
#[doc(hidden)]
pub mod template;

use std::collections::BTreeSet;
use std::sync::Arc;

use akort_daemon_kernel::session::SessionKey;
pub use akort_daemon_mission::harness::session_store::test_support::handle;
use akort_daemon_mission::harness::session_store::{put_handle, put_live_pin};
use akort_proto::v1::{self, IssueCode};

use crate::bound::harness::write;
use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::issue;
use crate::fixture::{at, ids};
use crate::session::{HandleState, LaunchMarker, SessionHandle, load};
pub use crate::test_support::{TempDir, key};

pub fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(crate::fixture::at(10, 0)))
}

pub fn open(dir: &TempDir, clock: Arc<ManualClock>) -> Arc<AkortDaemon> {
    template::open(DaemonConfig::new(&dir.0).with_clock(clock)).expect("open daemon")
}

/// Makes `key` its agent's live pin.
pub async fn pin(daemon: &AkortDaemon, key: &SessionKey) {
    let key = key.clone();
    write(daemon, move |tx| {
        put_live_pin(tx, &key);
        Ok(())
    })
    .await
    .expect("pin");
}

pub async fn seed_agent(daemon: &AkortDaemon, agent_id: &str, state: v1::AgentState) {
    let id = agent_id.to_owned();
    write(daemon, move |tx| {
        let agent = v1::Agent {
            r#ref: Some(tx.make_ref("agents", &id, 1)),
            state: Some(state as i32),
            ..Default::default()
        };
        tx.put(agent);
        Ok(())
    })
    .await
    .expect("seed agent");
}

pub async fn seed(daemon: &AkortDaemon, handle: SessionHandle) {
    write(daemon, move |tx| put_handle(tx, &handle))
        .await
        .expect("seed handle");
}

pub async fn get(daemon: &AkortDaemon, key: &SessionKey) -> SessionHandle {
    let key = key.clone();
    daemon
        .query_ledger(move |sql| Ok(load(sql, &key)))
        .await
        .expect("read")
        .expect("load")
        .expect("handle exists")
}

#[doc(hidden)]
pub async fn put_session(daemon: &AkortDaemon, agent_id: &str, state: HandleState) {
    let handle = SessionHandle {
        key: SessionKey {
            agent_id: agent_id.into(),
            harness_key: "codex".into(),
            provider_key: "openai".into(),
            account_key: "acct-admission".into(),
        },
        external_session_id: Some("ext-admission".into()),
        state,
        process_gen: 1,
        session_gen: 1,
        resume_attempt_id: None,
        launch_marker: LaunchMarker::Idle,
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: None,
        last_delivered_ordinal: 0,
        last_activity_ms: 0,
        checkpoint_ref: None,
    };
    daemon
        .host(move |tx| put_handle(tx, &handle).map_err(|_| issue(IssueCode::Unsupported)))
        .await
        .expect("host")
        .expect("put handle");
}

/// Every row of every agent's thread.
#[doc(hidden)]
pub fn agent_rows(daemon: &AkortDaemon) -> Vec<v1::TranscriptItem> {
    let threads: BTreeSet<String> = daemon.read(|state| {
        let agents = state.tables.agents.values();
        agents.map(|agent| agent.thread_id.clone()).collect()
    });
    threads
        .iter()
        .flat_map(|thread| daemon.transcript_rows(thread).expect("transcript rows"))
        .collect()
}

#[doc(hidden)]
pub fn open_seeded(dir: &TempDir) -> Arc<AkortDaemon> {
    template::open(
        DaemonConfig::new(&dir.0)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon")
}

#[doc(hidden)]
pub fn live_target() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        ..Default::default()
    }
}
