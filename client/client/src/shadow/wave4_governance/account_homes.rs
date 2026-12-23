//! Sign-in folders for the demo's accounts, on demand so `atlas()` starts without sources like a new daemon.

use akort_proto::account_name::account_home_path;

use super::{ACCOUNTS_ROOT, Binding, stored_source};
use crate::shadow::world::World;
use crate::v1;

/// Accounts that take agents come first in the sign-in order; one that already has a source is left as it is.
pub(in crate::shadow) fn seed_account_homes(w: &mut World, harness_key: &str) {
    let active = Some(v1::AccountLifecycleStatus::AccountStatusActive as i32);
    let mut accounts: Vec<(bool, String, String)> = w
        .accounts
        .iter()
        .filter(|(id, rec)| {
            rec.account.harness_key == harness_key && !w.governance.sources.contains_key(*id)
        })
        .map(|(id, rec)| {
            (
                rec.account.status != active,
                rec.account.label.clone(),
                id.clone(),
            )
        })
        .collect();
    accounts.sort();
    let taken = w
        .governance
        .sources
        .values()
        .filter(|source| source.harness_key == harness_key)
        .map(|source| source.priority.saturating_add(1))
        .max()
        .unwrap_or(0);
    for ((_, label, id), priority) in accounts.into_iter().zip(taken..) {
        let source = v1::AccountSource {
            kind: Some(v1::AccountSourceKind::Local as i32),
            harness_key: harness_key.to_owned(),
            label,
            priority,
            enabled: true,
            upstream_identity: format!("{id}@example.com"),
            home_path: Some(account_home_path(ACCOUNTS_ROOT, harness_key, &id)),
            ..Default::default()
        };
        match Binding::checked(&source, &id) {
            Ok(binding) => {
                let row = stored_source(&source, &binding, &id, 1);
                w.governance.sources.insert(id, row);
            }
            Err(issue) => {
                tracing::warn!(account = %id, ?issue, "a demo account got no sign-in folder");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::client::AkortClient;
    use crate::shadow::ShadowBackend;
    use crate::shadow::atlas::HARNESS_CODEX;
    use crate::v1;

    async fn homes(client: &ShadowBackend) -> Vec<(String, String)> {
        let request = v1::ListAccountSourcesRequest::default();
        let listed = client.list_account_sources(request).await.expect("listed");
        let row = |s: v1::AccountSource| (s.label, s.home_path.unwrap_or_default());
        listed.rows.into_iter().map(row).collect()
    }

    #[tokio::test]
    async fn codex_accounts_get_folders_below_the_demo_root_only_when_asked() {
        let (client, controls) = ShadowBackend::atlas();
        assert!(homes(&client).await.is_empty());
        controls.seed_account_homes(HARNESS_CODEX);
        controls.seed_account_homes(HARNESS_CODEX);
        let root = super::ACCOUNTS_ROOT;
        let path = |id: &str| super::account_home_path(root, HARNESS_CODEX, id);
        let expected = [
            ("North", crate::shadow::atlas::ACCOUNT_NORTH),
            ("Team", crate::shadow::atlas::ACCOUNT_CODEX_TEAM),
            ("Studio", crate::shadow::atlas::ACCOUNT_CODEX_STUDIO),
        ]
        .map(|(label, id)| (label.to_owned(), path(id)));
        assert_eq!(homes(&client).await, expected);
    }
}
