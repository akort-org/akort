//! A peer that runs `env-a`'s dispatch `d1`, for every crate that tests its commands.

use tonic::Request;

use super::*;
use crate::mesh::clock::FakeBootClock;
use crate::mesh::test_host::{CoreConfig, TestHost};
use crate::mesh::{ChannelBinding, Locality, MeshPeer, PeerPin, Transport};

pub const ORIGIN: &str = "env-a";

pub const OTHER: &str = "env-b";

pub const T0: i64 = 1_700_000_000_000;

pub const LANE_LEASE: i64 = T0 + 3_600_000;

pub const SLOT: &str = "0:c";

pub fn key(env: &str) -> u8 {
    if env == ORIGIN { 1 } else { 2 }
}

pub fn peer_ctx(env: &str) -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([4; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: env.to_owned(),
            noise_static: [key(env); 32],
        }),
        device_static: None,
    }
}

pub fn meta(daemon: &DaemonCore, env: &str, request_id: String) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: request_id,
        device_id: format!("peer:{env}"),
        target: Some(v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    })
}

pub struct Fx {
    pub root: std::path::PathBuf,
    pub daemon: Arc<DaemonCore>,
    pub clock: Arc<FakeBootClock>,
    pub lease: (String, u64),
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Lanes ready; both origins pinned; `d1` runs on this peer for `env-a` at fence 3 in slot `0:c` and holds one lease.
pub async fn fixture_on(host: &TestHost) -> Fx {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = std::path::PathBuf::from(format!("/tmp/akrc-{}", &id[id.len() - 8..]));
    let clock = Arc::new(FakeBootClock::new(T0));
    let daemon = host.open(CoreConfig::new(root.join("state")).with_mesh_clock(clock.clone()));
    peer_lane::install(&daemon, peer_lane::PeerLanes::default_for(&daemon)).expect("lanes");
    peer_lane::boot_reconcile(&daemon)
        .await
        .expect("lanes ready");
    daemon
        .host(|tx| {
            for env in [ORIGIN, OTHER] {
                let k = key(env);
                let pin = PeerPin {
                    env_id: env.into(),
                    ed25519_pub: [k; 32],
                    noise_x25519_pub: [k; 32],
                    sealing_x25519_pub: [k; 32],
                    revoked: false,
                };
                crate::mesh::pin_peer(tx, &pin, 1)?;
            }
            tx.sql()
                .execute(
                    "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id,
                       origin_env_id, lease_expires_at, state, last_contact_ms, owner_epoch, dispatch_fence, lane_id)
                     VALUES ('d1', 'repo1', 'trusted', ?2, ?1, ?3, 'running', 0, 1, 3, 'l1')",
                    params![ORIGIN, SLOT, LANE_LEASE],
                )
                .map_err(|_| issue(IssueCode::InvalidArgument))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    let lease = daemon
        .host(|tx| {
            let lease = v1::Lease {
                r#ref: Some(tx.make_ref("leases", "lease-d1", 1)),
                environment_id: tx.env.to_owned(),
                resource_key: "build".into(),
                slots: 1,
                holder_id: "d1".into(),
                fence: 1,
                acquired_at: None,
                revoking: false,
                ..Default::default()
            };
            tx.put(lease);
            Ok(("lease-d1".to_owned(), 1))
        })
        .await
        .expect("host")
        .expect("lease");
    Fx {
        root,
        daemon,
        clock,
        lease,
    }
}

pub fn command(
    fx: &Fx,
    env: &str,
    command_id: &str,
    fence: u64,
) -> Request<v1::RunRemoteCommandRequest> {
    let mut request = Request::new(v1::RunRemoteCommandRequest {
        meta: meta(&fx.daemon, env, command_request_id(env, command_id)),
        command_id: command_id.into(),
        dispatch_id: "d1".into(),
        lane_id: "l1".into(),
        dispatch_fence: fence,
        lease_id: fx.lease.0.clone(),
        lease_fence: fx.lease.1,
        command_label: "build".into(),
        argv: vec!["/bin/true".into()],
    });
    request.extensions_mut().insert(peer_ctx(env));
    request
}

pub async fn claim(fx: &Fx, request: &v1::RunRemoteCommandRequest) -> Option<Vec<String>> {
    claim_exec(&fx.daemon, request)
        .await
        .expect("claim")
        .map(|spec| spec.argv)
}

pub async fn state(fx: &Fx, command_id: &str) -> Option<String> {
    let id = command_id.to_owned();
    fx.daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(
                    "SELECT state FROM remote_commands WHERE command_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?)
        })
        .await
        .expect("state")
}

pub async fn set_lane(fx: &Fx, lane_state: &'static str) {
    fx.daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "UPDATE dispatch_worktrees SET state = ?1 WHERE dispatch_id = 'd1'",
                    params![lane_state],
                )
                .map_err(|_| issue(IssueCode::InvalidArgument))
        })
        .await
        .expect("host")
        .expect("lane state");
}

/// The process ledger of `command_id` on `d1`.
pub fn ledger(fx: &Fx, command_id: &str) -> impl ProcLedger + use<> {
    CommandLedger::new(&fx.daemon, command_id, "d1")
}

/// How many launchers `dispatch_id` holds; `None` once the last one has left.
pub fn attached_commands(daemon: &DaemonCore, dispatch_id: &str) -> Option<watch::Receiver<usize>> {
    ATTACHED
        .lock()
        .get(&attached_key(daemon, dispatch_id))
        .map(watch::Sender::subscribe)
}
