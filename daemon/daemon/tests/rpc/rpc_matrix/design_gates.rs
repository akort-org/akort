use super::access::assert_code;
use super::*;

fn gates_of(mission_id: Option<&str>) -> v1::ListDesignGatesRequest {
    v1::ListDesignGatesRequest {
        window: Some(v1::Window {
            target: Some(v1::Target {
                mission_id: mission_id.map(str::to_owned),
                ..local()
            }),
            ..Default::default()
        }),
    }
}

#[tokio::test]
async fn design_gate_lists_follow_mission_scope() {
    let dir = TestDir::new("rpc-matrix-design-list");
    let live = Live::start(open_seeded(&dir, clock())).await;
    let live_mission = gates_of(Some(ids::MISSION_LIVE));
    let owned = live
        .plan(&live.owner())
        .list_design_gates(live_mission.clone())
        .await
        .expect("the owner lists the gates")
        .into_inner();
    let coordinator = Agent::mint(&live.daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let seen = live
        .plan(&coordinator.caller)
        .list_design_gates(live_mission.clone())
        .await
        .expect("a same-mission agent lists the gates")
        .into_inner();
    assert_eq!(seen.rows, owned.rows);

    let foreign = Agent::mint(&live.daemon, SR_ROOT, "coordinator").await;
    assert_code(
        live.plan(&foreign.caller)
            .list_design_gates(live_mission)
            .await,
        Code::PermissionDenied,
        "cross-mission ListDesignGates",
    );
    for missing in [None, Some("")] {
        assert_code(
            live.plan(&live.owner())
                .list_design_gates(gates_of(missing))
                .await,
            Code::InvalidArgument,
            "ListDesignGates without a mission",
        );
    }
    live.shutdown().await;
}
