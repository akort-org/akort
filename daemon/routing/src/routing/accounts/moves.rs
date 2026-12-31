use super::*;

impl AccountPool {
    /// Phase 1 of a Local <-> CLIProxy move: stage the target disabled, then disable the old owner; the move keeps the refresh lock.
    pub fn begin_move(
        &self,
        sql: &Connection,
        fence: MoveFence,
        from_account_id: &str,
        target: &NewAccount,
        now_ms: i64,
    ) -> Result<PendingMove, AccountError> {
        let (attempt_id, source, staged) = atomic(sql, || {
            let source = load(sql, from_account_id)?;
            let expected = fence_key(&source.provider, &source.provider_account_id);
            if fence.key != expected {
                return Err(AccountError::FenceMismatch {
                    expected,
                    held: fence.key.clone(),
                });
            }
            ensure_no_pending_move(sql, &source.provider, &source.provider_account_id)?;
            if !source.enabled {
                return Err(AccountError::InvalidMove("only the enabled owner moves"));
            }
            if target.provider != source.provider
                || target.provider_account_id != source.provider_account_id
            {
                return Err(AccountError::InvalidMove(
                    "a move keeps the provider and provider account",
                ));
            }
            let movable =
                |b: &Binding| matches!(b, Binding::Local { .. } | Binding::Cliproxy { .. });
            if !movable(&source.binding)
                || !movable(&target.binding)
                || source.binding.kind() == target.binding.kind()
            {
                return Err(AccountError::InvalidMove(
                    "a move goes between Local and CLIProxy",
                ));
            }
            ensure_unfenced(sql, &source.provider, &source.provider_account_id)?;
            let state_dir = cache_dir_key(&self.state_dir);
            if [from_account_id, &target.account_id]
                .iter()
                .any(|id| login_pending(&state_dir, id))
            {
                return Err(AccountError::InvalidMove(
                    "a sign-in of the account is running",
                ));
            }
            self.stage_target(sql, target, now_ms)?;
            let attempt_id = uuid::Uuid::now_v7().to_string();
            sql.execute(
                "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                   to_account_id, reason, outcome, started_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
                params![
                    attempt_id,
                    MOVE_AGENT_ID,
                    source.provider,
                    source.account_id,
                    target.account_id,
                    MOVE_REASON,
                    now_ms
                ],
            )?;
            set_enabled(sql, from_account_id, false, now_ms)?;
            Ok((attempt_id, source, load(sql, &target.account_id)?))
        })?;
        Ok(PendingMove {
            attempt_id,
            provider: source.provider,
            provider_account_id: source.provider_account_id,
            from_account_id: source.account_id,
            to_account_id: staged.account_id,
            from_generation: source.generation,
            to_generation: staged.generation,
            _fence: fence,
        })
    }

    /// Phase 2: enables the staged target once the old owner is proven quiesced by a read the pool takes now.
    pub async fn complete_move(
        &self,
        sql: &Connection,
        pending: &PendingMove,
        now_ms: i64,
    ) -> Result<MoveOutcome, AccountError> {
        let reads = self
            .read_proxies(sql, &pending.provider, &pending.provider_account_id, now_ms)
            .await?;
        let (started_at_ms, source) = atomic(sql, || {
            let (started_at_ms, source, target) = verified_move(sql, pending)?;
            ensure_unfenced(sql, &pending.provider, &pending.provider_account_id)?;
            if source.enabled {
                return Err(AccountError::InvalidMove("the old owner is still enabled"));
            }
            ensure_quiesced(sql, &source, &reads, started_at_ms)?;
            ensure_remote_enabled(&target, &reads, started_at_ms)?;
            self.activate(sql, &target, &reads, now_ms)?;
            Ok((started_at_ms, source))
        })?;
        // GET-only: CLIProxy can still re-enable the source after this read; the durable fence is the integration gate.
        let reads = self
            .read_proxies(sql, &pending.provider, &pending.provider_account_id, now_ms)
            .await?;
        let outcome = atomic(sql, || {
            let (_, _, target) = verified_move(sql, pending)?;
            self.settle_switch(
                sql,
                &pending.attempt_id,
                started_at_ms,
                &source,
                &target,
                &reads,
                now_ms,
                false,
            )
        })?;
        match outcome {
            MoveOutcome::UpstreamReactivated => Err(AccountError::UpstreamReactivated {
                account_id: source.account_id,
            }),
            outcome => Ok(outcome),
        }
    }

