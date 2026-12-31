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

    /// Whether the account has a source, on or off; a missing one is reported.
    pub(crate) fn has_source(&self, account_id: &str) -> bool {
        let found = self.sources.contains_key(account_id);
        if !found {
            report_missing_source(account_id);
        }
        found
    }

    /// What the account is reached through when no agent of its harness can use that.
    pub(crate) fn unsupported_binding(&self, account_id: &str) -> Option<&'static str> {
        let source = self.sources.get(account_id)?;
        crate::source_rules::unsupported_binding(source)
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

    /// Stores a source without the checks of `AddAccountSource`, to stand for a row made elsewhere; `false` when it lacks a field of its kind.
    pub fn put_account_source(&self, source: v1::AccountSource) -> bool {
        let id = source_id(&source).to_owned();
        let Ok(binding) = Binding::from_wire(&source) else {
            tracing::warn!(account_id = %id, "a source without its kind's fields is not stored");
            return false;
        };
        let row = stored_source(&source, &binding, &id, 1);
        store_source(&mut self.shared.world.lock(), row);
        true
    }

    /// Removes an account's source but keeps the account, to stand for corruption; `false` when it had none.
    pub fn drop_account_source(&self, account_id: &str) -> bool {
        let mut w = self.shared.world.lock();
        w.governance.seeded.remove(account_id);
        w.governance.sources.remove(account_id).is_some()
    }
}

impl World {
    /// Whether a disconnected account's source is on; one that is missing or of another harness is refused.
    pub(crate) fn reconnect_source_enabled(&self, account_id: &str) -> Result<bool, Rejection> {
        let Some(source) = self.governance.sources.get(account_id) else {
            report_missing_source(account_id);
            return Err(issue(v1::IssueCode::NotFound));
        };
        ensure_harness_fits(self, &source.harness_key, account_id)?;
        Ok(source.enabled)
    }

    #[cfg(test)]
    pub(crate) fn edit_source(&mut self, id: &str, change: fn(&mut v1::AccountSource)) {
        change(self.governance.sources.get_mut(id).expect("a source"));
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

/// The daemon's check that `id` names no account of a harness other than the provider's.
pub(super) fn ensure_harness_fits(w: &World, provider: &str, id: &str) -> Result<(), Rejection> {
    let harness_key = harness_for_provider(provider);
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
        // Only a reconnect leaves it: disconnecting was the owner's decision.
        Some(Status::AccountStatusDisconnected) => Status::AccountStatusDisconnected,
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

/// The daemon's `usable::sync_account_count`: a harness counts its accounts that are neither disabled, disconnected nor awaiting a sign-in.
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
        .filter(|rec| {
            rec.account
                .sign_in_required
                .as_deref()
                .is_none_or(str::is_empty)
        })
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
        for (id, code) in [
            (ACCOUNT_CLAUDE_MAX, v1::IssueCode::NotFound),
            (ACCOUNT_CLAUDE_TEAM, v1::IssueCode::GateBlocked),
        ] {
            let named = w.resolve_route_account(&claude_route(), Some(id));
            assert_eq!(named.expect_err("refused").code(), code, "{id}");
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

    #[test]
    fn an_id_with_a_source_conflicts_before_its_harness_is_compared() {
        use super::super::named_login::{add_named_account, admit_added_source};
        use akort_accounts::account_name::named_account;

        let controls = atlas();
        let mut w = controls.shared.world.lock();
        let row = source(&w, ACCOUNT_CLAUDE_MAX);
        let added = |w: &World, provider: &str| {
            let wanted = v1::AccountSource {
                harness_key: provider.into(),
                upstream_identity: "someone-else".into(),
                ..row.clone()
            };
            admit_added_source(w, &wanted, ACCOUNT_CLAUDE_MAX).map_err(|refused| refused.code())
        };
        let named = |w: &mut World| {
            let account = named_account("claude", "Max").expect("a name");
            assert_eq!(account.account_id, ACCOUNT_CLAUDE_MAX);
            add_named_account(w, "claude", account)
                .map(|_| ())
                .map_err(|refused| refused.code())
        };
        let conflict = Err(v1::IssueCode::RevisionConflict);
        let foreign = Err(v1::IssueCode::InvalidArgument);

        assert_eq!(added(&w, "claude"), conflict);
        assert_eq!(added(&w, "codex"), conflict);
        let max = w.accounts.get_mut(ACCOUNT_CLAUDE_MAX).expect("max");
        max.account.harness_key = "codex".into();
        assert_eq!(named(&mut w), conflict);

        w.governance.sources.remove(ACCOUNT_CLAUDE_MAX);
        assert_eq!(added(&w, "claude"), foreign);
        assert_eq!(added(&w, "codex"), Ok(()));
        assert_eq!(named(&mut w), conflict, "a sign-in's name must be free");
    }

    #[test]
    fn a_disconnected_account_stays_so_whatever_its_source_does() {
        let controls = atlas();
        let mut w = controls.shared.world.lock();
        let gone = Some(Status::AccountStatusDisconnected as i32);
        let max = w.accounts.get_mut(ACCOUNT_CLAUDE_MAX).expect("max");
        max.account.status = gone;
        let mut row = source(&w, ACCOUNT_CLAUDE_MAX);
        for enabled in [true, false, true] {
            row.enabled = enabled;
            row.label = format!("Max {enabled}");
            store_source(&mut w, row.clone());
            let account = &w.accounts[ACCOUNT_CLAUDE_MAX].account;
            assert_eq!((account.status, &account.label), (gone, &row.label));
            assert_eq!(w.best_account(POOL_CLAUDE, &[ACCOUNT_CLAUDE_TEAM]), None);
        }
        w.activate_account(ACCOUNT_CLAUDE_MAX).expect("reconnected");
        store_source(&mut w, row);
        let status = w.accounts[ACCOUNT_CLAUDE_MAX].account.status;
        assert_eq!(status, Some(Status::AccountStatusActive as i32));
    }

    #[test]
    fn a_dropped_source_leaves_its_account() {
        let controls = atlas();
        assert!(controls.drop_account_source(ACCOUNT_CLAUDE_MAX));
        assert!(!controls.drop_account_source(ACCOUNT_CLAUDE_MAX));
        let w = controls.shared.world.lock();
        assert!(w.accounts.contains_key(ACCOUNT_CLAUDE_MAX));
        assert!(!w.governance.sources.contains_key(ACCOUNT_CLAUDE_MAX));
    }
}
