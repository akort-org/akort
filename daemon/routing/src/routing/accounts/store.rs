use super::*;

pub fn disable(
    sql: &Connection,
    account_id: &str,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        let current = load(sql, account_id)?;
        ensure_not_moving(sql, &current)?;
        ensure_unfenced(sql, &current.provider, &current.provider_account_id)?;
        set_enabled(sql, account_id, false, now_ms)?;
        load(sql, account_id)
    })
}

pub fn set_priority(
    sql: &Connection,
    account_id: &str,
    priority: u32,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        ensure_not_moving(sql, &load(sql, account_id)?)?;
        sql.execute(
            "UPDATE account_sources SET priority = ?2, updated_at_ms = ?3 WHERE account_id = ?1",
            params![account_id, priority, now_ms],
        )?;
        load(sql, account_id)
    })
}

pub(super) const COLUMNS: &str =
    "account_id, provider, provider_account_id, source_kind, priority, enabled,
    home_path, base_url, secret_ref, generation, label, client_secret_ref";

/// Mirrors the `account_sources.label` CHECK.
const MAX_LABEL_BYTES: usize = 256;

#[doc(hidden)]
pub fn validate_label(label: &str) -> Result<(), AccountError> {
    if label.len() > MAX_LABEL_BYTES || label.chars().any(char::is_control) {
        return Err(AccountError::Invalid {
            field: "label",
            reason: format!("must be at most {MAX_LABEL_BYTES} bytes without control characters"),
        });
    }
    Ok(())
}

/// Renames an account source; a changed label is one generation step.
pub fn set_label(
    sql: &Connection,
    account_id: &str,
    label: &str,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        let current = load(sql, account_id)?;
        ensure_not_moving(sql, &current)?;
        if current.label != label {
            write_label(sql, account_id, label, true, now_ms)?;
        }
        load(sql, account_id)
    })
}

#[doc(hidden)]
pub fn write_label(
    sql: &Connection,
    account_id: &str,
    label: &str,
    bump: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    validate_label(label)?;
    sql.execute(
        "UPDATE account_sources SET label = ?2, updated_at_ms = ?3,
           generation = generation + ?4 WHERE account_id = ?1",
        params![account_id, label, now_ms, i64::from(bump)],
    )?;
    Ok(())
}

pub fn get(sql: &Connection, account_id: &str) -> Result<Option<AccountSource>, AccountError> {
    sql.query_row(
        &format!("SELECT {COLUMNS} FROM account_sources WHERE account_id = ?1"),
        params![account_id],
        read_row,
    )
    .optional()?
    .transpose()
}

/// Every row of `provider`, disabled ones included, in pick order.
pub fn list(sql: &Connection, provider: &str) -> Result<Vec<AccountSource>, AccountError> {
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM account_sources WHERE provider = ?1 ORDER BY priority, account_id"
    ))?;
    let rows = stmt
        .query_map(params![provider], read_row)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().collect()
}

/// Keeps a pinned agent on its healthy account; otherwise a fresh session, Local before CLIProxy when it left a Local account.
pub fn pick(
    sql: &Connection,
    provider: &str,
    pinned_account_id: Option<&str>,
    healthy: impl Fn(&AccountSource) -> bool,
    handoff_artifact_id: Option<String>,
) -> Result<PoolDecision, AccountError> {
    let candidates: Vec<_> = routable(sql, provider)?
        .into_iter()
        .filter(|account| healthy(account))
        .collect();
    let Some(pinned) = pinned_account_id else {
        let account = candidates
            .into_iter()
            .next()
            .ok_or_else(|| AccountError::Exhausted(provider.to_owned()))?;
        return Ok(PoolDecision::Assign { account });
    };
    if let Some(account) = candidates.iter().find(|a| a.account_id == pinned) {
        return Ok(PoolDecision::Stay {
            account: account.clone(),
        });
    }
    let local = |a: &AccountSource| matches!(a.binding, Binding::Local { .. });
    let from_local = get(sql, pinned)?.is_some_and(|a| local(&a));
    let account = candidates
        .iter()
        .find(|a| from_local && local(a))
        .or(candidates.first())
        .cloned()
        .ok_or_else(|| AccountError::Exhausted(provider.to_owned()))?;
    Ok(PoolDecision::FreshSession {
        from_account_id: pinned.to_owned(),
        account,
        handoff_artifact_id,
    })
}

