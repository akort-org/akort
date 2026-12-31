use akort_daemon_kernel::provider_catalog::ProviderCatalog;

use super::*;
use crate::error::Rejection;
use crate::harness::effective_capabilities;
use crate::routing::accounts::usable;
use crate::storage::run_detached;
use crate::test_support::two_made_up_providers;

mod efforts;

/// "quill-1" is an installed CLI provider and "sable-1" an installed local endpoint.
struct Host(DaemonState);

impl Host {
    fn new() -> Self {
        let mut host = Self(DaemonState::default());
        host.boot(two_made_up_providers());
        host
    }

    fn boot(&mut self, providers: std::sync::Arc<ProviderCatalog>) {
        self.run(|tx| {
            tx.install_providers(providers);
            sync_catalog(tx)
        });
    }

    fn run<R>(&mut self, decide: impl FnOnce(&mut Tx) -> Result<R, Rejection>) -> R {
        run_detached(&mut self.0, "env", chrono::Utc::now(), decide)
            .expect("no storage error")
            .expect("accepted")
    }

    fn account(&mut self, key: &str, harness: &str, status: v1::AccountLifecycleStatus) {
        let (key, harness) = (key.to_owned(), harness.to_owned());
        self.run(move |tx| {
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", &key, 1)),
                harness_key: harness.clone(),
                status: Some(status as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal().accounts.entry(key).or_default();
            sync_harness(tx, &harness)
        });
    }

    fn list(&mut self, harness: &str, keys: &[&str], complete: bool) {
        let models: Vec<_> = keys.iter().map(|key| model(key, key)).collect();
        self.install(harness, &models, None, complete);
    }

    fn install(
        &mut self,
        harness: &str,
        models: &[DiscoveredModel],
        accounts: Option<&BTreeMap<String, AccountModels>>,
        complete: bool,
    ) {
        let listing = Listing {
            models,
            accounts,
            complete,
        };
        self.run(|tx| install_listing(tx, harness, &listing));
    }

    /// A listing of sable-1 out of one answer per account; `None` failed.
    fn answers(&mut self, answers: &[(&str, Option<&[&str]>)]) {
        let said = |(key, served): &(&str, Option<&[&str]>)| {
            let served = match served {
                Some(keys) => {
                    AccountModels::Exactly(keys.iter().map(|key| (*key).to_owned()).collect())
                }
                None => AccountModels::Failed,
            };
            ((*key).to_owned(), served)
        };
        let accounts = answers.iter().map(said).collect();
        let named = answers.iter().filter_map(|(_, served)| *served).flatten();
        let models: Vec<_> = named.map(|key| model(key, key)).collect();
        self.install("sable-1", &models, Some(&accounts), false);
    }

    fn move_to(&mut self, account: &str, url: &str) {
        let endpoint = Some(crate::state::AccountEndpoint {
            url: url.into(),
            secret: None,
        });
        self.run(|tx| {
            let meta = tx.internal().accounts.get_mut(account).unwrap();
            meta.endpoint = endpoint;
            sync_harness(tx, "sable-1")
        });
    }

    fn offered(&self, harness: &str) -> Vec<&str> {
        let rows = self.0.rows::<v1::Model>().values();
        rows.filter(|row| row.harness_key == harness && is_offered(row))
            .map(|row| row.model_key.as_str())
            .collect()
    }

    fn takes(&self, account: &str, model: &str) -> bool {
        usable::may_serve(&self.0, account, &route("sable-1", model))
    }

    fn harness(&self, key: &str) -> &v1::Harness {
        self.0.get::<v1::Harness>(key).expect("registered")
    }

    fn models(&self, harness: &str) -> Vec<&str> {
        let rows = self.0.rows::<v1::Model>().values();
        rows.filter(|row| row.harness_key == harness)
            .map(|row| row.model_key.as_str())
            .collect()
    }

    /// Every row the sync owns, revisions and times included.
    fn rows(&self) -> String {
        let harnesses = self.0.rows::<v1::Harness>();
        let models = self.0.rows::<v1::Model>();
        format!(
            "{harnesses:?}{models:?}{:?}",
            self.0.rows::<CapabilityRow>()
        )
    }
}

/// A source row in this transaction's database; the schema's provider check does not know the made-up providers.
fn add_source(tx: &mut Tx, account: &str, provider: &str) {
    let sql = "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                 priority, enabled, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
               VALUES (?1, ?2, ?1, 'local', 0, 1, 'local_harness', '/home/' || ?1, 1, 0, 0)";
    tx.sql
        .pragma_update(None, "ignore_check_constraints", true)
        .expect("relax the checks");
    tx.sql
        .execute(sql, [account, provider])
        .expect("insert the source");
}

fn route(harness: &str, model: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        harness_key: harness.into(),
        model_key: model.into(),
        ..Default::default()
    }
}