    /// Rolls back once the target side is quiesced; `now_ms` is when the rollback began.
    pub async fn abort_move(
        &self,
        sql: &Connection,
        pending: &PendingMove,
        now_ms: i64,
    ) -> Result<MoveOutcome, AccountError> {
        let reads = self
            .read_proxies(sql, &pending.provider, &pending.provider_account_id, now_ms)
            .await?;
        atomic(sql, || {
            let (started_at_ms, source, target) = verified_move(sql, pending)?;
            self.roll_back(
                sql,
                &pending.attempt_id,
                started_at_ms,
                &source,
                &target,
                &reads,
                now_ms,
                false,
            )
        })
    }

    /// Boot, before any refresh: switch a move whose target alone is enabled, else roll back once the target side is quiesced.
    pub async fn recover_moves(
        &self,
        sql: &Connection,
        now_ms: i64,
    ) -> Result<Vec<(String, MoveOutcome)>, AccountError> {
        let mut settled = Vec::new();
        for pending in pending_moves(sql)? {
            let moved = load(sql, &pending.from)?;
            let reads = self
                .read_proxies(sql, &moved.provider, &moved.provider_account_id, now_ms)
                .await?;
            if let Some(outcome) = self.settle_recovered(sql, &pending, &reads, now_ms)? {
                settled.push((pending.attempt_id, outcome));
            }
        }
        Ok(settled)
    }

    /// Settles one recovered move from `reads`: switch onto a target that alone is enabled and still valid, else roll back once
    /// it is quiesced; an inconclusive CLIProxy read keeps the move pending. `None` when another writer already finished it.
    #[doc(hidden)]
    pub fn settle_recovered(
        &self,
        sql: &Connection,
        pending: &PendingRow,
        reads: &ProxyReads,
        now_ms: i64,
    ) -> Result<Option<MoveOutcome>, AccountError> {
        let mut refused_target = false;
        let settled = atomic(sql, || {
            if !still_pending(sql, &pending.attempt_id)? {
                return Ok(None);
            }
            let (source, target) = (load(sql, &pending.from)?, load(sql, &pending.to)?);
            if target.enabled && !source.enabled {
                match self.settle_switch(
                    sql,
                    &pending.attempt_id,
                    pending.started_at_ms,
                    &source,
                    &target,
                    reads,
                    now_ms,
                    true,
                ) {
                    Err(
                        AccountError::RemoteNotEnabled { .. }
                        | AccountError::HomeContainment { .. }
                        | AccountError::LiveHome { .. },
                    ) => refused_target = true,
                    Err(AccountError::OwnerNotQuiesced { .. }) => {
                        return Ok(Some(MoveOutcome::AwaitingQuiescence));
                    }
                    settled => return settled.map(Some),
                }
            }
            match self.roll_back(
                sql,
                &pending.attempt_id,
                pending.started_at_ms,
                &source,
                &target,
                reads,
                now_ms,
                true,
            ) {
                Err(AccountError::OwnerNotQuiesced { .. }) => {
                    Ok(Some(MoveOutcome::AwaitingQuiescence))
                }
                other => other.map(Some),
            }
        });
        if settled.is_err() && refused_target {
            // The rollback failed too, so the refused target is disabled in its own step and the move stays pending.
            atomic(sql, || set_enabled(sql, &pending.to, false, now_ms))?;
        }
        settled
    }

