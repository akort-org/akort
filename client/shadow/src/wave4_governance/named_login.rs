//! The demo host's named sign-in: the provider's login succeeds at once, so the account is there when its receipt completes.

use akort_proto::account_name::{account_home_path, named_account};

use super::{ACCOUNTS_ROOT, Binding, SOURCE_REF_KIND, stored_source};
use crate::providers;
use crate::v1;
use crate::world::World;
use crate::{Rejection, issue};

/// The daemon's `admit_named_login` and `add_in_tx` in one step; the result is the new account source.
pub(crate) fn add_named_account(
    w: &mut World,
    provider: &str,
    name: &str,
) -> Result<v1::Ref, Rejection> {
    let named = named_account(provider, name).map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    if !providers::hooks(provider).is_some_and(|hooks| hooks.browser_login) {
        return Err(issue(v1::IssueCode::Unsupported));
    }
    let id = named.account_id;
    let mut taken = w.governance.sources.keys().chain(w.accounts.keys());
    if taken.any(|other| other.eq_ignore_ascii_case(&id)) {
        let mut rejection = issue(v1::IssueCode::RevisionConflict);
        rejection.winner = Some(v1::Ref {
            kind: SOURCE_REF_KIND.into(),
            id,
            ..Default::default()
        });
        return Err(rejection);
    }
    let of_provider = w
        .governance
        .sources
        .values()
        .filter(|source| source.harness_key == provider);
    let priority = of_provider
        .map(|source| source.priority.saturating_add(1))
        .max()
        .unwrap_or(0);
    let source = v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Local as i32),
        harness_key: provider.to_owned(),
        label: named.label.clone(),
        priority,
        enabled: true,
        upstream_identity: named.upstream_identity,
        home_path: Some(account_home_path(ACCOUNTS_ROOT, provider, &id)),
        ..Default::default()
    };
    let binding = Binding::checked(&source, &id)?;
    let row = stored_source(&source, &binding, &id, 1);
    let added = row.r#ref.clone().unwrap_or_default();
    w.governance.sources.insert(id.clone(), row);
    let pool = w.pools.values().find(|pool| pool.harness_key == provider);
    let pool_key = pool.map_or_else(|| format!("pool-{provider}"), |pool| pool.pool_key.clone());
    w.insert_account(provider, &pool_key, &id, &named.label);
    w.activate_account(&id)?;
    Ok(added)
}
