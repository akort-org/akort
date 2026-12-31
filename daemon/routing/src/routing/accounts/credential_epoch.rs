//! Which login of an account the provider rejected: `rejected_epoch = credential_epoch`. The caller changes `Account.sign_in_required` in the same transaction.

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

#[cfg(test)]
mod tests;