    /// Inserts the move target disabled, or rebinds the same disabled target a rolled-back move left, holding it to its pin.
    fn stage_target(
        &self,
        sql: &Connection,
        target: &NewAccount,
        now_ms: i64,
    ) -> Result<(), AccountError> {
        endpoint::ensure_usable_address(target)?;
        let Some(existing) = get(sql, &target.account_id)? else {
            let (binding, pin) = self.checked_binding(target)?;
            return insert(sql, target, &binding, pin.as_ref(), false, now_ms);
        };
        if existing.enabled
            || existing.provider != target.provider
            || existing.provider_account_id != target.provider_account_id
            || existing.binding.kind() != target.binding.kind()
        {
            return Err(AccountError::Duplicate(target.account_id.clone()));
        }
        let binding = self.checked_row_binding(sql, target)?;
        write_binding(sql, &existing, &binding, now_ms)?;
        sql.execute(
            "UPDATE account_sources SET priority = ?2, updated_at_ms = ?3 WHERE account_id = ?1",
            params![target.account_id, target.priority, now_ms],
        )?;
        Ok(())
    }

    /// Disables the target, then restores a CLIProxy source only on a fresh read showing it enabled upstream. A read proving it
    /// disabled ends the move with no owner; an inconclusive one does too, unless `keep_pending_on_inconclusive` keeps it pending.
    #[allow(clippy::too_many_arguments)]
    fn roll_back(
        &self,
        sql: &Connection,
        attempt_id: &str,
        started_at_ms: i64,
        source: &AccountSource,
        target: &AccountSource,
        reads: &ProxyReads,
        now_ms: i64,
        keep_pending_on_inconclusive: bool,
    ) -> Result<MoveOutcome, AccountError> {
        set_enabled(sql, &target.account_id, false, now_ms)?;
        ensure_quiesced(sql, target, reads, started_at_ms)?;
        let source_disabled = match source.binding {
            Binding::Cliproxy { .. } => proven_disabled(source, reads, started_at_ms),
            _ => Ok(false),
        };
        let outcome = match source_disabled {
            Ok(false) => {
                self.activate(sql, source, reads, now_ms)?;
                MoveOutcome::RolledBack
            }
            Ok(true) => MoveOutcome::RolledBackWithoutOwner,
            Err(_) if keep_pending_on_inconclusive => return Ok(MoveOutcome::AwaitingQuiescence),
            Err(_) => MoveOutcome::RolledBackWithoutOwner,
        };
        finish_move(sql, attempt_id, outcome, now_ms)?;
        Ok(outcome)
    }

    /// Ends a move whose target is enabled, sole owner, valid and has every third alias quiesced; a CLIProxy source not shown still
    /// disabled disables the target again, except an inconclusive read keeps the move pending when `keep_pending_on_inconclusive`.
    #[allow(clippy::too_many_arguments)]
    fn settle_switch(
        &self,
        sql: &Connection,
        attempt_id: &str,
        started_at_ms: i64,
        source: &AccountSource,
        target: &AccountSource,
        reads: &ProxyReads,
        now_ms: i64,
        keep_pending_on_inconclusive: bool,
    ) -> Result<MoveOutcome, AccountError> {
        ensure_can_activate(sql, target)?;
        ensure_remote_enabled(target, reads, started_at_ms)?;
        self.checked_row_binding(sql, &as_new(target))?;
        for alias in list(sql, &target.provider)? {
            if alias.provider_account_id == target.provider_account_id
                && alias.account_id != target.account_id
                && alias.account_id != source.account_id
            {
                ensure_quiesced(sql, &alias, reads, i64::MIN)?;
            }
        }
        let source_disabled = match source.binding {
            Binding::Cliproxy { .. } => proven_disabled(source, reads, started_at_ms),
            _ => Ok(true),
        };
        let outcome = match source_disabled {
            Ok(true) => MoveOutcome::Switched,
            Err(_) if keep_pending_on_inconclusive => return Ok(MoveOutcome::AwaitingQuiescence),
            Ok(false) | Err(_) => {
                set_enabled(sql, &target.account_id, false, now_ms)?;
                MoveOutcome::UpstreamReactivated
            }
        };
        finish_move(sql, attempt_id, outcome, now_ms)?;
        Ok(outcome)
    }
}

