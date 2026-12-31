//! Which login of an account the provider rejected: `rejected_epoch = credential_epoch`. The caller changes `Account.sign_in_required` in the same transaction.

use akort_provider_types::launch::AccountStamp;

use super::*;

/// Stored counters start at 1, so a number too large to store becomes -1 and matches nothing.
fn db_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(-1)
}

/// Marks the login of `epoch` (`None`: the current one) as rejected; `false` when that epoch is not current, which marks nothing.
pub fn reject_credential(
    sql: &Connection,
    account_id: &str,
    epoch: Option<u64>,
) -> Result<bool, AccountError> {
    let (marked, current): (bool, i64) = sql
        .query_row(
            "UPDATE account_sources SET rejected_epoch =
               CASE WHEN ifnull(?2, credential_epoch) = credential_epoch
                 THEN credential_epoch ELSE rejected_epoch END
             WHERE account_id = ?1
             RETURNING ifnull(?2, credential_epoch) = credential_epoch, credential_epoch",
            params![account_id, epoch.map(db_int)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| AccountError::NotFound(account_id.to_owned()))?;
    if let Some(epoch) =
        epoch.filter(|epoch| i64::try_from(*epoch).map_or(true, |epoch| epoch > current))
    {
        tracing::warn!(%account_id, epoch, current, "a rejection names a login newer than the stored one; nothing was marked");
    }
    Ok(marked)
}

/// Clears the rejection of a login proven to work, repeatably; `false` when `generation` or `epoch` has moved, which clears nothing.
pub fn confirm_credential(
    sql: &Connection,
    account_id: &str,
    generation: u64,
    epoch: u64,
) -> Result<bool, AccountError> {
    sql.query_row(
        "UPDATE account_sources SET rejected_epoch =
           CASE WHEN generation = ?2 AND credential_epoch = ?3 THEN NULL ELSE rejected_epoch END
         WHERE account_id = ?1
         RETURNING generation = ?2 AND credential_epoch = ?3",
        params![account_id, db_int(generation), db_int(epoch)],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| AccountError::NotFound(account_id.to_owned()))
}

/// Which login an account's source holds now, and which one the provider rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialState {
    pub generation: u64,
    pub epoch: u64,
    pub rejected_epoch: Option<u64>,
}

impl CredentialState {
    pub fn is_rejected(&self) -> bool {
        self.rejected_epoch == Some(self.epoch)
    }

    /// The numbers a launch records.
    pub fn stamp(&self) -> AccountStamp {
        AccountStamp {
            generation: self.generation,
            credential_epoch: self.epoch,
        }
    }
}

/// `None` when the account has no source row.
pub fn credential_state(
    sql: &Connection,
    account_id: &str,
) -> Result<Option<CredentialState>, AccountError> {
    let row = sql
        .query_row(
            "SELECT generation, credential_epoch, rejected_epoch FROM account_sources
             WHERE account_id = ?1",
            params![account_id],
            |row| {
                Ok(CredentialState {
                    generation: row.get::<_, i64>(0)? as u64,
                    epoch: row.get::<_, i64>(1)? as u64,
                    rejected_epoch: row.get::<_, Option<i64>>(2)?.map(|epoch| epoch as u64),
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// The same for a caller outside a transaction; `None` also where there is no account database.
pub fn credential_state_at(
    state_dir: &Path,
    account_id: &str,
) -> Result<Option<CredentialState>, String> {
    let unreadable =
        |error: &dyn std::fmt::Display| format!("account database is unreadable: {error}");
    let database = state_dir.join(crate::storage::DATABASE_FILE);
    if !database.try_exists().map_err(|error| unreadable(&error))? {
        return Ok(None);
    }
    let sql = open_login_database(&database).map_err(|error| unreadable(&error))?;
    credential_state(&sql, account_id).map_err(|error| unreadable(&error))
}

/// A login was proven new: epoch + 1. The caller calls `credential_restored_in_tx` in the same transaction.
pub fn advance_credential_epoch(sql: &Connection, account_id: &str) -> Result<u64, AccountError> {
    sql.query_row(
        "UPDATE account_sources SET credential_epoch = credential_epoch + 1
         WHERE account_id = ?1 RETURNING credential_epoch",
        params![account_id],
        |row| Ok(row.get::<_, i64>(0)? as u64),
    )
    .optional()?
    .ok_or_else(|| AccountError::NotFound(account_id.to_owned()))
}

#[cfg(test)]
mod tests;
