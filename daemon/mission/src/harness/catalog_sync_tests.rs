use akort_daemon_kernel::provider_catalog::ProviderCatalog;

use super::*;
use crate::harness::effective_capabilities;
use crate::storage::run_detached;
use crate::test_support::two_made_up_providers;

/// "quill-1" is an installed CLI provider and "sable-1" an installed local endpoint.
struct Host(DaemonState);

impl Host {
    fn new() -> Self {
        let mut host = Self(DaemonState::default());
        host.install(two_made_up_providers());
        host
    }

    fn install(&mut self, providers: std::sync::Arc<ProviderCatalog>) {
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
                ..Default::default()
            });
            sync_harness(tx, &harness)
        });
    }

    fn list(&mut self, harness: &str, keys: &[&str], complete: bool) {
        let models: Vec<_> = keys.iter().map(|key| model(key, key)).collect();
        self.run(|tx| install_listing(tx, harness, &models, complete));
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

fn model(key: &str, label: &str) -> DiscoveredModel {
    DiscoveredModel {
        model_key: key.into(),
        label: label.into(),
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
    host.install(two_made_up_providers());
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
    assert!(!needs_sync(&host.0, "quill-1"));
    host.run(|tx| {
        tx.put(v1::Account {
            r#ref: Some(tx.make_ref("accounts", "a", 1)),
            harness_key: "quill-1".into(),
            status: Some(Active as i32),
            ..Default::default()
        });
        Ok(())
    });
    assert!(needs_sync(&host.0, "quill-1"));
    // The account mirror counts by itself, which leaves the connection and the cells behind.
    host.run(|tx| {
        sync_account_count(tx, "quill-1");
        Ok(())
    });
    assert!(needs_sync(&host.0, "quill-1"));
    host.run(|tx| sync_harness(tx, "quill-1"));
    assert!(!needs_sync(&host.0, "quill-1"));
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
    host.install(std::sync::Arc::new(ProviderCatalog::new(entries).unwrap()));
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
    host.list("quill-1", &["old", "pinned", "kept"], true);
    host.run(|tx| {
        store_models(tx, "quill-1", "other-env", &[model("far", "Far")], false)?;
        tx.put(v1::Pin {
            agent_id: "agent".into(),
            route: Some(v1::RouteTarget {
                harness_key: "quill-1".into(),
                model_key: "pinned".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        Ok(())
    });
    host.list("quill-1", &["kept", "new"], false);
    assert_eq!(
        host.models("quill-1"),
        ["far", "kept", "new", "old", "pinned"]
    );
    host.list("quill-1", &["kept", "new"], true);
    assert_eq!(host.models("quill-1"), ["far", "kept", "new", "pinned"]);
    assert_eq!(host.harness("quill-1").model_count, 4);
    let cells = host.0.rows::<CapabilityRow>().values();
    assert_eq!(cells.filter(|row| row.model_key == "old").count(), 0);
}

#[test]
fn a_repeated_or_nameless_model_is_stored_once_or_not_at_all() {
    let mut host = Host::new();
    let listing = [model("m", "First"), model("m", "Second"), model(" ", "")];
    host.run(|tx| install_listing(tx, "quill-1", &listing, true));
    let before = host.rows();
    host.run(|tx| install_listing(tx, "quill-1", &listing, true));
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
    host.install(two_made_up_providers());
    assert!(host.0.rows::<v1::Harness>().is_empty());
    assert!(discovery_accounts(&host.0, "quill-1").is_err());
}
