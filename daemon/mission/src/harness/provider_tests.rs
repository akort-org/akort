use akort_daemon_kernel::provider_catalog::ProviderCatalog;

use crate::storage::run_detached;
use crate::test_support::two_made_up_providers;

use super::*;

/// Decides on a detached state that knows only the two made-up providers.
fn with_providers<R>(decide: impl FnOnce(&mut Tx) -> R) -> R {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        tx.install_providers(two_made_up_providers());
        Ok(decide(tx))
    })
    .expect("no storage error")
    .expect("accepted")
}

fn put(tx: &mut Tx, adapter_key: &str) {
    let connected = HarnessConnection::Connected;
    let harness = new_harness(tx, adapter_key, "", adapter_key, connected);
    tx.put(harness);
}

fn model() -> DiscoveredModel {
    DiscoveredModel {
        model_key: "m".into(),
        label: "M".into(),
        efforts: Vec::new(),
    }
}

fn cells(tx: &Tx, harness_key: &str) -> Vec<(CapabilitySupport, String)> {
    effective_capabilities(tx.state(), harness_key, "")
        .into_iter()
        .map(|cell| (cell.support(), cell.reason))
        .collect()
}

#[test]
fn a_registered_harness_is_labelled_by_its_installed_provider() {
    with_providers(|tx| {
        for (kind, label) in [
            ("quill-1", "Quill · h-quill-1"),
            ("acp", "Custom ACP · h-acp"),
            ("nobody", "Adapter · h-nobody"),
        ] {
            let id = format!("h-{kind}");
            let request = v1::RegisterHarnessRequest {
                config_ref: Some(v1::Ref {
                    kind: kind.into(),
                    id: id.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert!(register_harness(tx, &request).is_ok());
            assert_eq!(tx.get::<v1::Harness>(&id).unwrap().label, label);
        }
    });
}

#[test]
fn capabilities_come_from_the_installed_provider() {
    with_providers(|tx| {
        put(tx, "quill-1");
        put(tx, "nobody");
        let supported = (CapabilitySupport::Supported, String::new());
        assert_eq!(cells(tx, "quill-1"), vec![supported; 9]);
        let unknown = (CapabilitySupport::Unknown, String::new());
        assert_eq!(cells(tx, "nobody"), vec![unknown; 9]);
    });
}

#[test]
fn only_the_memory_cell_carries_the_note_of_the_provider() {
    let mut entries = two_made_up_providers().entries().to_vec();
    entries[0].meta.turn_notes = &[("tools", "Not sent."), ("low_memory", "One process.")];
    let catalog = ProviderCatalog::new(entries).unwrap();
    with_providers(|tx| {
        tx.install_providers(std::sync::Arc::new(catalog));
        put(tx, "quill-1");
        let reasons: Vec<_> = cells(tx, "quill-1")
            .into_iter()
            .map(|cell| cell.1)
            .collect();
        assert_eq!(reasons, ["", "", "", "", "", "", "", "", "One process."]);
    });
}

#[test]
fn only_a_local_endpoint_waits_for_its_models() {
    with_providers(|tx| {
        for key in ["quill-1", "sable-1"] {
            put(tx, key);
        }
        assert_eq!(cells(tx, "quill-1")[0].1, "");
        assert_eq!(cells(tx, "sable-1")[0].1, "local_discovery_pending");
        for (key, verified) in [("quill-1", false), ("sable-1", true)] {
            let harness = install_models(tx, key, "env", &[model()]).unwrap();
            assert_eq!(harness.handshake_verified, verified, "{key}");
        }
        assert_eq!(cells(tx, "sable-1")[0].1, "");
    });
}

#[test]
fn only_a_custom_acp_harness_connects_by_its_handshake() {
    with_providers(|tx| {
        for (key, expected) in [
            ("acp", HarnessConnection::Connected),
            ("quill-1", HarnessConnection::Available),
        ] {
            let harness = new_harness(tx, key, "", key, HarnessConnection::Available);
            tx.put(harness);
            let harness = complete_handshake(tx, key, true, true).unwrap();
            assert_eq!(harness.connection(), expected, "{key}");
        }
        assert_eq!(
            cells(tx, "acp")[8],
            (
                CapabilitySupport::Partial,
                "Depends on whether the custom ACP binary multiplexes sessions.".into()
            )
        );
    });
}
