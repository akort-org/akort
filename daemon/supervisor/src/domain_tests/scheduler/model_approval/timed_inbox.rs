//! An inbox whose delivery failed goes out at its retry time, whatever happens to the agent's route before that.

use akort_daemon_mission::mission::{fail_dispatched, waves};

use super::parked_switch::{idle_beside_a_gated_model, submit_gated_switch};
use super::queue_effects::send_mode;
use super::queued_work::{claim, owner_meta, target_of};
use super::second_blocker::{close, is_parked};
use super::start_gate::host;
use super::*;
use crate::daemon::Actor;
use crate::watchers;

fn retry_at(daemon: &AkortDaemon, agent: &str) -> Option<i64> {
    daemon.read(|s| s.internal.agents[agent].wake_retry_at_ms)
}

/// Fails the delivery of a notice to the idle `agent`; returns its retry time.
async fn fail_notice(daemon: &AkortDaemon, agent: &str) -> i64 {
    let id = agent.to_owned();
    host(daemon, move |tx| {
        waves::enqueue_system_wake(tx, &id, "probe", "probe".into(), None)
    })
    .await;
    let (_, wake, _) = claim(daemon, agent).await;
    let settlement = wake.settlement();
    host(daemon, move |tx| {
        fail_dispatched(tx, settlement, "refused".into(), None)
    })
    .await;
    assert_eq!(send_outbox_count(daemon, agent).await, 0);
    retry_at(daemon, agent).expect("a retry time")
}

async fn stay_on_pin(daemon: &AkortDaemon, agent: &str, pin: &v1::Pin) {
    let stay = v1::SetAgentRouteRequest {
        meta: owner_meta(target_of(daemon, agent), 0),
        agent_id: agent.to_owned(),
        target_route: pin.route.clone(),
        context_policy: Some(ContextPolicy::Keep as i32),
        apply_timing: Some(RouteApplyTiming::Immediate as i32),
        expected_generation: pin.generation,
        target_account_key: Some(pin.account_key.clone()),
    };
    let stayed = daemon.submit(&Actor::owner(), stay).await.expect("stay");
    assert_eq!(rejected_with(&stayed), None, "{stayed:?}");
}

/// The inbox is still there with `at` untouched, and maintenance sends it once, at that time and not before.
async fn assert_sent_at(daemon: &AkortDaemon, agent: &str, at: i64, what: &str) {
    assert_eq!(send_outbox_count(daemon, agent).await, 0, "{what}");
    assert_eq!(retry_at(daemon, agent), Some(at), "{what}");
    for (ms, sends) in [(at - 1, 0), (at, 1), (at, 1)] {
        let now = chrono::DateTime::from_timestamp_millis(ms).expect("time");
        let armed = watchers::rearm_released_wakes(daemon, now).await;
        armed.expect("maintenance");
        assert_eq!(send_outbox_count(daemon, agent).await, sends, "{what}");
    }
}

#[tokio::test]
async fn settling_a_gated_switch_does_not_send_a_failed_inbox_before_its_time() {
    for stay in [true, false] {
        let (daemon, dir) = seeded_daemon("timed-inbox");
        let (agent, pin) = idle_beside_a_gated_model(&daemon).await;
        let at = fail_notice(&daemon, &agent).await;
        submit_gated_switch(&daemon, &agent, &pin).await;
        if stay {
            stay_on_pin(&daemon, &agent, &pin).await;
        } else {
            let denied = decide(&daemon, &agent, false).await;
            assert_eq!(rejected_with(&denied), None, "{denied:?}");
        }
        assert!(!is_parked(&daemon, &agent), "stay={stay}");
        assert_sent_at(&daemon, &agent, at, &format!("stay={stay}")).await;
        close(daemon, &dir);
    }
}

#[tokio::test]
async fn a_send_that_routes_its_agent_is_not_refused_over_a_failed_inbox() {
    let (daemon, dir) = seeded_daemon("timed-inbox-route");
    let (agent, _) = idle_beside_a_gated_model(&daemon).await;
    let at = fail_notice(&daemon, &agent).await;
    let id = agent.clone();
    host(&daemon, move |tx| {
        tx.remove::<v1::Pin>(&id);
        Ok(())
    })
    .await;
    let sent = send_mode(&daemon, &agent, None).await;
    assert_eq!(rejected_with(&sent), None, "{sent:?}");
    assert_eq!(send_outbox_count(&daemon, &agent).await, 1);
    assert_eq!(retry_at(&daemon, &agent), Some(at));
    close(daemon, &dir);
}
