//! A route to a linked host is refused before anything is written (A3).

use super::*;
use crate::scheduler::initial_route::{Assessed, assess};
use crate::scheduler::{InFlight, apply_manual_route_switch, pin_initial_route};
use crate::state::AgentMeta;
use crate::storage::run_detached;

const AGENT: &str = "a1";

fn route(environment_id: &str, mode: RouteExecutionMode) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: environment_id.into(),
        harness_key: "codex".into(),
        model_key: "gpt".into(),
        pool_key: "pool".into(),
        execution_mode: Some(mode as i32),
        ..Default::default()
    }
}

fn remote() -> v1::RouteTarget {
    route("studio", RouteExecutionMode::RemoteInferenceLocalExecution)
}

fn with_agent(body: impl FnOnce(&mut Tx)) {
    run_detached(
        &mut DaemonState::default(),
        "env",
        chrono::Utc::now(),
        |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", AGENT, 1)),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            let meta = AgentMeta {
                turn_settled: true,
                ..Default::default()
            };
            tx.internal().agents.insert(AGENT.into(), meta);
            body(tx);
            Ok(())
        },
    )
    .expect("ledger")
    .expect("body");
}

fn assert_refused(refusal: &Rejection) {
    assert_eq!(refusal.code(), Some(IssueCode::GateBlocked));
    let provider = refusal.issue().provider.as_ref().expect("a reason");
    assert_eq!(
        provider.reason_code,
        "models on a linked host cannot be used yet"
    );
}

fn assert_nothing_reserved(tx: &Tx) {
    assert!(tx.internal_ref().inference_reservations.is_empty());
    let kinds = ["inference_slot_reserve", "inference_slot_release"];
    assert!(!tx.has_staged_outbox_for(("agents", AGENT), &kinds));
}

#[test]
fn only_remote_inference_is_refused_and_it_stays_a_valid_route() {
    let local = route("env", RouteExecutionMode::LocalExecution);
    assert!(refuse_remote_inference(&local).is_ok());
    assert_refused(&refuse_remote_inference(&remote()).unwrap_err());
    assert_eq!(
        validate_route(&remote(), "env").expect("valid"),
        RouteExecutionMode::RemoteInferenceLocalExecution
    );
}

#[test]
fn a_first_pin_on_a_linked_host_is_refused() {
    with_agent(|tx| {
        let in_flight = InFlight::read(tx, AGENT).expect("in flight");
        let assessed = assess(tx, &in_flight, AGENT, &remote()).expect("assessed");
        let Assessed::Refused(why) = assessed else {
            panic!("a remote route was not refused");
        };
        assert_eq!(why, REMOTE_INFERENCE_REASON);
        assert_refused(&pin_initial_route(tx, AGENT, &remote()).unwrap_err());
        assert!(tx.get::<v1::Pin>(AGENT).is_none());
        assert_nothing_reserved(tx);
    });
}

#[test]
fn a_manual_switch_to_a_linked_host_leaves_the_pin_and_its_slot_alone() {
    with_agent(|tx| {
        let pin = v1::Pin {
            r#ref: Some(tx.make_ref("pins", AGENT, 1)),
            agent_id: AGENT.into(),
            route: Some(route("env", RouteExecutionMode::LocalExecution)),
            account_key: "work".into(),
            generation: 1,
            inference_slot_lease_id: Some("lease-1".into()),
            ..Default::default()
        };
        tx.put(pin.clone());
        let keep = v1::ContextPolicy::Keep;
        let refused =
            apply_manual_route_switch(tx, AGENT, remote(), "work", keep, Some(&pin), "test");
        assert_refused(&refused.unwrap_err());
        assert_eq!(tx.get::<v1::Pin>(AGENT), Some(&pin));
        assert_nothing_reserved(tx);
    });
}
