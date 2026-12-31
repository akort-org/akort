use std::sync::Arc;

use super::super::role_chain::available_routes;
use super::super::role_save::build_fallback_policy_save;
use super::*;

const HERE: &str = "env-here";
const THERE: &str = "env-there";
const ROLE: &str = "implementer";

/// One model on two hosts, which publish different efforts.
fn two_hosts() -> StoreSnapshot {
    let model = |host: &str, efforts: &[&str]| v1::Model {
        harness_key: "codex".to_owned(),
        model_key: "gpt".to_owned(),
        label: "GPT".to_owned(),
        host_environment_id: host.to_owned(),
        effort_keys: efforts.iter().map(|key| (*key).to_owned()).collect(),
        ..Default::default()
    };
    let harness = v1::Harness {
        harness_key: "codex".to_owned(),
        label: "Codex".to_owned(),
        connection: Some(v1::HarnessConnection::Connected as i32),
        ..Default::default()
    };
    let pool = v1::Pool {
        pool_key: "pool".to_owned(),
        harness_key: "codex".to_owned(),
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
        ..StoreSnapshot::default()
    }
}

fn draft_with(snapshot: &StoreSnapshot, host: &str) -> PolicyDraft {
    let mut draft = PolicyDraft::default();
    let routes = available_routes(snapshot, &draft);
    draft.chain = routes
        .into_iter()
        .filter(|route| route.environment_id == host)
        .collect();
    assert_eq!(draft.chain.len(), 1);
    draft
}

fn offered(snapshot: &StoreSnapshot, draft: &PolicyDraft) -> Vec<Option<String>> {
    let choices = effort::choices_for(snapshot, Some(&on_its_host(&draft.chain[0])), None);
    choices.into_iter().map(|choice| choice.key).collect()
}

#[test]
fn each_route_offers_the_efforts_of_its_own_host() {
    let snapshot = two_hosts();
    let keys = |keys: &[&str]| -> Vec<Option<String>> {
        let named = keys.iter().map(|key| Some((*key).to_owned()));
        std::iter::once(None).chain(named).collect()
    };
    let here = draft_with(&snapshot, HERE);
    assert_eq!(offered(&snapshot, &here), keys(&["low", "high"]));
    let there = draft_with(&snapshot, THERE);
    assert_eq!(offered(&snapshot, &there), keys(&["max"]));
    let mut unnamed = here;
    unnamed.chain[0].environment_id = ENV_LOCAL.to_owned();
    assert_eq!(offered(&snapshot, &unnamed), keys(&["low", "high"]));
}

#[test]
fn a_chosen_effort_reaches_the_saved_policy() {
    let snapshot = two_hosts();
    let mut draft = draft_with(&snapshot, HERE);
    let high = Some("high".to_owned());
    assert!(try_set_effort(&snapshot, ROLE, &mut draft, 0, high.clone()));
    assert_eq!(unsupported_effort(&snapshot, &draft), None);
    let (policy, entries) = build_fallback_policy_save(&snapshot, ROLE, &draft);
    assert_eq!(policy.primary.expect("a first route").effort_key, high);
    let route = entries[0].route.as_ref().expect("a route");
    assert_eq!(route.effort_key, high);
}

#[test]
fn an_effort_the_host_does_not_publish_blocks_the_save_until_it_is_changed() {
    let snapshot = two_hosts();
    let mut draft = draft_with(&snapshot, THERE);
    draft.chain[0].effort_key = Some("high".to_owned());
    assert_eq!(
        unsupported_effort(&snapshot, &draft),
        None,
        "the stored order is not sent again"
    );
    draft.mark_chain_edited();
    let reason = unsupported_effort(&snapshot, &draft).expect("a reason");
    assert!(
        reason.starts_with("Codex, GPT does not support"),
        "{reason}"
    );
    assert_eq!(draft.chain[0].effort_key.as_deref(), Some("high"));

    assert!(try_set_effort(&snapshot, ROLE, &mut draft, 0, None));
    assert_eq!(unsupported_effort(&snapshot, &draft), None);
}

#[test]
fn two_entries_never_become_the_same_route() {
    let snapshot = two_hosts();
    let mut draft = draft_with(&snapshot, HERE);
    let mut thorough = draft.chain[0].clone();
    thorough.effort_key = Some("high".to_owned());
    draft.chain.push(thorough);
    let high = Some("high".to_owned());
    assert!(!try_set_effort(&snapshot, ROLE, &mut draft, 0, high));
    let low = Some("low".to_owned());
    assert!(try_set_effort(&snapshot, ROLE, &mut draft, 0, low));
}
