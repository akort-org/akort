//! What a launch may rely on about its account's row, read without writing anything.

use super::*;

/// An account's row as a launch sees it, read in one snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchSource {
    pub kind: v1::AccountSourceKind,
    pub enabled: bool,
    /// No owner move is pending, and a Local row has its recorded home pin.
    pub verified: bool,
    pub generation: u64,
}

/// The row behind `account_key`; `None` only where there is no account database at all. An unreadable database or a missing row is an error.
pub fn launch_source_kind(
    daemon_state_dir: &Path,
    account_key: &str,
) -> Result<Option<LaunchSource>, String> {
    let unreadable =
        |error: &dyn std::fmt::Display| format!("account database is unreadable: {error}");
    let database = daemon_state_dir.join(crate::storage::DATABASE_FILE);
    if !database.try_exists().map_err(|error| unreadable(&error))? {
        return Ok(None);
    }
    let sql = open_login_database(&database).map_err(|error| unreadable(&error))?;
    let snapshot = sql
        .unchecked_transaction()
        .map_err(|error| unreadable(&error))?;
    let row = get(&snapshot, account_key)
        .map_err(|error| unreadable(&error))?
        .ok_or_else(|| {
            format!("account {account_key} is not registered; add it in Settings, Accounts")
        })?;
    let settled = match ensure_not_moving(&snapshot, &row)
        .and_then(|()| ensure_no_pending_move(&snapshot, &row.provider, &row.provider_account_id))
    {
        Ok(()) => true,
        Err(AccountError::MoveInProgress { .. }) => false,
        Err(error) => return Err(unreadable(&error)),
    };
    let pinned = match &row.binding {
        Binding::Local { .. } => HomePin::load(&snapshot, account_key)
            .map_err(|error| unreadable(&error))?
            .is_some(),
        Binding::Cliproxy { .. } | Binding::Custom { .. } => true,
    };
    Ok(Some(LaunchSource {
        kind: row.binding.kind(),
        enabled: row.enabled,
        verified: settled && pinned,
        generation: row.generation,
    }))
}

#[cfg(all(test, unix))]
#[path = "launch_source_tests.rs"]
mod tests;
