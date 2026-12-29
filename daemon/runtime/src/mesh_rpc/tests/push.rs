//! Push-token sync and automatic wakeups of a Mode 2 tunnel, driven by `RegisterPushToken` commands.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use akort_mesh::tunnel::{DeliveryCursor, TunnelError};
use parking_lot::Mutex;
use tokio::sync::{broadcast, mpsc};

use super::{DaemonHost, OnDaemon};
use crate::daemon::AkortDaemon;
use crate::identity::Actor;
use crate::mesh::coord_tunnel::test_support::*;
use crate::mesh::coord_tunnel::{CoordConfig, CoordTunnel, TunnelConnector, WakeKind, WakePrivacy};
use crate::mesh_rpc::coord::start_with;
use crate::state::Entity;
use crate::storage::CommitBatch;
use crate::v1;

type Served = OnDaemon<Origin>;

fn origin(label: &str) -> Served {
    let host = DaemonHost::new();
    let origin = origin_on(&host.host, label, |config| config);
    host.attach(origin)
}

/// Hands out one prepared link, then never connects again.
struct OnceConnector(Mutex<Option<FakeLink>>);

impl TunnelConnector for OnceConnector {
    type Link = FakeLink;

    fn connect(
        &self,
        _: DeliveryCursor,
    ) -> impl Future<Output = Result<FakeLink, TunnelError>> + Send {
        let link = self.0.lock().take();
        async move {
            match link {
                Some(link) => Ok(link),
                None => std::future::pending().await,
            }
        }
    }
}

struct PushRig {
    o: Served,
    http: FakeHttp,
    routes: mpsc::UnboundedReceiver<String>,
    relay: Relay,
    tunnel: Option<CoordTunnel<FakeHttp>>,
}

impl PushRig {
    fn start(o: Served, config: CoordConfig) -> Self {
        Self::start_with_http(o, config, FakeHttp::relay(Arc::default()))
    }

    fn start_with_http(o: Served, config: CoordConfig, http: FakeHttp) -> Self {
        let (http, routes) = http.notifying();
        let (link, relay) = fake_link();
        let tunnel = start_with(
            &o.daemon,
            &config,
            OnceConnector(Mutex::new(Some(link))),
            http.clone(),
        )
        .unwrap()
        .expect("on");
        Self {
            o,
            http,
            routes,
            relay,
            tunnel: Some(tunnel),
        }
    }

    async fn next_route(&mut self) -> String {
        tokio::time::timeout(Duration::from_secs(10), self.routes.recv())
            .await
            .expect("a request within the bound")
            .expect("http alive")
    }

    async fn expect_routes(&mut self, expected: &[&str]) {
        for route in expected {
            assert_eq!(&self.next_route().await, route);
        }
    }

    fn calls(&self, method: http::Method, path: &str) -> Vec<serde_json::Value> {
        self.http
            .log
            .lock()
            .iter()
            .filter(|r| r.method == method && r.path_and_query == path)
            .map(|r| serde_json::from_slice(r.json.as_ref().unwrap()).unwrap())
            .collect()
    }

    fn wake_kinds(&self) -> Vec<String> {
        self.calls(http::Method::POST, "/v1/wakeups")
            .iter()
            .map(|body| body["wake_kind"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Returns once the worker is done with every commit so far; assumes one wake per commit and a current_thread runtime.
    async fn commits_handled(&self) {
        let events = &self.o.daemon.store.events;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !events.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            // The worker locks this in the poll that receives a commit and holds it through the token check.
            self.tunnel.as_ref().unwrap().synced_push_tokens().await;
        })
        .await
        .expect("the worker handles the commits within the bound");
    }

    async fn next_wake_kind(&mut self) -> String {
        assert_eq!(self.next_route().await, "POST /v1/wakeups");
        self.wake_kinds().pop().unwrap()
    }
}

const PUSH_PATH: &str = "/v1/push/registrations";

async fn push_token(
    daemon: &Arc<AkortDaemon>,
    device: &str,
    platform: &str,
    token: &str,
    unregister: bool,
) {
    let receipt = daemon
        .submit(
            &Actor::owner(),
            v1::RegisterPushTokenRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: akort_proto::new_request_id(),
                    target: Some(v1::Target {
                        environment_id: ENV.into(),
                        ..Default::default()
                    }),
                    expected_revision: 0,
                    device_id: "desktop-local".into(),
                }),
                device_id: device.into(),
                platform: platform.into(),
                token: token.into(),
                endpoint: None,
                topic: None,
                unregister,
            },
        )
        .await
        .expect("push token command");
    assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed);
}

fn agent_row(id: &str, state: v1::AgentState) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: v1::Agent::KIND.into(),
            id: id.into(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        state: Some(state as i32),
        ..Default::default()
    }
}

