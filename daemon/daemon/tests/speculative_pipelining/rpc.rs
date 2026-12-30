//! What the desktop sees: `ListNodePipelining` and `ReconcileUpstream` over a live gRPC server.

use akort_daemon_kernel::identity::agent_device_id;
use akort_daemon_runtime::server::{ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER};
use akort_proto::v1;
use akort_rpc::v1::plan_service_client::PlanServiceClient;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

use super::support::*;
use crate::common::{assert_accepted, issue, meta, mission, node, phase};

#[derive(Clone)]
struct Caller {
    actor: String,
    device: String,
    credential: String,
}

impl tonic::service::Interceptor for Caller {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        for (header, value) in [
            (ACTOR_HEADER, &self.actor),
            (DEVICE_HEADER, &self.device),
            (CREDENTIAL_HEADER, &self.credential),
        ] {
            let value = value.parse().expect("header");
            request.metadata_mut().insert(header, value);
        }
        Ok(request)
    }
}

type Plan = PlanServiceClient<InterceptedService<Channel, Caller>>;

struct Live {
    channel: Channel,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Live {
    async fn start(world: &World) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await;
        let listener = listener.expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
        let daemon = world.daemon.clone();
        let serve = akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon,
            std::future::pending(),
        );
        let server = tokio::spawn(async move { serve.await.expect("serve") });
        let endpoint = Endpoint::from_shared(endpoint).expect("endpoint");
        let channel = within(endpoint.connect()).await.expect("connect");
        Self { channel, server }
    }

    fn plan(&self, caller: Caller) -> Plan {
        PlanServiceClient::with_interceptor(self.channel.clone(), caller)
    }

    fn owner(&self, world: &World) -> Plan {
        self.plan(Caller {
            actor: "owner".to_owned(),
            device: "desktop-local".to_owned(),
            credential: world.daemon.owner_session_token().to_string(),
        })
    }

    async fn agent(&self, world: &World, id: &str, role: &str) -> Plan {
        world.agent(id, role, None).await;
        self.plan(Caller {
            actor: id.to_owned(),
            device: agent_device_id(id),
            credential: world.token(id, role).await.bearer.to_string(),
        })
    }
}

async fn list(plan: &mut Plan, mission_id: &str) -> Result<Vec<v1::NodePipelining>, Status> {
    let request = v1::ListNodePipeliningRequest {
        window: Some(v1::Window {
            target: Some(mission(mission_id)),
            ..Default::default()
        }),
    };
    let listed = within(plan.list_node_pipelining(request)).await?;
    let listed = listed.into_inner();
    assert!(listed.page.is_some() && listed.at.is_some());
    Ok(listed.rows)
}

async fn row(plan: &mut Plan, id: &str) -> v1::NodePipelining {
    let mut rows = list(plan, MISSION).await.expect("list").into_iter();
    rows.find(|row| row.node_id == id).expect("row")
}

/// `N` conflicts with the final commit of `P`, whose contract moved on as well.
async fn conflicted(name: &str) -> (World, String, String) {
    let (world, c1) = World::stacked(name, seam(N, &[N_FILE])).await;
    world.commit(N, &[(P_FILE, "one\nlane\nthree\n"), (N_FILE, "n\n")]);
    let f1 = world.commit(P, &[(P_FILE, "one\nfinal\nthree\n")]);
    world.publish(P, 1).await;
    world.finish(P, &f1).await;
    world.drain().await;
    (world, c1, f1)
}

