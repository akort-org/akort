use std::sync::Arc;

use super::*;

const HERE: &str = "env-here";
const THERE: &str = "env-there";

fn row(host: &str, efforts: &[&str]) -> v1::Model {
    v1::Model {
        harness_key: "codex".to_owned(),
        model_key: "gpt".to_owned(),
        host_environment_id: host.to_owned(),
        effort_keys: efforts.iter().map(|key| (*key).to_owned()).collect(),
        ..Default::default()
    }
}

fn two_hosts() -> StoreSnapshot {
    let models = [
        ("codex/gpt".to_owned(), row(HERE, &["low", "high"])),
        ("codex:env-there/gpt".to_owned(), row(THERE, &["max"])),
    ];
    StoreSnapshot {
        environment_id: HERE.to_owned(),
        models: Arc::new(models.into()),
        ..StoreSnapshot::default()
    }
}

fn route(host: &str, effort: Option<&str>) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: host.to_owned(),
        harness_key: "codex".to_owned(),
        model_key: "gpt".to_owned(),
        effort_key: effort.map(str::to_owned),
        ..Default::default()
    }
}

fn labels(choices: &[EffortChoice]) -> Vec<&str> {
    choices.iter().map(|choice| choice.label.as_str()).collect()
}

#[test]
fn each_host_offers_its_own_list_and_an_empty_host_is_this_machine() {
    let snapshot = two_hosts();
    let on = |host: &str| choices(&snapshot, "codex", "gpt", host);
    assert_eq!(labels(&on(HERE)), ["Default", "Low", "High"]);
    assert_eq!(labels(&on(THERE)), ["Default", "Max"]);
    assert_eq!(on(""), on(HERE));
    assert!(on("env-other").is_empty());
    assert!(choices(&snapshot, "claude", "gpt", HERE).is_empty());
}

#[test]
fn a_row_without_a_host_stands_in_for_a_host_without_its_own() {
    let mut snapshot = two_hosts();
    Arc::make_mut(&mut snapshot.models).insert("any".to_owned(), row("", &["medium"]));
    let on = |host: &str| choices(&snapshot, "codex", "gpt", host);
    assert_eq!(labels(&on("env-other")), ["Default", "Medium"]);
    assert_eq!(labels(&on(THERE)), ["Default", "Max"]);
}

#[test]
fn a_value_the_new_host_does_not_list_is_marked_and_refused() {
    let snapshot = two_hosts();
    let here = route(HERE, Some("high"));
    assert_eq!(refusal(&snapshot, &here), None);

    let there = route(THERE, Some("high"));
    let shown = choices_for(&snapshot, Some(&there), Some("high"));
    assert_eq!(labels(&shown), ["Default", "Max", "High (not supported)"]);
    let chosen = selected_choice(&shown, Some("high")).expect("it is still shown");
    assert!(!chosen.is_supported);
    assert!(refusal(&snapshot, &there).is_some_and(|why| why.contains("High")));

    let none = choices_for(&snapshot, None, Some("high"));
    assert_eq!(labels(&none), ["Default", "High (not supported)"]);
    assert!(choices_for(&snapshot, None, None).is_empty());
}

#[test]
fn a_click_goes_through_the_supported_values_only() {
    let snapshot = two_hosts();
    let here = choices_for(&snapshot, Some(&route(HERE, None)), None);
    assert_eq!(next_choice(&here, None).as_deref(), Some("low"));
    assert_eq!(next_choice(&here, Some("low")).as_deref(), Some("high"));
    assert_eq!(next_choice(&here, Some("high")), None);

    let there = choices_for(&snapshot, Some(&route(THERE, None)), Some("high"));
    assert_eq!(next_choice(&there, Some("max")), None);
    assert_eq!(next_choice(&there, Some("high")), None);
}
