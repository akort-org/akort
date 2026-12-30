use std::path::PathBuf;
use std::sync::Arc;

use akort_proto::v1;

pub use super::pipelining::test_support as pipelining;
use crate::clock::ManualClock;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::fixture::{at, ids};

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("akort-mcp-tools-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn open_seeded(dir: &TempDir) -> Arc<AkortDaemon> {
    crate::daemon::test_support::template::open(
        DaemonConfig::new(&dir.0)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon")
}

/// Token verification requires a live pin row for the acting agent.
pub(crate) fn install_pin(tx: &mut crate::storage::Tx, agent_id: &str) {
    if tx.get::<v1::Pin>(agent_id).is_none() {
        let route = tx
            .get::<v1::Pin>(ids::AGENT_COORDINATOR)
            .and_then(|pin| pin.route.clone());
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", agent_id, 1)),
            agent_id: agent_id.to_owned(),
            route,
            generation: 1,
            ..Default::default()
        });
    }
}

pub(crate) async fn install_live_pin(daemon: &AkortDaemon, agent_id: &str) {
    let agent_id = agent_id.to_owned();
    daemon
        .host(move |tx| {
            install_pin(tx, &agent_id);
            Ok(())
        })
        .await
        .expect("host")
        .expect("install pin");
}

/// A seeded agent with a minted token and its live pin, so `submit` and reads pass the actor fences.
pub(crate) async fn live_agent(daemon: &AkortDaemon, agent_id: &str, role_key: &str) -> Actor {
    let pin = daemon
        .read(|state| state.get::<v1::Pin>(agent_id).map(|pin| pin.generation))
        .expect("seeded agent has a live pin");
    let minted = crate::mcp::McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            crate::mcp::MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role_key.into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: pin,
            },
        )
        .await
        .expect("mint");
    Actor::agent(
        minted.token_id,
        agent_id,
        role_key,
        ids::MISSION_LIVE,
        1,
        pin,
    )
}
