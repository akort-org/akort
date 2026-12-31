use super::*;

/// P1-4: mirrors one committed account source into the routable `v1::Account` (and its pool and scheduler meta).
pub fn sync_routable_account_in_tx(tx: &mut Tx, row: &AccountSource) {
    use v1::AccountLifecycleStatus as Status;
    let harness_key = harness_for_provider(&row.provider).to_owned();
    let existing = tx.get::<v1::Account>(&row.account_id).cloned();
    if existing
        .as_ref()
        .is_some_and(|account| account.harness_key != harness_key)
    {
        tracing::warn!(account_id = %row.account_id, "an account source id names an account of another harness; not synced");
        return;
    }
    let pool_key = tx
        .internal_ref()
        .accounts
        .get(&row.account_id)
        .map(|meta| meta.pool_key.clone())
        .filter(|key| !key.is_empty())
        .or_else(|| {
            tx.rows::<v1::Pool>()
                .values()
                .find(|pool| pool.harness_key == harness_key)
                .map(|pool| pool.pool_key.clone())
        })
        .unwrap_or_else(|| format!("pool-{harness_key}"));
    if existing.is_none() {
        let mut pool = tx
            .get::<v1::Pool>(&pool_key)
            .cloned()
            .unwrap_or_else(|| v1::Pool {
                r#ref: Some(tx.make_ref("pools", &pool_key, 0)),
                pool_key: pool_key.clone(),
                harness_key: harness_key.clone(),
                label: pool_key.clone(),
                account_count: 0,
            });
        pool.account_count += 1;
        bump(&mut pool.r#ref);
        tx.put(pool);
    }
    let mut account = existing.unwrap_or_else(|| v1::Account {
        r#ref: Some(tx.make_ref("accounts", &row.account_id, 0)),
        health: Some(v1::AccountHealth::Unknown as i32),
        ..Default::default()
    });
    account.harness_key = harness_key.clone();
    account.label = if row.label.is_empty() {
        row.account_id.clone()
    } else {
        row.label.clone()
    };
    let status = match account_status(&account) {
        // Only Reconnect takes back the owner's Disconnect.
        Some(Status::AccountStatusDisconnected) => Status::AccountStatusDisconnected,
        _ if !row.enabled => Status::AccountStatusDisabled,
        Some(held @ (Status::AccountStatusCooldown | Status::AccountStatusDraining)) => held,
        _ => Status::AccountStatusActive,
    };
    account.status = Some(status as i32);
    bump(&mut account.r#ref);
    tx.put(account);
    usable::sync_account_count(tx, &harness_key);
    let flag = tx.internal_ref().route_endpoints.get(&row.account_id);
    let endpoint = endpoint::resolve_endpoint(flag, row);
    let meta = tx
        .internal()
        .accounts
        .entry(row.account_id.clone())
        .or_insert_with(|| AccountMeta {
            aimd_window: DEFAULT_ACCOUNT_CAPACITY,
            aimd_capacity: DEFAULT_ACCOUNT_CAPACITY,
            ..Default::default()
        });
    endpoint::set_route_endpoint(meta, endpoint);
    if meta.pool_key.is_empty() {
        meta.pool_key = pool_key;
    }
}

/// The `v1::QuotaWindow` row id of one account window, as the fixture names the five-hour one.
fn quota_window_id(account_key: &str, window_key: &str) -> String {
    match window_key {
        "five_hour" => format!("quota-{account_key}-5h"),
        "seven_day" => format!("quota-{account_key}-7d"),
        other => format!("quota-{account_key}-{other}"),
    }
}

/// P1-5: records real provider-reported quota windows; a sample older than the stored window is ignored.
pub fn record_quota_windows_in_tx(tx: &mut Tx, account_key: &str, windows: &[QuotaWindowSample]) {
    let mut latest: Option<DateTime<Utc>> = None;
    for sample in windows {
        if !sample.used_fraction.is_finite()
            || sample.used_fraction < 0.0
            || sample.window_key.is_empty()
        {
            continue;
        }
        let id = quota_window_id(account_key, &sample.window_key);
        let stored = tx.get::<v1::QuotaWindow>(&id);
        let sample_ts = ts(sample.measured_at);
        if stored
            .and_then(|window| window.measured_at.as_ref())
            .is_some_and(|at| (at.seconds, at.nanos) > (sample_ts.seconds, sample_ts.nanos))
        {
            continue;
        }
        let revision = stored
            .and_then(|window| window.r#ref.as_ref())
            .map_or(1, |r| r.revision + 1);
        tx.put(v1::QuotaWindow {
            r#ref: Some(tx.make_ref("quotas", &id, revision)),
            account_key: account_key.to_owned(),
            window_key: sample.window_key.clone(),
            used_fraction: sample.used_fraction.clamp(0.0, 1.0),
            resets_at: sample.resets_at.map(ts),
            measured_at: Some(sample_ts),
        });
        latest = latest.max(Some(sample.measured_at));
    }
    let Some(latest) = latest else {
        return;
    };
    let Some(mut account) = tx.get::<v1::Account>(account_key).cloned() else {
        return;
    };
    let latest = ts(latest);
    if account
        .measured_at
        .as_ref()
        .is_none_or(|at| (at.seconds, at.nanos) <= (latest.seconds, latest.nanos))
    {
        account.measured_at = Some(latest);
    }
    if account.quotas_ref.is_none() {
        account.quotas_ref = Some(tx.make_ref("quotas", account_key, 1));
    }
    bump(&mut account.r#ref);
    tx.put(account);
}

/// Caches a CLIProxy auth-files snapshot for cooldown routing and records the quota windows of every source it names.
pub fn record_cliproxy_snapshot_in_tx(tx: &mut Tx, state_dir: &Path, snapshot: &AuthFileSnapshot) {
    super::super::cliproxy::snapshot_cache().record(state_dir, snapshot.clone());
    let measured_at =
        DateTime::from_timestamp_millis(snapshot.request_started_at_ms()).unwrap_or(tx.now);
    for file in &snapshot.files {
        let samples = file.quota_window_samples(measured_at);
        if samples.is_empty() {
            continue;
        }
        let ours = matches!(get(tx.sql, &file.auth_index), Ok(Some(source))
            if source.provider.eq_ignore_ascii_case(&file.provider)
                && matches!(&source.binding, Binding::Cliproxy { base_url, .. }
                    if proxy_origin(base_url).is_ok_and(|origin| origin == snapshot.origin())));
        if ours {
            record_quota_windows_in_tx(tx, &file.auth_index, &samples);
        }
    }
}

/// One read target per distinct enabled `(base_url, secret_ref)`.
#[doc(hidden)]
pub fn enabled_cliproxy_targets(sql: &Connection) -> Result<Vec<ProxyTarget>, AccountError> {
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM account_sources
         WHERE source_kind = 'cliproxy' AND enabled = 1 ORDER BY provider, priority, account_id"
    ))?;
    let rows = stmt
        .query_map([], read_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for row in rows {
        let row = row?;
        if let Binding::Cliproxy {
            base_url,
            secret_ref,
        } = row.binding
            && seen.insert((base_url.clone(), secret_ref.clone()))
        {
            targets.push((row.account_id, base_url, secret_ref));
        }
    }
    Ok(targets)
}

/// Whether the cached CLIProxy snapshot shows `source` (or its whole provider at that origin) in cooldown at `now_secs`.
pub fn is_source_in_cliproxy_cooldown(
    state_dir: &Path,
    source: &AccountSource,
    now_secs: i64,
) -> bool {
    let Binding::Cliproxy { base_url, .. } = &source.binding else {
        return false;
    };
    let Ok(origin) = proxy_origin(base_url) else {
        return false;
    };
    super::super::cliproxy::snapshot_cache().is_origin_in_cooldown(
        state_dir,
        &origin,
        &source.provider,
        Some(&source.account_id),
        now_secs,
    )
}

/// What a CLI agent of this row's provider cannot run on; `None` when the row's binding works.
pub fn unsupported_binding(row: &AccountSource) -> Option<&'static str> {
    match &row.binding {
        Binding::Local { .. } => None,
        Binding::Custom { .. } if row.provider == "local_v1" => None,
        Binding::Cliproxy { .. } if akort_accounts::runs_through_cliproxy(&row.provider) => None,
        Binding::Cliproxy { .. } => Some("CLIProxy"),
        Binding::Custom { .. } => Some("a custom endpoint"),
    }
}

pub(super) fn ensure_supported_binding(row: &AccountSource) -> Result<(), AccountError> {
    match unsupported_binding(row) {
        None => Ok(()),
        Some(kind) => Err(AccountError::UnsupportedBinding {
            account_id: row.account_id.clone(),
            kind,
            provider: row.provider.clone(),
        }),
    }
}

/// Rechecks a picked source right before a fresh launch and returns its isolated home, if it has one.
pub fn verify_fresh_launch(
    sql: &Connection,
    state_dir: &Path,
    account: &AccountSource,
) -> Result<Option<PathBuf>, AccountError> {
    let row = load(sql, &account.account_id)?;
    if !row.enabled {
        return Err(AccountError::MoveTokenMismatch(
            "the picked account is disabled",
        ));
    }
    ensure_no_pending_move(sql, &row.provider, &row.provider_account_id)?;
    if row.generation != account.generation {
        return Err(AccountError::MoveTokenMismatch("stale account generation"));
    }
    ensure_supported_binding(&row)?;
    let user_home = env_user_home();
    let pool = AccountPool::open(
        state_dir,
        user_home.as_deref(),
        Arc::new(NoVaultProxyReader),
        false,
    )?;
    Ok(match pool.checked_row_binding(sql, &as_new(&row))? {
        Binding::Local { home_path } => Some(home_path),
        _ => None,
    })
}

/// Rechecks a `FreshSession` failover decision through [`AccountPool::prepare_failover_launch`].
pub fn verify_failover_launch(
    sql: &Connection,
    state_dir: &Path,
    agent_id: &str,
    harness_key: &str,
    decision: &PoolDecision,
) -> Result<FreshFailoverLaunch, AccountError> {
    let PoolDecision::FreshSession { account, .. } = decision else {
        return Err(AccountError::InvalidMove(
            "only a fresh-session decision launches a failover",
        ));
    };
    let user_home = env_user_home();
    let pool = AccountPool::open(
        state_dir,
        user_home.as_deref(),
        Arc::new(NoVaultProxyReader),
        false,
    )?;
    pool.prepare_failover_launch(
        sql,
        agent_id,
        harness_key,
        &account.provider,
        decision.clone(),
    )
}

#[cfg(test)]
mod sync_tests;