/// The sole enabled refresh owner; a pending move has none, so a refresh mid-move is refused.
pub fn refresh_owner(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<Option<AccountSource>, AccountError> {
    ensure_no_pending_move(sql, provider, provider_account_id)?;
    active_alias(sql, provider, provider_account_id)
}

/// The SQLite half of inserting `account`, checked before any CLIProxy probe and again in the write transaction.
#[doc(hidden)]
pub fn ensure_insertable(
    sql: &Connection,
    account: &NewAccount,
    enabled: bool,
) -> Result<(), AccountError> {
    if get(sql, &account.account_id)?.is_some() {
        return Err(AccountError::Duplicate(account.account_id.clone()));
    }
    ensure_no_pending_move(sql, &account.provider, &account.provider_account_id)?;
    // Even a disabled first row makes an unmanaged account managed, so no insert lands under the refresh fence.
    ensure_unfenced(sql, &account.provider, &account.provider_account_id)?;
    if enabled {
        ensure_no_active_alias(
            sql,
            &account.provider,
            &account.provider_account_id,
            &account.account_id,
        )?;
    }
    Ok(())
}

fn active_alias(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<Option<AccountSource>, AccountError> {
    sql.query_row(
        &format!(
            "SELECT {COLUMNS} FROM account_sources
             WHERE provider = ?1 AND provider_account_id = ?2 AND enabled = 1"
        ),
        params![provider, provider_account_id],
        read_row,
    )
    .optional()?
    .transpose()
}

/// Accepts only the management key reference issued to this account; [`issued_client_slot`] is its client key twin.
#[doc(hidden)]
pub fn issued_secret_ref(
    secret_ref: &str,
    provider: &str,
    account_id: &str,
) -> Result<(), AccountError> {
    let issued = SecretScheme::ALL
        .into_iter()
        .any(|scheme| account_secret_ref(scheme, provider, account_id) == secret_ref);
    if issued {
        Ok(())
    } else {
        Err(AccountError::Invalid {
            field: "secret_ref",
            reason: "must be the secret store's ref for this account".into(),
        })
    }
}

/// F401: a Local row is inserted with its whole pin, every other row with none.
pub(super) fn insert(
    sql: &Connection,
    account: &NewAccount,
    binding: &Binding,
    pin: Option<&HomePin>,
    enabled: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    insert_keyed(sql, account, binding, None, pin, enabled, now_ms)
}

/// `insert`, naming the client key slot that a new CLIProxy account reads.
pub(super) fn insert_keyed(
    sql: &Connection,
    account: &NewAccount,
    binding: &Binding,
    client_secret_ref: Option<&str>,
    pin: Option<&HomePin>,
    enabled: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    let pin = match (binding, pin) {
        (Binding::Local { .. }, Some(pin)) => Some(pin),
        (Binding::Local { .. }, None) => {
            return Err(AccountError::Invalid {
                field: "home_path",
                reason: "a Local account is inserted with its home pin".into(),
            });
        }
        _ => None,
    };
    sql.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, home_path, base_url, secret_ref, generation,
           created_at_ms, updated_at_ms, home_dev, home_ino, home_chain_pins, client_secret_ref)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?11, ?12, ?13, ?14, ?15)",
        params![
            account.account_id,
            account.provider,
            account.provider_account_id,
            binding.kind_sql(),
            account.priority,
            enabled,
            binding.refresh_owner().1,
            binding.home_path(),
            binding.base_url(),
            binding.secret_ref(),
            now_ms,
            pin.map(|pin| pin.dev),
            pin.map(|pin| pin.ino),
            pin.map(HomePin::chain_json),
            client_secret_ref
        ],
    )?;
    Ok(())
}

