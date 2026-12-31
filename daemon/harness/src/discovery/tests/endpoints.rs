//! Two real local servers with different models: each turn goes to the one that has its model.

use akort_provider_types::launch::TurnAttempt;
use akort_providers::pool::{LaunchSpec, Prepared, SessionBinding, SessionKey, TurnRequest};
use akort_providers::provider::RuntimeWiring;
use axum::Router;
use axum::routing::{get, post};
use tokio::sync::mpsc;

use super::*;
use crate::daemon::Actor;
use crate::mission::test_support::try_pin_migrated_route;
use crate::routing::accounts::{SourceBinding, register_source};
use crate::routing::endpoint_source::RouteEndpoints;
use crate::state::{AccountEndpoint, AgentMeta};

const TURN: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

/// The stored addresses, for a turn that did not pass the dispatch gate.
struct Ungated(Arc<RouteEndpoints>);

impl EndpointSource for Ungated {
    fn endpoint(&self, account_key: &str) -> Option<AccountEndpoint> {
        self.0.endpoint(account_key)
    }
}

/// Serves only `models` and reports the body of each turn it was sent.
async fn serve(models: &[&str]) -> (String, mpsc::UnboundedReceiver<String>) {
    let rows: Vec<_> = models
        .iter()
        .map(|id| serde_json::json!({ "id": id }))
        .collect();
    let list = serde_json::json!({ "data": rows }).to_string();
    let (turns, seen) = mpsc::unbounded_channel();
    let answer = move |body: String| async move {
        let _ = turns.send(body);
        ([("content-type", "text/event-stream")], TURN)
    };
    let app = Router::new()
        .route("/v1/models", get(move || async move { list }))
        .route("/v1/chat/completions", post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

/// Pins a new agent on `model` the way its first Send does, and names the chosen account.
async fn pinned(rig: &Rig, model: &'static str) -> String {
    rig.write(move |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", model, 1)),
            role_key: "implementer".into(),
            state: Some(v1::AgentState::Waiting as i32),
            execution_environment_id: tx.env.to_owned(),
            ..Default::default()
        });
        tx.internal().agents.insert(
            model.to_owned(),
            AgentMeta {
                mission_id: "mission".into(),
                ..Default::default()
            },
        );
        let pinned = try_pin_migrated_route(tx, model, Some("local-v1"), Some(model));
        assert!(pinned, "no account takes {model}");
    })
    .await;
    let pin = rig
        .daemon
        .read(|state| state.get::<v1::Pin>(model).cloned());
    let pin = pin.expect("pinned");
    assert_eq!(pin.route.expect("route").model_key, model);
    pin.account_key
}

async fn send(rig: &Rig, agent: &str, account: &str) {
    let provider = rig.registry.by_harness("local-v1").expect("installed");
    let runtime = provider.runtime(&RuntimeWiring {
        host: Arc::new(crate::process::ProcfsHost),
        observer: None,
        endpoints: Some(Arc::new(Ungated(rig.endpoints()))),
        permissions: Arc::new(akort_providers::permission::FakeBroker),
    });
    let key = SessionKey {
        agent_id: agent.into(),
        harness_key: "local-v1".into(),
        provider_key: "local-v1".into(),
        account_key: account.into(),
    };
    let binding = SessionBinding::fresh(Prepared::default());
    let spec = LaunchSpec {
        model: Some(agent.into()),
        ..Default::default()
    };
    let launch = runtime.spawn(&key, &spec, &binding).await.expect("spawn");
    let turn = TurnRequest {
        attempt: TurnAttempt {
            intent_key: format!("intent-{agent}"),
            turn_id: "turn-1".into(),
            turn_generation: 1,
        },
        thread_id: "thread".into(),
        text: "hello".into(),
        replay: None,
    };
    runtime.deliver_turn(&launch, &turn).await.expect("sent");
}

#[tokio::test]
async fn a_turn_goes_to_the_server_that_has_its_model() {
    let (first_url, mut first) = serve(&["alpha", "shared"]).await;
    let (second_url, mut second) = serve(&["beta", "shared"]).await;
    let mut rig = Rig::local();
    rig.account("gpu-1", "local_v1", &first_url, true).await;
    rig.account("gpu-2", "local_v1", &second_url, true).await;
    for (id, url) in [("gpu-1", first_url), ("gpu-2", second_url)] {
        rig.write(move |tx| {
            register_source(tx, "local_v1", id, id, 0, SourceBinding::Endpoint(&url))
                .expect("source");
        })
        .await;
    }
    rig.start().await;
    rig.until_models("local-v1", &["alpha", "beta", "shared"])
        .await;
    assert_eq!(pinned(&rig, "alpha").await, "gpu-1");
    assert_eq!(pinned(&rig, "beta").await, "gpu-2");
    send(&rig, "beta", "gpu-2").await;
    let turn = tokio::time::timeout(LIMIT, second.recv()).await;
    assert!(turn.expect("in time").expect("a turn").contains("beta"));
    assert!(first.try_recv().is_err(), "the other server was called");

    // Neither the Owner's own choice nor a restart gets around it.
    rig.restart().await;
    let request = v1::SetAgentRouteRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: rig.daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: Actor::owner().device,
        }),
        agent_id: "beta".into(),
        target_route: rig
            .daemon
            .read(|state| state.get::<v1::Pin>("beta").unwrap().route.clone()),
        target_account_key: Some("gpu-1".into()),
        expected_generation: 1,
        context_policy: Some(0),
        apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
    };
    let refused = rig.daemon.submit(&Actor::owner(), request).await;
    let issue = refused.expect("answered").issue.expect("refused");
    assert_eq!(issue.code(), v1::IssueCode::GateBlocked);
}