fn pin(tx: &mut Tx, harness: &str, model: &str) {
    tx.put(v1::Pin {
        agent_id: format!("agent-{model}"),
        route: Some(route(harness, model)),
        ..Default::default()
    });
}

fn model(key: &str, label: &str) -> DiscoveredModel {
    DiscoveredModel {
        model_key: key.into(),
        label: label.into(),
        efforts: Vec::new(),
    }
}

use v1::AccountLifecycleStatus::{
    AccountStatusActive as Active, AccountStatusCooldown as Cooldown,
    AccountStatusDisabled as Disabled, AccountStatusDisconnected as Disconnected,
    AccountStatusDraining as Draining,
};

#[test]
fn boot_registers_every_provider_once_and_a_second_boot_writes_nothing() {
    let mut host = Host::new();
    let quill = host.harness("quill-1");
    assert_eq!(
        (quill.label.as_str(), quill.connection()),
        ("Quill", HarnessConnection::Available)
    );
    host.list("sable-1", &["m"], true);
    let before = host.rows();
    host.run(sync_catalog);
    host.list("sable-1", &["m"], true);
    host.list("sable-1", &["m"], false);
    assert_eq!(host.rows(), before);
}

#[test]
fn an_existing_harness_keeps_its_label_flags_and_disabled_connection() {
    let mut host = Host(DaemonState::default());
    host.run(|tx| {
        let mut harness = new_harness(
            tx,
            "quill-1",
            "Mine",
            "quill-1",
            HarnessConnection::Disabled,
        );
        harness.permission_reviewed = true;
        tx.put(harness);
        Ok(())
    });
    host.boot(two_made_up_providers());
    let kept = host.harness("quill-1").clone();
    assert_eq!((kept.label.as_str(), revision(&kept.r#ref)), ("Mine", 1));
    assert!(kept.permission_reviewed);
    host.account("a", "quill-1", Active);
    let synced = host.harness("quill-1");
    assert_eq!(synced.connection(), HarnessConnection::Disabled);
    assert_eq!(synced.account_count, 1);
}

#[test]
fn only_disabled_and_disconnected_accounts_do_not_count() {
    let mut host = Host::new();
    for (index, status) in [Active, Cooldown, Draining, Disabled, Disconnected]
        .into_iter()
        .enumerate()
    {
        host.account(&format!("a{index}"), "quill-1", status);
    }
    assert_eq!(host.harness("quill-1").account_count, 3);
    let accounts = discovery_accounts(&host.0, "quill-1").unwrap();
    let keys: Vec<_> = accounts.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, ["a0", "a1", "a2"]);
}

#[test]
fn needs_sync_agrees_with_what_a_sync_would_write() {
    let mut host = Host::new();
    assert!(!needs_sync(&host.0, "env", "quill-1"));
    host.run(|tx| {
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "a", 1)),
            harness_key: "quill-1".into(),
            status: Some(Active as i32),
            ..Default::default()
        });
        Ok(())
    });
    assert!(needs_sync(&host.0, "env", "quill-1"));
    // The account mirror counts by itself, which leaves the connection and the cells behind.
    host.run(|tx| {
        usable::sync_account_count(tx, "quill-1");
        Ok(())
    });
    assert!(needs_sync(&host.0, "env", "quill-1"));
    host.run(|tx| sync_harness(tx, "quill-1"));
    assert!(!needs_sync(&host.0, "env", "quill-1"));
    assert_eq!(
        host.harness("quill-1").connection(),
        HarnessConnection::Connected
    );
}

