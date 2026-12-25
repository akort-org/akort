//! Providers by how they are connected, read from the snapshot.

use akort_ui_session::providers::provider_title;

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderEntry {
    pub(super) key: String,
    pub(super) label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ProviderGroups {
    pub(super) connected: Vec<ProviderEntry>,
    pub(super) available: Vec<ProviderEntry>,
    pub(super) off: Vec<ProviderEntry>,
}

/// The registry and the account tables spell the local provider differently.
pub(super) fn same_provider(a: &str, b: &str) -> bool {
    normalize_account_harness(a) == normalize_account_harness(b)
}

/// Providers that have accounts or sign-in sources but no registry row.
pub(super) fn unlisted_providers(snapshot: &StoreSnapshot) -> Vec<String> {
    let accounts = snapshot.accounts.values().map(|a| &a.harness_key);
    let sources = snapshot.account_sources.values().map(|s| &s.harness_key);
    let mut unlisted: Vec<String> = Vec::new();
    for key in accounts.chain(sources).filter(|key| !key.is_empty()) {
        let known = snapshot.harnesses.keys().chain(&unlisted);
        if !known.into_iter().any(|row| same_provider(row, key)) {
            unlisted.push(key.clone());
        }
    }
    unlisted.sort_unstable();
    unlisted
}

pub(super) fn provider_groups(snapshot: &StoreSnapshot) -> ProviderGroups {
    let mut groups = ProviderGroups::default();
    for row in build_matrix_rows(snapshot, &HashMap::new()) {
        let entry = ProviderEntry {
            key: row.harness_key,
            label: row.label,
        };
        match row.group {
            MatrixFilter::Connected | MatrixFilter::CustomAcp => groups.connected.push(entry),
            MatrixFilter::Disabled => groups.off.push(entry),
            _ => groups.available.push(entry),
        }
    }
    groups.connected.extend(
        unlisted_providers(snapshot)
            .into_iter()
            .map(|key| ProviderEntry {
                label: provider_label(snapshot, &key),
                key,
            }),
    );
    groups
}

pub(super) fn provider_label(snapshot: &StoreSnapshot, key: &str) -> String {
    snapshot
        .harnesses
        .get(key)
        .or_else(|| {
            snapshot
                .harnesses
                .values()
                .find(|h| same_provider(&h.harness_key, key))
        })
        .map(|h| h.label.clone())
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| provider_title(snapshot, key))
}

pub(crate) fn provider_name(session: &DesktopSession, key: &str) -> String {
    provider_label(&session.snapshot, key)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn snapshot() -> StoreSnapshot {
        let mut snap = StoreSnapshot::default();
        for (key, connection) in [
            ("claude", v1::HarnessConnection::Connected),
            ("cursor", v1::HarnessConnection::Available),
            ("pi", v1::HarnessConnection::Disabled),
        ] {
            Arc::make_mut(&mut snap.harnesses).insert(
                key.to_owned(),
                v1::Harness {
                    harness_key: key.to_owned(),
                    label: key.to_uppercase(),
                    connection: Some(connection as i32),
                    ..Default::default()
                },
            );
        }
        for (id, status) in [
            ("a", v1::AccountLifecycleStatus::AccountStatusActive),
            ("b", v1::AccountLifecycleStatus::AccountStatusCooldown),
        ] {
            Arc::make_mut(&mut snap.accounts).insert(
                id.to_owned(),
                v1::Account {
                    harness_key: "claude".to_owned(),
                    label: id.to_owned(),
                    status: Some(status as i32),
                    ..Default::default()
                },
            );
        }
        snap
    }

    #[test]
    fn provider_list_reflects_only_the_snapshot() {
        assert_eq!(
            provider_groups(&StoreSnapshot::default()),
            ProviderGroups::default()
        );
        let groups = provider_groups(&snapshot());
        assert_eq!(groups.connected.len(), 1);
        assert_eq!(groups.connected[0].label, "CLAUDE");
        assert_eq!(groups.available[0].key, "cursor");
        assert_eq!(groups.off[0].key, "pi");
    }

    #[test]
    fn providers_known_only_by_their_accounts_are_listed_once() {
        let mut snap = snapshot();
        Arc::make_mut(&mut snap.accounts).insert(
            "gpu".to_owned(),
            v1::Account {
                harness_key: "local-v1".to_owned(),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snap.account_sources).insert(
            "gpu".to_owned(),
            v1::AccountSource {
                harness_key: "local_v1".to_owned(),
                ..Default::default()
            },
        );
        assert_eq!(unlisted_providers(&snap), ["local-v1"]);
        assert_eq!(provider_groups(&snap).connected.len(), 2);
    }

    #[test]
    fn provider_label_is_the_registrys_then_the_hosts_then_the_key() {
        use super::matrix_data::tests::{harness, provider, snapshot};

        let mut unnamed = harness("quiet", "quiet");
        unnamed.label.clear();
        let mut renamed = provider("loud", &[]);
        renamed.label = "Host name".to_owned();
        let snap = snapshot(
            vec![unnamed, harness("loud", "loud")],
            vec![provider("quiet", &[]), renamed, provider("bare", &[])],
        );
        assert_eq!(provider_label(&snap, "loud"), "Loud");
        assert_eq!(provider_label(&snap, "quiet"), "Quiet");
        assert_eq!(provider_label(&snap, "bare"), "Bare");
        assert_eq!(provider_label(&snap, "unheard"), "unheard");
    }
}