#[tokio::test]
async fn the_list_reports_conflicts_and_bumps() {
    let (world, c1, f1) = conflicted("pipe-rpc-list").await;
    let live = Live::start(&world).await;
    let mut owner = live.owner(&world);

    let rows = list(&mut owner, MISSION).await.expect("list");
    let ids: Vec<&str> = rows.iter().map(|row| row.node_id.as_str()).collect();
    assert_eq!(ids, [N, P]);
    let [lane, upstream] = rows.as_slice() else {
        panic!("two rows");
    };
    assert!(upstream.code_ready && upstream.upstreams.is_empty());
    assert_eq!(upstream.code_ready_sha, c1);
    assert_eq!(upstream.code_ready_branch.as_deref(), Some(P));
    assert_eq!(upstream.final_sha.as_deref(), Some(f1.as_str()));

    assert!(!lane.code_ready && !lane.reconcile_running);
    assert_eq!(lane.state(), v1::ReconcileStateKind::NeedsReconcile);
    let recorded = world.refusal(N, P);
    assert!(recorded.detail.contains("the lane conflicts with"));
    let expected = v1::NodeUpstream {
        prerequisite_id: P.to_owned(),
        speculative: true,
        base_sha: c1,
        final_sha: Some(f1),
        state: Some(v1::ReconcileStateKind::NeedsReconcile as i32),
        reconciled_sha: None,
        reason: "contract_bumped".to_owned(),
        detail: recorded.detail,
        paths: vec![P_FILE.to_owned()],
        paths_total: 1,
        bumped_contracts: vec![v1::ContractBump {
            name: api(P),
            consumed: 1,
            published: 2,
        }],
    };
    assert_eq!(lane.upstreams, [expected]);
    assert!(list(&mut owner, "other").await.expect("list").is_empty());
}

#[tokio::test]
async fn the_owner_reconciles_and_watches_it_run() {
    let (world, _, f1) = conflicted("pipe-rpc-reconcile").await;
    let live = Live::start(&world).await;
    let mut owner = live.owner(&world);
    world.git(N, &["merge", "-q", "-X", "theirs", "-m", "by hand", &f1]);
    let by_hand = world.tip(N);

    let request = v1::ReconcileUpstreamRequest {
        meta: meta(node(N), world.node(N).revision),
    };
    let sent = within(owner.reconcile_upstream(request.clone())).await;
    let receipt = sent.expect("accepted").into_inner();
    assert_accepted(&receipt);
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
    assert_eq!(
        receipt.result.as_ref().expect("ref").kind,
        "plan_reconciles"
    );
    assert!(row(&mut owner, N).await.reconcile_running);
    let queued = world.reconcile_rows("1");
    let replayed = within(owner.reconcile_upstream(request)).await;
    assert_eq!(replayed.expect("replay").into_inner(), receipt);
    assert_eq!(world.reconcile_rows("1"), queued, "a replay queues nothing");

    world.drain().await;
    let lane = row(&mut owner, N).await;
    assert!(!lane.reconcile_running);
    assert_eq!(lane.state(), v1::ReconcileStateKind::Reconciled);
    let reconciled = lane.upstreams[0].reconciled_sha.as_deref();
    assert_eq!(reconciled, Some(by_hand.as_str()));

    let stale = v1::ReconcileUpstreamRequest {
        meta: meta(node(N), 1),
    };
    let stale = within(owner.reconcile_upstream(stale)).await;
    let stale = stale.expect("receipt").into_inner();
    assert_eq!(issue(&stale), Some(v1::IssueCode::RevisionConflict));
}

#[tokio::test]
async fn an_agent_without_the_tool_is_refused() {
    let (world, _, _) = conflicted("pipe-rpc-refused").await;
    let live = Live::start(&world).await;
    let id = "implementer-n";
    let mut implementer = live.agent(&world, id, "implementer").await;
    let queued = world.reconcile_rows("1");
    let mut meta = meta(node(N), 0);
    meta.as_mut().expect("meta").device_id = agent_device_id(id);
    let request = v1::ReconcileUpstreamRequest { meta };
    let refused = within(implementer.reconcile_upstream(request)).await;
    let refused = refused.expect_err("refused");
    assert_eq!(refused.code(), Code::PermissionDenied, "{refused:?}");
    assert!(refused.message().contains("lane_complete"), "{refused:?}");
    assert_eq!(world.reconcile_rows("1"), queued);

    let own = list(&mut implementer, MISSION).await.expect("own mission");
    assert_eq!(own.len(), 2);
    let foreign = list(&mut implementer, "other").await;
    let foreign = foreign.expect_err("another mission");
    assert_eq!(foreign.code(), Code::PermissionDenied, "{foreign:?}");
}