#[test]
fn a_local_endpoint_is_verified_by_its_listing_but_not_connected_without_an_account() {
    let mut host = Host::new();
    host.list("sable-1", &["m"], true);
    let sable = host.harness("sable-1");
    assert!(sable.handshake_verified);
    assert_eq!(sable.connection(), HarnessConnection::Available);
    host.account("a", "sable-1", Active);
    assert_eq!(
        host.harness("sable-1").connection(),
        HarnessConnection::Connected
    );
    assert_eq!(
        effective_capabilities(&host.0, "sable-1", "m")[0].reason,
        ""
    );
}

#[test]
fn a_held_provider_is_never_connected_and_says_why_it_lists_nothing() {
    let mut entries = two_made_up_providers().entries().to_vec();
    entries[0].held = Some("no safe login store".into());
    let mut host = Host(DaemonState::default());
    host.boot(std::sync::Arc::new(ProviderCatalog::new(entries).unwrap()));
    host.account("a", "quill-1", Active);
    let quill = host.harness("quill-1");
    assert_eq!(quill.connection(), HarnessConnection::Available);
    assert_eq!(
        discovery_accounts(&host.0, "quill-1"),
        Err("no safe login store".into())
    );
}

#[test]
fn only_a_complete_listing_prunes_and_never_a_pinned_or_foreign_model() {
    let mut host = Host::new();
    host.list(
        "quill-1",
        &["old", "pinned", "kept", "primary", "fallback"],
        true,
    );
    host.run(|tx| {
        add_models(tx, "quill-1", "other-env", &[model("far", "Far")])?;
        pin(tx, "quill-1", "pinned");
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", "p", 1)),
            primary: Some(route("quill-1", "primary")),
            ..Default::default()
        });
        tx.put(v1::FallbackEntry {
            r#ref: Some(tx.make_ref("fallback_entries", "p/1", 1)),
            route: Some(route("quill-1", "fallback")),
            ..Default::default()
        });
        Ok(())
    });
    host.list("quill-1", &["kept", "new"], false);
    assert_eq!(
        host.models("quill-1"),
        ["fallback", "far", "kept", "new", "old", "pinned", "primary"]
    );
    host.list("quill-1", &["kept", "new"], true);
    assert_eq!(
        host.models("quill-1"),
        ["fallback", "far", "kept", "new", "pinned", "primary"]
    );
    // What only a pin or a policy names is still known, but nobody new is sent there.
    assert_eq!(host.offered("quill-1"), ["far", "kept", "new"]);
    assert_eq!(
        effective_capabilities(&host.0, "quill-1", "pinned")[0].reason,
        "harness_not_connected"
    );
    assert_eq!(host.harness("quill-1").model_count, 6);
    host.list("quill-1", &["kept", "new", "pinned"], true);
    assert_eq!(host.offered("quill-1"), ["far", "kept", "new", "pinned"]);
    let cells = host.0.rows::<CapabilityRow>().values();
    assert_eq!(cells.filter(|row| row.model_key == "old").count(), 0);
}

