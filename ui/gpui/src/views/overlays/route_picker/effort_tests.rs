use std::sync::Arc;

use akort_ui_session::test_support::test_session;
use gpui::TestAppContext;

use super::*;

const HERE: &str = "env-here";
const THERE: &str = "env-there";
const AGENT: &str = "agent-switched";

/// One model on two hosts, which publish different efforts, and one account for it.
fn two_hosts() -> StoreSnapshot {
    let model = |host: &str, efforts: &[&str]| v1::Model {
        harness_key: "codex".to_owned(),
        model_key: "gpt".to_owned(),
        host_environment_id: host.to_owned(),
        effort_keys: efforts.iter().map(|key| (*key).to_owned()).collect(),
        ..Default::default()
    };
    let harness = v1::Harness {
        harness_key: "codex".to_owned(),
        connection: Some(v1::HarnessConnection::Connected as i32),
        ..Default::default()
    };
    let pool = v1::Pool {
        pool_key: "pool".to_owned(),
        harness_key: "codex".to_owned(),
        ..Default::default()
    };
    let account = v1::Account {
        harness_key: "codex".to_owned(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    };
    let models = [
        ("codex/gpt".to_owned(), model(HERE, &["low", "high"])),
        ("codex:env-there/gpt".to_owned(), model(THERE, &["max"])),
    ];
    StoreSnapshot {
        environment_id: HERE.to_owned(),
        models: Arc::new(models.into()),
        harnesses: Arc::new([("codex".to_owned(), harness)].into()),
        pools: Arc::new([("pool".to_owned(), pool)].into()),
        accounts: Arc::new([("account".to_owned(), account)].into()),
        ..StoreSnapshot::default()
    }
}

#[gpui::test]
fn an_effort_reaches_the_handoff_only_on_a_host_that_publishes_it(cx: &mut TestAppContext) {
    let snapshot = two_hosts();
    let candidates = build_route_candidates(&snapshot, None, "");
    let on = |host: &str| {
        let mut routes = candidates.iter();
        let route = routes.find(|route| route.environment_id == host);
        route.expect("a route per host")
    };
    assert_ne!(on(HERE).id, on(THERE).id);
    assert!(effort_row::offers_effort(&snapshot, &candidates));

    let session = test_session(cx, true);
    session.update(cx, |session, cx| {
        session.snapshot = Arc::new(snapshot);
        let mut switch = |session: &mut DesktopSession, host: &str| {
            session.route_picker_target_agent = Some(AGENT.to_owned());
            confirm_candidate(
                session,
                &on(host).with_effort(Some("high")),
                HandoffTiming::AfterCurrentTurn,
                HandoffContextMode::SmartSummary,
                cx,
            );
            let staged = session.staged_handoffs.get(AGENT);
            staged.map(|handoff| handoff.target_route.clone())
        };
        assert_eq!(switch(session, THERE), None, "it is not sent without it");
        let route = switch(session, HERE).expect("a staged switch");
        assert_eq!(route.environment_id, HERE);
        assert_eq!(route.effort_key.as_deref(), Some("high"));
    });
}
