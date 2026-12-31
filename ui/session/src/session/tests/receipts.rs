//! Receipt outcomes, and the RPCs stop and restart dispatch.

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, MISSION_LIVE, THREAD_MAP_VIEW};
use akort_client::{AkortStore, Command};

use crate::session::{
    AgentTarget, OperationalStopKind, ReceiptOutcome, agent, bootstrap_store, classify_receipt,
    operational_stop_kind,
};
use crate::v1;

#[test]
fn a_reason_written_as_a_sentence_is_shown_alone_and_a_code_is_not() {
    let blocked = |reason: &str| {
        let receipt = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                provider: Some(v1::ProviderError {
                    reason_code: reason.to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        classify_receipt("send", &receipt)
    };
    let sentence = "Every connected account is busy or rate limited. Try again shortly.";
    for (reason, shown) in [
        (sentence, sentence),
        ("quota_exhausted", "send: blocked (quota_exhausted)"),
        (
            "resume refused: gone",
            "send: blocked (resume refused: gone)",
        ),
        ("v1.2.", "send: blocked (v1.2.)"),
    ] {
        assert_eq!(blocked(reason), ReceiptOutcome::Rejected(shown.to_owned()));
    }
}

#[tokio::test]
async fn operational_stop_and_restart_dispatch_real_rpcs() {
    use akort_client::shadow::atlas::{AGENT_ANDROID_TESTS, AGENT_PR_WATCH, ENV_LOCAL};
    use akort_client::{BackendMode, DeviceScope, connect};

    let connected = connect(BackendMode::Shadow)
        .await
        .expect("shadow backend connects");
    let store = AkortStore::new(
        connected.client,
        DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        },
    );
    bootstrap_store(&store).await.expect("store bootstraps");
    let snap = store.snapshot();

    assert_eq!(
        operational_stop_kind(snap.agents.get(AGENT_PR_WATCH)),
        OperationalStopKind::Watcher
    );
    assert_eq!(
        operational_stop_kind(snap.agents.get(AGENT_MAP_VIEW)),
        OperationalStopKind::Subtree
    );
    assert_eq!(
        operational_stop_kind(snap.agents.get(AGENT_ANDROID_TESTS)),
        OperationalStopKind::SingleAgent
    );

    let watcher_target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_PR_WATCH.to_owned(),
        thread_id: snap.agents[AGENT_PR_WATCH].thread_id.clone(),
    };
    let watcher_receipt = agent::set_watcher_enabled_rpc(&store, &watcher_target, false)
        .await
        .expect("set_watcher returns receipt");
    assert_eq!(
        classify_receipt("stop watcher", &watcher_receipt),
        ReceiptOutcome::Completed
    );

    let map_target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_MAP_VIEW.to_owned(),
        thread_id: THREAD_MAP_VIEW.to_owned(),
    };
    let restart_req = agent::build_restart_agent_request(&store, &map_target);
    let restart_receipt = store
        .submit(Command::RestartAgent(restart_req))
        .await
        .expect("restart_agent returns receipt");
    assert_eq!(
        classify_receipt("restart agent", &restart_receipt),
        ReceiptOutcome::Accepted
    );

    let stop_req = agent::build_stop_subtree_request(
        &store,
        &map_target,
        snap.agents
            .get(AGENT_MAP_VIEW)
            .and_then(|a| a.r#ref.clone()),
    );
    let stop_receipt = store
        .submit(Command::StopSubtree(stop_req))
        .await
        .expect("stop_subtree returns receipt");
    assert_eq!(
        classify_receipt("stop subtree", &stop_receipt),
        ReceiptOutcome::Completed
    );
    store.close();
}