#[test]
fn a_repeated_or_nameless_model_is_stored_once_or_not_at_all() {
    let mut host = Host::new();
    let listing = [model("m", "First"), model("m", "Second"), model(" ", "")];
    host.install("quill-1", &listing, None, true);
    let before = host.rows();
    host.install("quill-1", &listing, None, true);
    assert_eq!(host.rows(), before);
    let row = host.0.get::<v1::Model>("quill-1/m").unwrap();
    assert_eq!((row.label.as_str(), revision(&row.r#ref)), ("First", 1));
    assert_eq!(host.models("quill-1"), ["m"]);
}

#[test]
fn demo_data_is_left_alone() {
    let mut host = Host(DaemonState::default());
    host.run(|tx| {
        tx.internal().seeded_atlas = true;
        Ok(())
    });
    host.boot(two_made_up_providers());
    assert!(host.0.rows::<v1::Harness>().is_empty());
    assert!(discovery_accounts(&host.0, "quill-1").is_err());
}

#[test]
fn each_account_takes_only_the_models_it_said_it_serves() {
    let mut host = Host::new();
    for key in ["a", "b", "new"] {
        host.account(key, "sable-1", Active);
    }
    host.answers(&[("a", Some(&["x", "both"])), ("b", Some(&["y", "both"]))]);
    assert_eq!(host.models("sable-1"), ["both", "x", "y"]);
    let taken = |model: &str| ["a", "b", "new"].map(|account| host.takes(account, model));
    // An account that never answered is not known to lack anything.
    assert_eq!(taken("x"), [true, false, true]);
    assert_eq!(taken("y"), [false, true, true]);
    assert_eq!(taken("both"), [true, true, true]);
    // A model another host runs says nothing about the servers of this one.
    let remote = v1::RouteTarget {
        execution_mode: Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32),
        ..route("sable-1", "far")
    };
    assert!(usable::may_serve(&host.0, "a", &remote));
}

#[test]
fn a_failing_account_keeps_its_models_and_the_others_are_still_pruned() {
    let mut host = Host::new();
    for key in ["a", "b"] {
        host.account(key, "sable-1", Active);
    }
    host.answers(&[("a", Some(&["x", "old"])), ("b", Some(&["y"]))]);
    host.answers(&[("a", Some(&["x"])), ("b", None)]);
    assert_eq!(host.models("sable-1"), ["x", "y"]);
    assert!(!host.takes("a", "old") && host.takes("b", "y"));

    host.account("b", "sable-1", Disabled);
    assert_eq!(host.models("sable-1"), ["x"]);
    host.account("b", "sable-1", Active);
    assert_eq!(host.models("sable-1"), ["x", "y"]);
    let before = host.rows();
    host.answers(&[("a", Some(&["x"])), ("b", None)]);
    assert_eq!(host.rows(), before);
    assert!(!needs_sync(&host.0, "env", "sable-1"));

    // What the old address served says nothing about the new one.
    host.move_to("b", "http://127.0.0.1:2");
    assert_eq!(host.models("sable-1"), ["x"]);
    assert!(host.takes("b", "anything"));
}

#[test]
fn a_partial_answer_adds_to_what_the_account_said_before() {
    let mut host = Host::new();
    host.account("a", "sable-1", Active);
    host.answers(&[("a", Some(&["x"]))]);
    let some = AccountModels::AtLeast(["y".to_owned()].into());
    let accounts = [("a".to_owned(), some)].into();
    host.install("sable-1", &[model("y", "Y")], Some(&accounts), false);
    assert_eq!(host.models("sable-1"), ["x", "y"]);
    // It was cut short, so what it left out is unlisted, not refused.
    assert!(host.takes("a", "z"));
    assert!(usable::listed_model(&host.0, "a", &route("sable-1", "y")));
    assert!(!usable::listed_model(&host.0, "a", &route("sable-1", "z")));
    let unknown = [("a".to_owned(), AccountModels::Unknown)].into();
    host.install("sable-1", &[], Some(&unknown), false);
    assert!(host.takes("a", "z"));
}

#[test]
fn a_model_kept_for_a_pin_is_not_picked_for_a_new_agent() {
    let mut host = Host::new();
    host.account("a", "quill-1", Active);
    host.list("quill-1", &["kept"], true);
    let picks = |host: &mut Host, agent: &str| {
        let agent = agent.to_owned();
        host.run(move |tx| {
            add_source(tx, "a", "quill-1");
            let meta = tx.internal().accounts.get_mut("a").unwrap();
            meta.pool_key = "pool".into();
            (meta.aimd_window, meta.aimd_capacity) = (4, 4);
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent, 1)),
                role_key: "implementer".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            tx.internal()
                .agents
                .entry(agent.clone())
                .or_default()
                .mission_id = "mission".into();
            Ok(crate::mission::test_support::try_pin_migrated_route(
                tx, &agent, None, None,
            ))
        })
    };
    assert!(picks(&mut host, "first"));
    host.list("quill-1", &["scarce-new"], true);
    assert_eq!(host.models("quill-1"), ["kept", "scarce-new"]);
    assert!(picks(&mut host, "second"));
    let pinned = host.0.get::<v1::Pin>("second").unwrap().route.clone();
    assert_eq!(pinned.unwrap().model_key, "scarce-new");
}

