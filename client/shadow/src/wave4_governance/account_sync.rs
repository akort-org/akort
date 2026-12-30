//! The demo's account sources and their mirror into the routable accounts, as the daemon's `sync_routable_account_in_tx` keeps it.

use akort_accounts::account_name::account_home_path;

use super::{
    ACCOUNTS_ROOT, Binding, GovernanceState, account_secret_ref, source_id, stored_source,
};
use crate::atlas::HARNESS_LOCAL_V1;
use crate::v1::AccountLifecycleStatus as Status;
use crate::v1::event::Change;
use crate::world::{World, bump};
use crate::{Rejection, ShadowControls, issue, v1};

/// The harness key a source's provider routes under.
fn harness_for_provider(provider: &str) -> &str {
    match provider {
        "local_v1" => HARNESS_LOCAL_V1,
        other => other,
    }
}

/// Reports an account without a source, which nothing may use.
pub(super) fn report_missing_source(account_id: &str) {
    tracing::error!(
        code = "account_without_source",
        account_id,
        "an account has no account source; it is refused"
    );
}

impl GovernanceState {
    pub(super) fn is_listed(&self, account_id: &str) -> bool {
        !(self.seeded_unlisted && self.seeded.contains(account_id))
    }

    /// The account's place in the sign-in order; `None` when its source is missing or off.
    pub(crate) fn sign_in_order(&self, account_id: &str) -> Option<(u32, &str)> {
        let Some(source) = self.sources.get(account_id) else {
            report_missing_source(account_id);
            return None;
        };
        source.enabled.then(|| (source.priority, source_id(source)))
    }
}

impl ShadowControls {
    /// Whether the host lists the sources it was seeded with; without them it looks like a first run. `true` when this changed.
    pub fn list_seeded_sources(&self, listed: bool) -> bool {
        let mut w = self.shared.world.lock();
        std::mem::replace(&mut w.governance.seeded_unlisted, !listed) == listed
    }
}

/// Seeds the source of an account that already exists: its own home, or a keyed endpoint at `keyed_endpoint`.
pub(crate) fn seed_account_source(
    w: &mut World,
    provider: &str,
    account_id: &str,
    label: &str,
    priority: u32,
    keyed_endpoint: Option<&str>,
) {
    let (binding, upstream_identity) = match keyed_endpoint {
        None => (
            Binding::Local {
                home_path: account_home_path(ACCOUNTS_ROOT, provider, account_id),
            },
            format!("local:{provider}:{account_id}"),
        ),
        Some(address) => (
            Binding::Custom {
                base_url: address.to_owned(),
                secret_ref: Some(account_secret_ref("keychain", provider, account_id)),
            },
            format!("custom:{account_id}"),
        ),
    };
    let source = v1::AccountSource {
        harness_key: provider.to_owned(),
        label: label.to_owned(),
        priority,
        enabled: true,
        upstream_identity,
        ..Default::default()
    };
    let row = stored_source(&source, &binding, account_id, 1);
    w.governance.sources.insert(account_id.to_owned(), row);
    w.governance.seeded.insert(account_id.to_owned());
}

/// The daemon's check that a new source's id does not name an account of another harness.
pub(super) fn ensure_harness_fits(
    w: &World,
    source: &v1::AccountSource,
    id: &str,
) -> Result<(), Rejection> {
    let harness_key = harness_for_provider(&source.harness_key);
    match w.accounts.get(id) {
        Some(rec) if rec.account.harness_key != harness_key => {
            Err(issue(v1::IssueCode::InvalidArgument))
        }
        _ => Ok(()),
    }
}

/// Stores a checked source row and mirrors it into its account.
pub(super) fn store_source(w: &mut World, row: v1::AccountSource) {
    sync_routable_account(w, &row);
    w.governance.sources.insert(source_id(&row).to_owned(), row);
}

