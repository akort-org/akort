//! The reasoning efforts a listing advertises reach the model rows and stay with the account that listed them.

use super::*;

fn with_efforts(key: &str, efforts: &[&str]) -> DiscoveredModel {
    DiscoveredModel {
        efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
        ..model(key, key)
    }
}

fn stored(host: &Host, id: &str) -> (Vec<String>, u64) {
    let row = host.0.get::<v1::Model>(id).expect("the model");
    (row.effort_keys.clone(), revision(&row.r#ref))
}

/// A complete answer of account "a" on sable-1.
fn answer(host: &mut Host, models: &[DiscoveredModel]) {
    let keys = models.iter().map(|model| model.model_key.clone()).collect();
    let accounts = [("a".to_owned(), AccountModels::Exactly(keys))].into();
    host.install("sable-1", models, Some(&accounts), false);
}

#[test]
fn a_model_row_follows_the_efforts_of_its_listing() {
    let mut host = Host::new();
    host.install(
        "quill-1",
        &[with_efforts("m", &["low", "high"])],
        None,
        true,
    );
    assert_eq!(
        stored(&host, "quill-1/m"),
        (vec!["low".to_owned(), "high".to_owned()], 1)
    );
    let before = host.rows();
    host.install(
        "quill-1",
        &[with_efforts("m", &["low", "high"])],
        None,
        true,
    );
    assert_eq!(host.rows(), before, "the same efforts write nothing");
    host.install("quill-1", &[with_efforts("m", &["high"])], None, true);
    assert_eq!(stored(&host, "quill-1/m"), (vec!["high".to_owned()], 2));
    host.install("quill-1", &[with_efforts("m", &[])], None, true);
    assert_eq!(stored(&host, "quill-1/m"), (Vec::new(), 3));
}

#[test]
fn an_account_turned_off_and_on_again_keeps_the_efforts_of_its_models() {
    let mut host = Host::new();
    host.account("a", "sable-1", Active);
    answer(&mut host, &[with_efforts("x", &["low", "high"])]);
    host.account("a", "sable-1", Disabled);
    assert_eq!(host.models("sable-1"), Vec::<&str>::new());
    host.account("a", "sable-1", Active);
    let (efforts, _) = stored(&host, "sable-1/x");
    assert_eq!(efforts, ["low", "high"]);
    assert!(!needs_sync(&host.0, "env", "sable-1"));
}

#[test]
fn a_partial_answer_keeps_the_efforts_of_the_models_it_leaves_out() {
    let mut host = Host::new();
    host.account("a", "sable-1", Active);
    let first = [with_efforts("x", &["low"]), with_efforts("y", &["low"])];
    answer(&mut host, &first);
    let some = AccountModels::AtLeast(["y".to_owned()].into());
    let accounts = [("a".to_owned(), some)].into();
    host.install("sable-1", &[with_efforts("y", &[])], Some(&accounts), false);
    assert_eq!(stored(&host, "sable-1/x").0, ["low"]);
    assert_eq!(stored(&host, "sable-1/y").0, Vec::<String>::new());
}
