//! T26: advertised efforts are admitted; unlisted efforts and unknown models are refused.

use super::*;
use crate::storage::run_detached;

fn route(harness: &str, model: &str, effort: Option<&str>) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: "env-a".into(),
        harness_key: harness.into(),
        model_key: model.into(),
        pool_key: format!("pool-{harness}"),
        effort_key: effort.map(str::to_owned),
        ..Default::default()
    }
}

fn put_model(
    state: &mut DaemonState,
    id: &str,
    harness: &str,
    model: &str,
    host: &str,
    efforts: &[&str],
) {
    run_detached(state, "env-a", chrono::Utc::now(), |tx| {
        tx.put(v1::Model {
            r#ref: Some(tx.make_ref("models", id, 1)),
            harness_key: harness.into(),
            model_key: model.into(),
            label: model.into(),
            host_environment_id: host.into(),
            effort_keys: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
            ..Default::default()
        });
        Ok(())
    })
    .expect("storage")
    .expect("commit");
}

#[test]
fn advertised_effort_is_admitted_and_unlisted_or_unknown_is_refused() {
    let mut state = DaemonState::default();
    put_model(
        &mut state,
        "claude/claude-sonnet-5",
        "claude",
        "claude-sonnet-5",
        "env-a",
        &["low", "high"],
    );
    put_model(
        &mut state,
        "claude/claude-haiku-5",
        "claude",
        "claude-haiku-5",
        "env-a",
        &[],
    );

    // No effort named is always admitted, even for an unknown model.
    assert_eq!(
        effort_refusal(&state, &route("claude", "unknown-model", None), "env-a"),
        None
    );
    assert_eq!(
        effort_refusal(&state, &route("claude", "unknown-model", Some("")), "env-a"),
        None
    );

    // Advertised efforts pass; unlisted efforts and built-in/empty lists are refused.
    assert_eq!(
        effort_refusal(
            &state,
            &route("claude", "claude-sonnet-5", Some("low")),
            "env-a"
        ),
        None
    );
    assert_eq!(
        effort_refusal(
            &state,
            &route("claude", "claude-sonnet-5", Some("high")),
            "env-a"
        ),
        None
    );
    assert!(
        effort_refusal(
            &state,
            &route("claude", "claude-sonnet-5", Some("max")),
            "env-a"
        )
        .is_some()
    );
    assert!(
        effort_refusal(
            &state,
            &route("claude", "claude-haiku-5", Some("low")),
            "env-a"
        )
        .is_some()
    );
    assert!(
        effort_refusal(
            &state,
            &route("claude", "unknown-model", Some("low")),
            "env-a"
        )
        .is_some()
    );
}

#[test]
fn effort_lookup_matches_the_execution_environment_row() {
    let mut state = DaemonState::default();
    put_model(
        &mut state,
        "codex/gpt-6",
        "codex",
        "gpt-6",
        "env-a",
        &["low"],
    );
    put_model(
        &mut state,
        "codex:env-b/gpt-6",
        "codex",
        "gpt-6",
        "env-b",
        &["high"],
    );

    assert_eq!(
        effort_refusal(&state, &route("codex", "gpt-6", Some("low")), "env-a"),
        None
    );
    assert!(effort_refusal(&state, &route("codex", "gpt-6", Some("high")), "env-a").is_some());
    assert_eq!(
        effort_refusal(&state, &route("codex", "gpt-6", Some("high")), "env-b"),
        None
    );
    assert!(effort_refusal(&state, &route("codex", "gpt-6", Some("low")), "env-b").is_some());
    assert!(effort_refusal(&state, &route("codex", "gpt-6", Some("low")), "env-c").is_some());
}