/// What a failover launches: a brand-new session on the picked account, its isolated home, and the handoff to resume from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreshFailoverLaunch {
    pub from_account_id: String,
    pub account: AccountSource,
    pub session_key: SessionKey,
    pub session_binding: SessionBinding,
    pub home: Option<PathBuf>,
    pub handoff_artifact_id: Option<String>,
}

/// A pending owner move as `rotation_attempts` records it.
#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct PendingRow {
    #[doc(hidden)]
    pub attempt_id: String,
    #[doc(hidden)]
    pub from: String,
    to: String,
    started_at_ms: i64,
}

#[doc(hidden)]
pub fn pending_moves(sql: &Connection) -> Result<Vec<PendingRow>, AccountError> {
    let mut stmt = sql.prepare(
        "SELECT attempt_id, from_account_id, to_account_id, started_at_ms FROM rotation_attempts
         WHERE agent_id = ?1 AND outcome = 'pending' ORDER BY started_at_ms, attempt_id",
    )?;
    let rows = stmt
        .query_map(params![MOVE_AGENT_ID], |row| {
            Ok(PendingRow {
                attempt_id: row.get(0)?,
                from: row.get(1)?,
                to: row.get(2)?,
                started_at_ms: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub(super) fn still_pending(sql: &Connection, attempt_id: &str) -> Result<bool, AccountError> {
    Ok(sql.query_row(
        "SELECT EXISTS (SELECT 1 FROM rotation_attempts
           WHERE attempt_id = ?1 AND agent_id = ?2 AND outcome = 'pending')",
        params![attempt_id, MOVE_AGENT_ID],
        |row| row.get(0),
    )?)
}

/// Every CLIProxy alias of one provider account, as rows to read upstream.
#[doc(hidden)]
pub fn proxy_targets(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<Vec<ProxyTarget>, AccountError> {
    Ok(list(sql, provider)?
        .into_iter()
        .filter(|account| account.provider_account_id == provider_account_id)
        .filter_map(|account| match account.binding {
            Binding::Cliproxy {
                base_url,
                secret_ref,
            } => Some((account.account_id, base_url, secret_ref)),
            _ => None,
        })
        .collect())
}

/// Opaque owners refresh regardless of our row: Local needs no live harness session, CLIProxy a pool read begun after `after_ms` showing its auth_index disabled.
fn ensure_quiesced(
    sql: &Connection,
    account: &AccountSource,
    reads: &ProxyReads,
    after_ms: i64,
) -> Result<(), AccountError> {
    let busy = |reason| AccountError::OwnerNotQuiesced {
        account_id: account.account_id.clone(),
        reason,
    };
    match account.binding {
        Binding::Local { .. } => {
            let live = session::list(sql, None)?.into_iter().any(|handle| {
                handle.key.account_key == account.account_id
                    && !(matches!(handle.state, HandleState::Hibernated | HandleState::Closed)
                        && handle.launch_marker == LaunchMarker::Idle)
            });
            if live {
                return Err(busy("a harness session still holds its home"));
            }
            Ok(())
        }
        Binding::Cliproxy { .. } => match proven_disabled(account, reads, after_ms) {
            Ok(true) => Ok(()),
            Ok(false) => Err(busy("CLIProxy shows its auth_index enabled")),
            Err(reason) => Err(busy(reason)),
        },
        Binding::Custom { .. } => Ok(()),
    }
}

/// F309: before a row takes over, every other alias of its provider account must be quiesced upstream, whatever its SQLite row says.
pub(super) fn ensure_aliases_quiesced(
    sql: &Connection,
    account: &AccountSource,
    reads: &ProxyReads,
) -> Result<(), AccountError> {
    for alias in list(sql, &account.provider)? {
        if alias.provider_account_id == account.provider_account_id
            && alias.account_id != account.account_id
        {
            ensure_quiesced(sql, &alias, reads, i64::MIN)?;
        }
    }
    Ok(())
}

/// A CLIProxy row is enabled only on a pool read, begun after `after_ms`, showing its auth_index enabled.
pub(super) fn ensure_remote_enabled(
    account: &AccountSource,
    reads: &ProxyReads,
    after_ms: i64,
) -> Result<(), AccountError> {
    if !matches!(account.binding, Binding::Cliproxy { .. }) {
        return Ok(());
    }
    let refused = |reason| AccountError::RemoteNotEnabled {
        account_id: account.account_id.clone(),
        reason,
    };
    match proven_disabled(account, reads, after_ms) {
        Ok(false) => Ok(()),
        Ok(true) => Err(refused("CLIProxy shows its auth_index disabled")),
        Err(reason) => Err(refused(reason)),
    }
}

/// The one proof rule: the pool's own read of this account's immutable base, begun strictly after `after_ms`, naming its exact auth_index.
fn proven_disabled(
    account: &AccountSource,
    reads: &ProxyReads,
    after_ms: i64,
) -> Result<bool, &'static str> {
    let snapshot = reads
        .0
        .get(&account.account_id)
        .ok_or("no CLIProxy read was taken")?
        .as_ref()
        .map_err(|reason| *reason)?;
    if snapshot.request_started_at_ms() <= after_ms {
        return Err("the CLIProxy read began before the move");
    }
    snapshot
        .auth_index_disabled(&account.provider, &account.account_id)
        .ok_or("CLIProxy does not list its auth_index exactly once")
}

/// Owner writes to an account a pending move references would change what the move proves; only the move's own phases and recovery write it.
pub(super) fn ensure_not_moving(
    sql: &Connection,
    account: &AccountSource,
) -> Result<(), AccountError> {
    let moving: bool = sql.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM account_sources a WHERE a.account_id = ?2 AND {IN_PENDING_MOVE})"),
        params![MOVE_AGENT_ID, account.account_id],
        |row| row.get(0),
    )?;
    if moving {
        return Err(AccountError::MoveInProgress {
            provider: account.provider.clone(),
            provider_account_id: account.provider_account_id.clone(),
        });
    }
    Ok(())
}

/// A CLIProxy account's `account_id` is its CLIProxy `auth_index`, immutable by trigger.
pub(super) fn proxy_origin(base_url: &str) -> Result<String, AccountError> {
    CliProxyEndpoint::parse(base_url)
        .map(|endpoint| endpoint.origin())
        .map_err(|error| AccountError::Invalid {
            field: "base_url",
            reason: error.to_string(),
        })
}

/// Checks the token against its pending `rotation_attempts` row and both accounts' generations.
fn verified_move(
    sql: &Connection,
    pending: &PendingMove,
) -> Result<(i64, AccountSource, AccountSource), AccountError> {
    let row: Option<(String, String, String, i64)> = sql
        .query_row(
            "SELECT provider, from_account_id, to_account_id, started_at_ms FROM rotation_attempts
             WHERE attempt_id = ?1 AND agent_id = ?2 AND outcome = 'pending'",
            params![pending.attempt_id, MOVE_AGENT_ID],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let (provider, from, to, started_at_ms) =
        row.ok_or(AccountError::InvalidMove("no such pending move"))?;
    if provider != pending.provider
        || from != pending.from_account_id
        || to != pending.to_account_id
    {
        return Err(AccountError::MoveTokenMismatch(
            "the token does not match its attempt",
        ));
    }
    let (source, target) = (load(sql, &from)?, load(sql, &to)?);
    let bound = |account: &AccountSource| {
        account.provider == pending.provider
            && account.provider_account_id == pending.provider_account_id
    };
    if !bound(&source) || !bound(&target) {
        return Err(AccountError::MoveTokenMismatch(
            "an account no longer names the moved provider account",
        ));
    }
    if source.generation != pending.from_generation || target.generation != pending.to_generation {
        return Err(AccountError::MoveTokenMismatch(
            "an account binding changed during the move",
        ));
    }
    Ok((started_at_ms, source, target))
}

/// True for an `account_sources a` row that a pending move names as its source or its target; `?1` is `MOVE_AGENT_ID`.
const IN_PENDING_MOVE: &str = "EXISTS (SELECT 1 FROM rotation_attempts r
    WHERE r.agent_id = ?1 AND r.outcome = 'pending'
      AND (r.from_account_id = a.account_id OR r.to_account_id = a.account_id))";

/// F331: enabled rows outside any pending move, read in one statement so a move cannot publish between two reads.
pub(super) fn routable(
    sql: &Connection,
    provider: &str,
) -> Result<Vec<AccountSource>, AccountError> {
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM account_sources a
         WHERE a.provider = ?2 AND a.enabled = 1 AND NOT {IN_PENDING_MOVE}
         ORDER BY a.priority, a.account_id"
    ))?;
    let rows = stmt
        .query_map(params![MOVE_AGENT_ID, provider], read_row)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().collect()
}

