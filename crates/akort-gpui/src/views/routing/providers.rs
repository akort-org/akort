//! Providers by how they are connected, read from the snapshot.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderEntry {
    pub(super) key: String,
    pub(super) label: String,
    /// Accounts ready over total, or used slots for slot-based endpoints.
    pub(super) stat: Option<String>,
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

fn account_stat(snapshot: &StoreSnapshot, harness_key: &str) -> Option<String> {
    let accounts: Vec<&v1::Account> = snapshot
        .accounts
        .values()
        .filter(|a| same_provider(&a.harness_key, harness_key))
        .collect();
    if accounts.is_empty() {
        return None;
    }
    let slots: Option<Vec<(u64, u64)>> = accounts
        .iter()
        .map(|a| a.slots_used.zip(a.slots_total))
        .collect();
    if let Some(slots) = slots {
        let (used, total) = slots
            .iter()
            .fold((0, 0), |acc, s| (acc.0 + s.0, acc.1 + s.1));
        return Some(format!("{used}/{total} slots"));
    }
    let ready = accounts
        .iter()
        .filter(|a| {
            a.status
                .is_none_or(|s| s == v1::AccountLifecycleStatus::AccountStatusActive as i32)
        })
        .count();
    Some(format!("{ready}/{}", accounts.len()))
}

pub(super) fn provider_groups(snapshot: &StoreSnapshot) -> ProviderGroups {
    let mut groups = ProviderGroups::default();
    for row in build_matrix_rows(snapshot, &HashMap::new()) {
        let entry = ProviderEntry {
            stat: account_stat(snapshot, &row.harness_key),
            key: row.harness_key,
            label: row.label,
        };
        match row.group {
            MatrixFilter::Connected | MatrixFilter::CustomAcp => groups.connected.push(entry),
            MatrixFilter::Disabled => groups.off.push(entry),
            _ => groups.available.push(entry),
        }
    }
    let mut unlisted: Vec<&str> = snapshot
        .accounts
        .values()
        .map(|a| a.harness_key.as_str())
        .filter(|key| !key.is_empty())
        .filter(|key| !snapshot.harnesses.keys().any(|row| same_provider(row, key)))
        .collect();
    unlisted.sort_unstable();
    unlisted.dedup();
    groups
        .connected
        .extend(unlisted.into_iter().map(|key| ProviderEntry {
            key: key.to_owned(),
            label: provider_label(snapshot, key),
            stat: account_stat(snapshot, key),
        }));
    groups
}

pub(super) fn resolve_provider(snapshot: &StoreSnapshot, selected: &str) -> Option<String> {
    account_setup::resolve_account_target(snapshot, selected).map(|target| target.harness)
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
        .unwrap_or_else(|| account_setup::provider_title(key).unwrap_or(key).to_owned())
}

pub(in crate::views) fn provider_name(session: &DesktopSession, key: &str) -> String {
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
        assert_eq!(groups.connected[0].stat.as_deref(), Some("1/2"));
        assert_eq!(groups.available[0].key, "cursor");
        assert_eq!(groups.available[0].stat, None);
        assert_eq!(groups.off[0].key, "pi");
    }

    #[test]
    fn unknown_selection_resolves_to_the_first_connected_provider() {
        let snap = snapshot();
        assert_eq!(resolve_provider(&snap, "cursor").as_deref(), Some("cursor"));
        assert_eq!(resolve_provider(&snap, "gone").as_deref(), Some("claude"));
        assert_eq!(resolve_provider(&StoreSnapshot::default(), "codex"), None);
    }

    #[test]
    fn slot_based_accounts_report_slots() {
        let mut snap = snapshot();
        Arc::make_mut(&mut snap.accounts).insert(
            "slots".to_owned(),
            v1::Account {
                harness_key: "cursor".to_owned(),
                slots_used: Some(3),
                slots_total: Some(4),
                ..Default::default()
            },
        );
        assert_eq!(account_stat(&snap, "cursor").as_deref(), Some("3/4 slots"));
    }
}