#[test]
fn a_same_named_model_of_another_host_is_never_overwritten() {
    let mut host = Host::new();
    host.run(|tx| add_models(tx, "quill-1", "other-env", &[model("m", "Theirs")]));
    let theirs = host.0.get::<v1::Model>("quill-1/m").cloned();
    host.list("quill-1", &["m"], true);
    let own = host.0.get::<v1::Model>("quill-1:env/m").cloned().unwrap();
    assert_eq!(own.host_environment_id, "env");
    assert_eq!(own.r#ref.as_ref().unwrap().id, "quill-1:env/m");
    let before = host.rows();
    host.list("quill-1", &["m"], true);
    assert_eq!(host.rows(), before);
    host.list("quill-1", &["n"], true);
    assert_eq!(host.0.get::<v1::Model>("quill-1/m").cloned(), theirs);
    assert!(host.0.get::<v1::Model>("quill-1:env/m").is_none());
    // Their row still needs its cells.
    assert!(
        host.0
            .get::<CapabilityRow>(&capability_row_key("quill-1", "m", "tools"))
            .is_some()
    );
}

#[test]
fn a_model_named_like_another_one_on_this_host_keeps_its_own_row() {
    let mut host = Host::new();
    let names = ["env/m", "m", "m@env"];
    host.list("quill-1", &names, true);
    let before = host.rows();
    host.list("quill-1", &names, true);
    assert_eq!(host.rows(), before);
    assert_eq!(host.models("quill-1"), names);
}

#[test]
fn a_new_pin_prefers_the_account_that_listed_the_model() {
    let mut host = Host::new();
    for key in ["a-silent", "b-listed"] {
        host.account(key, "sable-1", Active);
        host.run(move |tx| {
            let meta = tx.internal().accounts.get_mut(key).unwrap();
            meta.pool_key = "pool".into();
            (meta.aimd_window, meta.aimd_capacity) = (4, 4);
            Ok(())
        });
    }
    host.answers(&[("a-silent", None), ("b-listed", Some(&["x"]))]);
    host.run(|tx| {
        for key in ["a-silent", "b-listed"] {
            add_source(tx, key, "sable-1");
        }
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "agent", 1)),
            role_key: "implementer".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        tx.internal()
            .agents
            .entry("agent".into())
            .or_default()
            .mission_id = "mission".into();
        Ok(crate::mission::test_support::try_pin_migrated_route(
            tx, "agent", None, None,
        ))
    });
    let pin = host.0.get::<v1::Pin>("agent").expect("pinned");
    assert_eq!(pin.account_key, "b-listed");
}

#[test]
fn one_listing_changes_the_harness_and_its_cells_once() {
    let mut host = Host::new();
    host.run(|tx| {
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "a", 1)),
            harness_key: "sable-1".into(),
            status: Some(Active as i32),
            ..Default::default()
        });
        tx.internal()
            .accounts
            .insert("a".into(), Default::default());
        Ok(())
    });
    // The count, the connection, the proof and the models all change here.
    host.answers(&[("a", Some(&["x"]))]);
    let sable = host.harness("sable-1");
    assert_eq!(sable.connection(), HarnessConnection::Connected);
    assert_eq!(revision(&sable.r#ref), 2);
}