fn request_row(id: &str, body: v1::owner_request::Body) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            kind: v1::OwnerRequest::KIND.into(),
            id: id.into(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        body: Some(body),
        ..Default::default()
    }
}

fn decision() -> v1::owner_request::Body {
    v1::owner_request::Body::Decision(Default::default())
}

fn failed_ci() -> v1::owner_request::Body {
    v1::owner_request::Body::FailedCi(Default::default())
}

/// One commit holding every row, so a single broadcast batch carries all their events.
async fn commit(
    daemon: &Arc<AkortDaemon>,
    agents: Vec<v1::Agent>,
    requests: Vec<v1::OwnerRequest>,
) {
    daemon
        .host(move |tx| {
            for agent in agents {
                tx.put(agent);
            }
            for request in requests {
                tx.put(request);
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

fn no_operator() -> CoordConfig {
    CoordConfig {
        operator_pub: None,
        ..config()
    }
}

#[tokio::test]
async fn connect_syncs_persisted_push_tokens_even_without_an_operator() {
    let o = origin("push-connect");
    push_token(&o.daemon, "phone-a", "ios", "tok-ios", false).await;
    push_token(&o.daemon, "phone-b", "android", "tok-and", false).await;
    let mut rig = PushRig::start(o, no_operator());
    assert!(
        rig.http.log.lock().is_empty(),
        "nothing leaves before a welcome"
    );
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
    let bodies = rig.calls(http::Method::PUT, PUSH_PATH);
    assert_eq!(bodies[0]["platform"], "apns");
    assert_eq!(bodies[0]["push_token"], "tok-ios");
    assert_eq!(bodies[1]["platform"], "fcm");
    assert_eq!(bodies[1]["push_token"], "tok-and");
    assert_eq!(
        rig.http.log.lock().len(),
        2,
        "no enrollment or revocation without an operator"
    );
}

#[tokio::test]
async fn live_register_rotate_and_unregister_are_mirrored_to_the_server() {
    let o = origin("push-live");
    let mut rig = PushRig::start(o, no_operator());
    push_token(&rig.o.daemon, "phone", "ios", "tok-1", false).await;
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    push_token(&rig.o.daemon, "phone", "ios", "tok-2", false).await;
    rig.expect_routes(&[
        "DELETE /v1/push/registrations",
        "PUT /v1/push/registrations",
    ])
    .await;
    push_token(&rig.o.daemon, "phone", "", "", true).await;
    rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
    let put = rig.calls(http::Method::PUT, PUSH_PATH);
    let delete = rig.calls(http::Method::DELETE, PUSH_PATH);
    assert_eq!(put[0]["push_token"], "tok-1");
    assert_eq!(put[1]["push_token"], "tok-1", "the welcome re-registers");
    assert_eq!(delete[0]["push_token"], "tok-1");
    assert_eq!(put[2]["push_token"], "tok-2");
    assert_eq!(delete[1]["push_token"], "tok-2");
    assert_eq!(put.len() + delete.len(), 5);
}

#[tokio::test]
async fn a_new_relay_instance_re_registers_every_persisted_token() {
    let o = origin("push-restart");
    push_token(&o.daemon, "phone-a", "ios", "tok-ios", false).await;
    push_token(&o.daemon, "phone-b", "android", "tok-and", false).await;
    let mut rig = PushRig::start(o, no_operator());
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
    rig.relay.welcome("r1");
    rig.relay.welcome("r2");
    rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
    let put = rig.calls(http::Method::PUT, PUSH_PATH);
    assert_eq!(put.len(), 4, "the repeated r1 welcome sent nothing");
    assert_eq!(put[2]["push_token"], "tok-ios");
    assert_eq!(put[3]["push_token"], "tok-and");
}

#[tokio::test]
async fn needs_you_request_and_agent_in_one_commit_send_one_signed_wakeup() {
    let o = origin("wake-dedupe");
    push_token(&o.daemon, "phone", "ios", "tok", false).await;
    commit(
        &o.daemon,
        vec![agent_row("old", v1::AgentState::NeedsYou)],
        vec![request_row("old-q", decision())],
    )
    .await;
    let mut rig = PushRig::start(o, no_operator());
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    commit(
        &rig.o.daemon,
        vec![agent_row("a1", v1::AgentState::NeedsYou)],
        vec![request_row("q1", decision())],
    )
    .await;
    assert_eq!(rig.next_wake_kind().await, "needs_you");
    commit(
        &rig.o.daemon,
        vec![agent_row("a2", v1::AgentState::Done)],
        vec![],
    )
    .await;
    assert_eq!(
        rig.next_wake_kind().await,
        "wave_done",
        "the seeded rows and the merged commit produced no extra wakeups"
    );
    let wake = &rig.calls(http::Method::POST, "/v1/wakeups")[0];
    assert_eq!(wake.as_object().unwrap().len(), 3, "zero-knowledge body");
    assert_eq!(wake["environment_id"], ENV);
    let request = rig
        .http
        .log
        .lock()
        .iter()
        .find(|r| r.path_and_query == "/v1/wakeups")
        .cloned()
        .unwrap();
    assert!(
        request
            .headers
            .iter()
            .any(|(name, _)| *name == "x-akort-sig")
    );
}

#[tokio::test]
async fn terminal_agents_and_failed_ci_requests_wake_once_per_transition() {
    let o = origin("wake-kinds");
    push_token(&o.daemon, "phone", "android", "tok", false).await;
    let mut rig = PushRig::start(o, no_operator());
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    let daemon = rig.o.daemon.clone();
    commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
    assert_eq!(rig.next_wake_kind().await, "wave_done");
    commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
    commit(
        &daemon,
        vec![agent_row("b", v1::AgentState::Failed)],
        vec![],
    )
    .await;
    assert_eq!(
        rig.next_wake_kind().await,
        "needs_you",
        "an unchanged state is not a transition"
    );
    commit(&daemon, vec![], vec![request_row("ci", failed_ci())]).await;
    assert_eq!(rig.next_wake_kind().await, "ci_failed");
    commit(&daemon, vec![], vec![request_row("ci", failed_ci())]).await;
    commit(
        &daemon,
        vec![agent_row("c", v1::AgentState::Running)],
        vec![],
    )
    .await;
    commit(
        &daemon,
        vec![agent_row("c", v1::AgentState::NeedsYou)],
        vec![],
    )
    .await;
    assert_eq!(rig.next_wake_kind().await, "needs_you");
    assert_eq!(
        rig.wake_kinds(),
        ["wave_done", "needs_you", "ci_failed", "needs_you"]
    );
}

#[tokio::test]
async fn generic_privacy_downgrades_every_automatic_wakeup() {
    let o = origin("wake-generic");
    push_token(&o.daemon, "phone", "ios", "tok", false).await;
    let config = CoordConfig {
        wake_privacy: WakePrivacy::Generic,
        ..no_operator()
    };
    let mut rig = PushRig::start(o, config);
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    let daemon = rig.o.daemon.clone();
    commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
    assert_eq!(rig.next_wake_kind().await, "generic");
    commit(&daemon, vec![], vec![request_row("ci", failed_ci())]).await;
    assert_eq!(rig.next_wake_kind().await, "generic");
    commit(
        &daemon,
        vec![agent_row("b", v1::AgentState::NeedsYou)],
        vec![],
    )
    .await;
    assert_eq!(rig.next_wake_kind().await, "generic");
}

#[tokio::test]
async fn without_push_tokens_no_wakeup_is_sent() {
    let o = origin("wake-no-tokens");
    let mut rig = PushRig::start(o, no_operator());
    rig.relay.welcome("r1");
    let daemon = rig.o.daemon.clone();
    commit(
        &daemon,
        vec![agent_row("a", v1::AgentState::NeedsYou)],
        vec![request_row("q", decision())],
    )
    .await;
    commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
    rig.commits_handled().await;
    // Both commits were checked against an empty token table, so earlier wakes would show first.
    push_token(&daemon, "phone", "ios", "tok", false).await;
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    assert!(rig.wake_kinds().is_empty());
}

#[tokio::test]
async fn dropping_the_tunnel_clears_the_push_bridge_and_stops_wakeups() {
    let o = origin("push-teardown");
    push_token(&o.daemon, "phone", "ios", "tok", false).await;
    let mut rig = PushRig::start(o, no_operator());
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    let mesh = rig.o.daemon.mesh().clone();
    assert!(mesh.trigger_push_wake(WakeKind::WaveDone));
    assert_eq!(rig.next_wake_kind().await, "wave_done");
    assert!(mesh.notify_push_tokens_changed(true));
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    drop(rig.tunnel.take());
    assert!(mesh.coord_push().is_none());
    assert!(!mesh.trigger_push_wake(WakeKind::NeedsYou));
    let sent = rig.http.log.lock().len();
    commit(
        &rig.o.daemon,
        vec![agent_row("a", v1::AgentState::NeedsYou)],
        vec![],
    )
    .await;
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert_eq!(rig.http.log.lock().len(), sent);
}

fn failing_delete(status: u16) -> FakeHttp {
    FakeHttp::new(move |request| match request.method {
        http::Method::DELETE => reply(status, serde_json::json!({ "error": "not_found" })),
        _ => reply(201, serde_json::json!({})),
    })
}

#[tokio::test]
async fn an_unregister_the_server_answers_with_404_is_done_and_never_retried() {
    let o = origin("push-404");
    push_token(&o.daemon, "phone", "ios", "tok-1", false).await;
    let mut rig = PushRig::start_with_http(o, no_operator(), failing_delete(404));
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    push_token(&rig.o.daemon, "phone", "", "", true).await;
    rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
    assert_eq!(
        rig.tunnel.as_ref().unwrap().synced_push_tokens().await,
        0,
        "the absent token left the synced set"
    );
    push_token(&rig.o.daemon, "phone", "android", "tok-2", false).await;
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    assert_eq!(rig.calls(http::Method::DELETE, PUSH_PATH).len(), 1);
}

#[tokio::test]
async fn a_failed_unregister_never_lets_a_wakeup_out_once_no_tokens_remain() {
    let o = origin("push-wedge");
    push_token(&o.daemon, "phone", "ios", "tok-1", false).await;
    let mut rig = PushRig::start_with_http(o, no_operator(), failing_delete(500));
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"]).await;
    push_token(&rig.o.daemon, "phone", "", "", true).await;
    rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
    let daemon = rig.o.daemon.clone();
    commit(
        &daemon,
        vec![agent_row("a", v1::AgentState::NeedsYou)],
        vec![],
    )
    .await;
    commit(&daemon, vec![agent_row("a", v1::AgentState::Done)], vec![]).await;
    // Each wake attempt retries the stale unregister, but none sends a wakeup.
    rig.expect_routes(&["DELETE /v1/push/registrations"; 2])
        .await;
    push_token(&daemon, "phone", "android", "tok-2", false).await;
    rig.expect_routes(&[
        "DELETE /v1/push/registrations",
        "PUT /v1/push/registrations",
    ])
    .await;
    assert!(rig.wake_kinds().is_empty());
}

#[tokio::test]
async fn a_revoked_devices_push_token_is_excluded_and_unregistered_on_revocation() {
    let o = origin("push-revoked");
    admit_device_as(&o, "gone", true).await;
    admit_device_as(&o, "phone", false).await;
    push_token(&o.daemon, "gone", "ios", "tok-gone", false).await;
    push_token(&o.daemon, "phone", "ios", "tok-phone", false).await;
    push_token(&o.daemon, "desktop", "android", "tok-desktop", false).await;
    let mut rig = PushRig::start(o, no_operator());
    rig.relay.welcome("r1");
    rig.expect_routes(&["PUT /v1/push/registrations"; 2]).await;
    let tokens: Vec<_> = rig
        .calls(http::Method::PUT, PUSH_PATH)
        .iter()
        .map(|body| body["push_token"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        tokens,
        ["tok-desktop", "tok-phone"],
        "the revoked device is skipped"
    );
    rig.o
        .daemon
        .host(|tx| crate::mesh::revoke_device_key(tx, "phone"))
        .await
        .unwrap()
        .unwrap();
    rig.expect_routes(&["DELETE /v1/push/registrations"]).await;
    assert_eq!(
        rig.calls(http::Method::DELETE, PUSH_PATH)[0]["push_token"],
        "tok-phone"
    );
    let remaining: i64 = rig
        .o
        .daemon
        .query_ledger(|sql| {
            Ok(sql.query_row(
                "SELECT count(*) FROM push_tokens WHERE device_id = 'phone'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        remaining, 0,
        "revocation deletes the row in its transaction"
    );
}

#[tokio::test]
async fn a_lagged_event_stream_re_syncs_tokens_and_wakes_for_missed_transitions() {
    let o = origin("push-lagged");
    push_token(&o.daemon, "phone", "ios", "tok", false).await;
    commit(
        &o.daemon,
        vec![agent_row("a", v1::AgentState::Done)],
        vec![request_row("ci", failed_ci())],
    )
    .await;
    let (http, mut routes) = FakeHttp::relay(Arc::default()).notifying();
    let (events, rx) = broadcast::channel(1);
    for head in 0..3 {
        events
            .send(Arc::new(CommitBatch {
                events: Vec::new(),
                head,
            }))
            .unwrap();
    }
    let (_commands, command_rx) = mpsc::unbounded_channel();
    let worker = spawn_push_worker(&o, http.clone(), rx, command_rx);
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(
            tokio::time::timeout(Duration::from_secs(10), routes.recv())
                .await
                .expect("a request within the bound")
                .unwrap(),
        );
    }
    assert_eq!(
        seen,
        [
            "PUT /v1/push/registrations",
            "POST /v1/wakeups",
            "POST /v1/wakeups"
        ]
    );
    let kinds: Vec<_> = http
        .bodies()
        .iter()
        .filter_map(|body| body["wake_kind"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(kinds, ["wave_done", "ci_failed"]);
    drop(worker);
}
