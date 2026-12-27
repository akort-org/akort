use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_ui_session::test_support::test_session;
use gpui::TestAppContext;

use super::*;

const MODELS: [(&str, &str); 4] = [
    ("claude-fable-5-2", "Fable 5.2"),
    ("claude-haiku-5-5", "Haiku 5.5"),
    ("claude-opus-5-6", "Opus 5.6"),
    ("claude-sonnet-5-6", "Sonnet 5.6"),
];

/// The route labels with one active Claude account of the given health.
fn labels(health: v1::AccountHealth, cx: &mut TestAppContext) -> Vec<String> {
    let mut snapshot = StoreSnapshot::default();
    Arc::make_mut(&mut snapshot.harnesses).insert(
        "claude".to_owned(),
        v1::Harness {
            harness_key: "claude".to_owned(),
            label: "Claude Code".to_owned(),
            connection: Some(v1::HarnessConnection::Connected as i32),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snapshot.pools).insert(
        "claude-pool".to_owned(),
        v1::Pool {
            pool_key: "claude-pool".to_owned(),
            harness_key: "claude".to_owned(),
            ..Default::default()
        },
    );
    Arc::make_mut(&mut snapshot.accounts).insert(
        "fresh".to_owned(),
        v1::Account {
            harness_key: "claude".to_owned(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            health: Some(health as i32),
            ..Default::default()
        },
    );
    for (model_key, label) in MODELS {
        Arc::make_mut(&mut snapshot.models).insert(
            model_key.to_owned(),
            v1::Model {
                model_key: model_key.to_owned(),
                harness_key: "claude".to_owned(),
                label: label.to_owned(),
                ..Default::default()
            },
        );
    }
    let session = test_session(cx, true);
    session.update(cx, |session, _| {
        session.snapshot = Arc::new(snapshot);
        let routes = available_starting_routes(session, "");
        routes.into_iter().map(|choice| choice.label).collect()
    })
}

#[gpui::test]
fn a_fresh_account_offers_every_model_with_opus_as_the_default(cx: &mut TestAppContext) {
    let expected = [
        "Default · Opus 5.6",
        "Sonnet 5.6 · Claude Code",
        "Haiku 5.5 · Claude Code",
        "Fable 5.2 · Claude Code",
    ];
    for health in [v1::AccountHealth::Unknown, v1::AccountHealth::Healthy] {
        assert_eq!(labels(health, cx), expected, "{health:?}");
    }
}

#[gpui::test]
fn a_failing_account_offers_no_model(cx: &mut TestAppContext) {
    for health in [v1::AccountHealth::Degraded, v1::AccountHealth::Unhealthy] {
        assert_eq!(labels(health, cx), ["Default route"], "{health:?}");
    }
}