fn finish_move(
    sql: &Connection,
    attempt_id: &str,
    outcome: MoveOutcome,
    now_ms: i64,
) -> Result<(), AccountError> {
    let outcome = match outcome {
        MoveOutcome::Switched => "switched",
        MoveOutcome::RolledBack
        | MoveOutcome::RolledBackWithoutOwner
        | MoveOutcome::UpstreamReactivated => "failed",
        MoveOutcome::AwaitingQuiescence => return Ok(()),
    };
    let finished = sql.execute(
        "UPDATE rotation_attempts SET outcome = ?2, finished_at_ms = ?3
         WHERE attempt_id = ?1 AND agent_id = ?4 AND outcome = 'pending'",
        params![attempt_id, outcome, now_ms, MOVE_AGENT_ID],
    )?;
    if finished != 1 {
        return Err(AccountError::MoveTokenMismatch("the move already finished"));
    }
    Ok(())
}

pub(super) fn ensure_no_pending_move(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<(), AccountError> {
    let pending: bool = sql.query_row(
        "SELECT EXISTS (SELECT 1 FROM rotation_attempts r
           JOIN account_sources a ON a.account_id = r.from_account_id
           WHERE r.agent_id = ?1 AND r.outcome = 'pending'
             AND a.provider = ?2 AND a.provider_account_id = ?3)",
        params![MOVE_AGENT_ID, provider, provider_account_id],
        |row| row.get(0),
    )?;
    if pending {
        return Err(AccountError::MoveInProgress {
            provider: provider.to_owned(),
            provider_account_id: provider_account_id.to_owned(),
        });
    }
    Ok(())
}