fn sync_routable_account(w: &mut World, row: &v1::AccountSource) {
    let id = source_id(row);
    let harness_key = harness_for_provider(&row.harness_key);
    let label = if row.label.is_empty() { id } else { &row.label };
    let added = !w.accounts.contains_key(id);
    if added {
        let pool = w.pools.values().find(|p| p.harness_key == harness_key);
        let pool_key = pool.map_or_else(|| format!("pool-{harness_key}"), |p| p.pool_key.clone());
        w.insert_account(harness_key, &pool_key, id, label);
    }
    let Some(rec) = w.accounts.get_mut(id) else {
        tracing::error!(account_id = id, "a new account was not stored; not synced");
        return;
    };
    if rec.account.harness_key != harness_key {
        tracing::warn!(
            account_id = id,
            "an account source id names an account of another harness; not synced"
        );
        return;
    }
    if added {
        rec.account.health = Some(v1::AccountHealth::Unknown as i32);
    }
    rec.account.label = label.to_owned();
    let current = rec.account.status.and_then(|s| Status::try_from(s).ok());
    let status = match current {
        _ if !row.enabled => Status::AccountStatusDisabled,
        Some(held @ (Status::AccountStatusCooldown | Status::AccountStatusDraining)) => held,
        _ => Status::AccountStatusActive,
    };
    rec.account.status = Some(status as i32);
    bump(&mut rec.account.r#ref);
    let account = rec.account.clone();
    let shown = format!("{label} · {}", rec.pool_key);
    w.labels.insert(format!("account:{id}"), shown);
    w.emit(Change::Account(account));
    sync_account_count(w, harness_key);
}

/// The daemon's `usable::sync_account_count`: a harness counts its accounts that are neither disabled nor disconnected.
fn sync_account_count(w: &mut World, harness_key: &str) {
    let unusable = [
        Some(Status::AccountStatusDisabled as i32),
        Some(Status::AccountStatusDisconnected as i32),
    ];
    let count = w
        .accounts
        .values()
        .filter(|rec| rec.account.harness_key == harness_key)
        .filter(|rec| !unusable.contains(&rec.account.status))
        .count() as u64;
    if let Some(harness) = w.harnesses.get_mut(harness_key)
        && harness.account_count != count
    {
        harness.account_count = count;
        bump(&mut harness.r#ref);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ShadowBackend;
    use crate::atlas::{
        ACCOUNT_CLAUDE_MAX, ACCOUNT_CLAUDE_TEAM, HARNESS_CLAUDE, POOL_CLAUDE, claude_route,
    };
    use crate::client::AkortClient;

    fn atlas() -> ShadowControls {
        ShadowBackend::atlas().1
    }

    fn source(w: &World, id: &str) -> v1::AccountSource {
        w.governance.sources[id].clone()
    }

    #[test]
    fn every_seeded_account_has_a_matching_source() {
        let controls = atlas();
        let w = controls.shared.world.lock();
        assert_eq!(w.accounts.len(), 7);
        assert!(w.accounts.keys().eq(w.governance.sources.keys()));
        for (id, rec) in &w.accounts {
            let source = source(&w, id);
            assert_eq!(source.label, rec.account.label);
            assert_eq!(
                harness_for_provider(&source.harness_key),
                rec.account.harness_key
            );
            assert!(source.enabled && source.generation == 1, "{id}");
            assert!(Binding::checked(&source, id).is_ok(), "{id}");
        }
    }

    #[tokio::test]
    async fn a_first_run_lists_only_the_sources_added_since() {
        let (client, controls) = ShadowBackend::atlas();
        let ids = async || {
            let request = v1::ListAccountSourcesRequest::default();
            let listed = client.list_account_sources(request).await.expect("listed");
            let hint = listed.page.and_then(|page| page.total_count_hint);
            assert_eq!(hint, Some(listed.rows.len() as u64));
            let rows = listed.rows.iter();
            rows.map(|row| source_id(row).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids().await.len(), 7);
        assert!(!controls.list_seeded_sources(true), "they are listed");
        assert!(controls.list_seeded_sources(false));
        assert!(ids().await.is_empty());
        {
            let mut w = controls.shared.world.lock();
            let mut added = source(&w, ACCOUNT_CLAUDE_MAX);
            added.r#ref.as_mut().expect("a ref").id = "claude-new".into();
            store_source(&mut w, added);
        }
        assert_eq!(ids().await, ["claude-new"]);
        assert!(controls.list_seeded_sources(true));
        assert_eq!(ids().await.len(), 8);
    }

    #[test]
    fn the_sign_in_order_picks_and_a_source_that_is_off_or_missing_does_not_admit() {
        let controls = atlas();
        let mut w = controls.shared.world.lock();
        let best = |w: &World| w.best_account(POOL_CLAUDE, &[]);
        assert_eq!(best(&w).as_deref(), Some(ACCOUNT_CLAUDE_MAX));
        let mut last = source(&w, ACCOUNT_CLAUDE_MAX);
        last.priority = 200;
        store_source(&mut w, last);
        assert_eq!(best(&w).as_deref(), Some(ACCOUNT_CLAUDE_TEAM));
        let mut off = source(&w, ACCOUNT_CLAUDE_TEAM);
        off.enabled = false;
        w.governance.sources.insert(ACCOUNT_CLAUDE_TEAM.into(), off);
        assert_eq!(best(&w).as_deref(), Some(ACCOUNT_CLAUDE_MAX));
        w.governance.sources.remove(ACCOUNT_CLAUDE_MAX);
        assert_eq!(best(&w), None);
        for id in [ACCOUNT_CLAUDE_MAX, ACCOUNT_CLAUDE_TEAM] {
            let named = w.resolve_route_account(&claude_route(), Some(id));
            let code = named.expect_err("refused").code;
            assert_eq!(code, Some(v1::IssueCode::GateBlocked as i32));
        }
    }

    #[test]
    fn a_stored_source_moves_its_accounts_label_status_and_the_harness_count() {
        let controls = atlas();
        let mut w = controls.shared.world.lock();
        let mut row = source(&w, ACCOUNT_CLAUDE_MAX);
        row.label = "Renamed".into();
        row.enabled = false;
        store_source(&mut w, row.clone());
        let account = w.accounts[ACCOUNT_CLAUDE_MAX].account.clone();
        assert_eq!(account.label, "Renamed");
        assert_eq!(account.status, Some(Status::AccountStatusDisabled as i32));
        assert_eq!(w.harnesses[HARNESS_CLAUDE].account_count, 1);
        row.enabled = true;
        store_source(&mut w, row);
        let account = w.accounts[ACCOUNT_CLAUDE_MAX].account.clone();
        assert_eq!(account.status, Some(Status::AccountStatusActive as i32));
        assert_eq!(w.harnesses[HARNESS_CLAUDE].account_count, 2);
    }
}
