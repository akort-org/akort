//! The demo host's named sign-in: a browser one succeeds at once, one with a pasted code waits in `account_login`.

use akort_accounts::account_name::{NamedAccount, account_home_path, named_account};

use super::{
    ACCOUNTS_ROOT, Binding, SOURCE_REF_KIND, account_login, alias_conflict, stored_source,
};
use crate::world::World;
use crate::{Ctx, Rejection, issue, providers, receipt_key, v1};

/// The daemon's `admit_login` and `admit_named_login`, then the start of the sign-in.
pub(crate) fn launch_named_login(
    w: &mut World,
    ctx: &Ctx,
    provider: &str,
    name: &str,
) -> Result<(), Rejection> {
    let account =
        named_account(provider, name).map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    let hooks = providers::hooks(w, provider).filter(|hooks| hooks.browser_login);
    let hooks = hooks.ok_or_else(|| issue(v1::IssueCode::Unsupported))?;
    ensure_id_free(w, &account.account_id)?;
    account_login::replace(w, &ctx.device_id, &account.account_id);
    ensure_not_signing_in(w, &account.account_id)?;
    if hooks.login_paste_code {
        let id = account.account_id.clone();
        account_login::open(w, ctx, provider, &id, Some(account));
        return Ok(());
    }
    let source = add_named_account(w, provider, account)?;
    let key = receipt_key(&ctx.device_id, &ctx.request_id);
    w.acked_receipts.push((key, source.revision, Some(source)));
    Ok(())
}

/// A sign-in without a new account: one with neither a name nor a source, or a new one to `source_id`.
pub(crate) fn launch_unnamed_login(
    w: &mut World,
    ctx: &Ctx,
    provider: &str,
    source_id: &str,
) -> Result<(), Rejection> {
    let hooks = providers::hooks(w, provider).filter(|hooks| hooks.browser_login);
    let hooks = hooks.ok_or_else(|| issue(v1::IssueCode::Unsupported))?;
    if hooks.login_paste_code {
        if !source_id.is_empty() {
            account_login::replace(w, &ctx.device_id, source_id);
            ensure_not_signing_in(w, source_id)?;
        }
        account_login::open(w, ctx, provider, source_id, None);
    }
    Ok(())
}

pub(super) fn ensure_not_signing_in(w: &World, id: &str) -> Result<(), Rejection> {
    match account_login::is_pending(w, id) {
        true => Err(alias_conflict(id.to_owned())),
        false => Ok(()),
    }
}

/// The daemon's checks of a new source: its id is free, no enabled account has its login, and its name is not signing in.
pub(super) fn admit_added_source(
    w: &World,
    source: &v1::AccountSource,
    id: &str,
) -> Result<(), Rejection> {
    if w.governance.sources.contains_key(id) {
        return Err(issue(v1::IssueCode::RevisionConflict));
    }
    if source.enabled
        && let Some(active) = w.governance.active_alias(source, id)
    {
        return Err(alias_conflict(active));
    }
    ensure_not_signing_in(w, id)
}

fn ensure_id_free(w: &World, id: &str) -> Result<(), Rejection> {
    let mut taken = w.governance.sources.keys().chain(w.accounts.keys());
    if taken.any(|other| other.eq_ignore_ascii_case(id)) {
        let mut rejection = issue(v1::IssueCode::RevisionConflict);
        rejection.winner = Some(v1::Ref {
            kind: SOURCE_REF_KIND.into(),
            id: id.to_owned(),
            ..Default::default()
        });
        return Err(rejection);
    }
    Ok(())
}

/// The daemon's `add_in_tx`; the result is the new account source.
pub(super) fn add_named_account(
    w: &mut World,
    provider: &str,
    named: NamedAccount,
) -> Result<v1::Ref, Rejection> {
    let id = named.account_id;
    ensure_id_free(w, &id)?;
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