/// Wave 3D-1 refresh fence: a durable `refresh_in_progress` marker or an owner transfer blocks a move.
pub(super) fn ensure_unfenced(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
) -> Result<(), AccountError> {
    let key = fence_key(provider, provider_account_id);
    match credential_row::load_account(sql, &key)? {
        Some(row) if row.refresh_in_progress || row.transfer_id.is_some() => {
            Err(AccountError::RefreshFenced { fence_key: key })
        }
        _ => Ok(()),
    }
}

/// F175: a native and a CLIProxy alias of one provider account are never both enabled.
pub(super) fn ensure_no_active_alias(
    sql: &Connection,
    provider: &str,
    provider_account_id: &str,
    account_id: &str,
) -> Result<(), AccountError> {
    let other: Option<String> = sql
        .query_row(
            "SELECT account_id FROM account_sources
             WHERE provider = ?1 AND provider_account_id = ?2 AND enabled = 1 AND account_id <> ?3
             ORDER BY account_id LIMIT 1",
            params![provider, provider_account_id, account_id],
            |row| row.get(0),
        )
        .optional()?;
    match other {
        Some(active_account_id) => Err(AccountError::AliasConflict {
            provider: provider.to_owned(),
            provider_account_id: provider_account_id.to_owned(),
            active_account_id,
        }),
        None => Ok(()),
    }
}

/// Every change that makes `account` its provider account's owner: no refresh or transfer fence, and no other enabled alias.
pub(super) fn ensure_can_activate(
    sql: &Connection,
    account: &AccountSource,
) -> Result<(), AccountError> {
    ensure_unfenced(sql, &account.provider, &account.provider_account_id)?;
    ensure_no_active_alias(
        sql,
        &account.provider,
        &account.provider_account_id,
        &account.account_id,
    )
}