/// Writes a binding, bumping the generation exactly when it changed (the schema trigger requires it).
pub(super) fn write_binding(
    sql: &Connection,
    current: &AccountSource,
    binding: &Binding,
    now_ms: i64,
) -> Result<(), AccountError> {
    if *binding == current.binding {
        return Ok(());
    }
    if let (Binding::Cliproxy { base_url: was, .. }, Binding::Cliproxy { base_url, .. }) =
        (&current.binding, binding)
        && was != base_url
    {
        return Err(AccountError::Invalid {
            field: "base_url",
            reason: "a CLIProxy account's base is fixed; register a new account to rebind".into(),
        });
    }
    sql.execute(
        "UPDATE account_sources SET home_path = ?2, base_url = ?3, secret_ref = ?4,
           generation = generation + 1, updated_at_ms = ?5
         WHERE account_id = ?1",
        params![
            current.account_id,
            binding.home_path(),
            binding.base_url(),
            binding.secret_ref(),
            now_ms
        ],
    )?;
    Ok(())
}

pub(super) fn set_enabled(
    sql: &Connection,
    account_id: &str,
    enabled: bool,
    now_ms: i64,
) -> Result<(), AccountError> {
    sql.execute(
        "UPDATE account_sources SET enabled = ?2, updated_at_ms = ?3
         WHERE account_id = ?1 AND enabled <> ?2",
        params![account_id, enabled, now_ms],
    )?;
    Ok(())
}

#[doc(hidden)]
pub fn load(sql: &Connection, account_id: &str) -> Result<AccountSource, AccountError> {
    get(sql, account_id)?.ok_or_else(|| AccountError::NotFound(account_id.to_owned()))
}

#[doc(hidden)]
pub fn as_source(account: &NewAccount, binding: &Binding) -> AccountSource {
    AccountSource {
        account_id: account.account_id.clone(),
        provider: account.provider.clone(),
        provider_account_id: account.provider_account_id.clone(),
        priority: account.priority,
        enabled: false,
        binding: binding.clone(),
        client_secret_ref: None,
        generation: 0,
        label: String::new(),
    }
}

#[doc(hidden)]
pub fn as_new(account: &AccountSource) -> NewAccount {
    NewAccount {
        account_id: account.account_id.clone(),
        provider: account.provider.clone(),
        provider_account_id: account.provider_account_id.clone(),
        priority: account.priority,
        binding: account.binding.clone(),
    }
}

pub(super) fn read_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<AccountSource, AccountError>> {
    let kind: String = row.get(3)?;
    let home: Option<String> = row.get(6)?;
    let base_url: Option<String> = row.get(7)?;
    let secret_ref: Option<String> = row.get(8)?;
    let binding = match (kind.as_str(), home, base_url, secret_ref) {
        ("local", Some(home), None, _) => Ok(Binding::Local {
            home_path: PathBuf::from(home),
        }),
        ("cliproxy", None, Some(base_url), Some(secret_ref)) => Ok(Binding::Cliproxy {
            base_url,
            secret_ref,
        }),
        ("custom", None, Some(base_url), secret_ref) => Ok(Binding::Custom {
            base_url,
            secret_ref,
        }),
        _ => Err(AccountError::Invalid {
            field: "source_kind",
            reason: format!("stored row does not match source kind {kind}"),
        }),
    };
    let (account_id, provider, provider_account_id) = (row.get(0)?, row.get(1)?, row.get(2)?);
    let (priority, enabled, generation) = (row.get(4)?, row.get(5)?, row.get::<_, i64>(9)? as u64);
    let (label, client_secret_ref) = (row.get(10)?, row.get(11)?);
    Ok(binding.map(|binding| AccountSource {
        account_id,
        provider,
        provider_account_id,
        priority,
        enabled,
        binding,
        client_secret_ref,
        generation,
        label,
    }))
}

#[doc(hidden)]
pub fn single_component(field: &'static str, value: &str) -> Result<(), AccountError> {
    if value.contains(['/', '\\', '\0']) {
        return Err(AccountError::Invalid {
            field,
            reason: "must be a single path component".into(),
        });
    }
    let mut components = Path::new(value).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(part)), None) if part == value => Ok(()),
        _ => Err(AccountError::Invalid {
            field,
            reason: "must be a single path component".into(),
        }),
    }
}
