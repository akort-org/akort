//! The key an agent shows its account's CLIProxy. Two vault slots, and `client_secret_ref` names the active one, which is never overwritten.

use akort_daemon_kernel::mesh::SecretVault;
use zeroize::Zeroizing;

use super::*;

const MAX_SECRET_BYTES: usize = 4096;

/// One of the two vault entries a client key alternates between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientSlot {
    A,
    B,
}

impl ClientSlot {
    pub const ALL: [Self; 2] = [Self::A, Self::B];

    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }
}

/// The one name the secret store files this slot of an account's client key under.
pub fn client_secret_ref(
    scheme: SecretScheme,
    provider: &str,
    account_id: &str,
    slot: ClientSlot,
) -> String {
    let (scheme, slot) = (scheme.name(), slot.name());
    format!("{scheme}:akort/account/{provider}/{account_id}/client-key/{slot}")
}

/// The scheme and slot of a reference issued to this account; any other reference is refused.
pub fn issued_client_slot(
    secret_ref: &str,
    provider: &str,
    account_id: &str,
) -> Result<(SecretScheme, ClientSlot), AccountError> {
    SecretScheme::ALL
        .into_iter()
        .flat_map(|scheme| ClientSlot::ALL.map(|slot| (scheme, slot)))
        .find(|(scheme, slot)| {
            client_secret_ref(*scheme, provider, account_id, *slot) == secret_ref
        })
        .ok_or_else(|| AccountError::Invalid {
            field: "client_key_ref",
            reason: "must be the secret store's ref for this account's client key".into(),
        })
}

/// A client key belongs to a CLIProxy account only, under a reference issued to that account.
pub fn ensure_client_ref_fits(
    account: &NewAccount,
    client_ref: Option<&str>,
) -> Result<(), AccountError> {
    let Some(client_ref) = client_ref else {
        return Ok(());
    };
    if !matches!(account.binding, Binding::Cliproxy { .. }) {
        return Err(AccountError::Invalid {
            field: "client_key_ref",
            reason: "only a CLIProxy account has a client key".into(),
        });
    }
    issued_client_slot(client_ref, &account.provider, &account.account_id).map(drop)
}

/// A key that HTTP carries unchanged: header text without edge spaces, which a proxy would trim away. Never quotes it.
pub fn validate_secret(secret: &[u8]) -> Result<(), AccountError> {
    let refused = |reason: String| AccountError::Invalid {
        field: "secret",
        reason,
    };
    if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
        return Err(refused(format!("must be 1 to {MAX_SECRET_BYTES} bytes")));
    }
    let printable = secret.iter().all(|byte| matches!(byte, b' '..=b'~'));
    if !printable || secret.starts_with(b" ") || secret.ends_with(b" ") {
        return Err(refused(
            "must be printable ASCII without spaces or line breaks around it".into(),
        ));
    }
    Ok(())
}

/// What one launch may use of its account's CLIProxy: all of it belongs to one generation.
pub struct ClientKeyGrant {
    pub provider: String,
    pub base_url: String,
    pub generation: u64,
    pub epoch: u64,
    pub key: Zeroizing<String>,
}

impl std::fmt::Debug for ClientKeyGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientKeyGrant")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("generation", &self.generation)
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// The part of a CLIProxy row a key belongs to; an unchanged one proves that the key read meanwhile is its own.
#[derive(Debug, PartialEq, Eq)]
struct KeyRow {
    provider: String,
    base_url: String,
    client_ref: String,
    generation: u64,
    epoch: u64,
}

/// `None`: not a CLIProxy account. A row that is missing, turned off or moving is an error.
fn key_row(database: &Path, account_id: &str) -> Result<Option<KeyRow>, AccountError> {
    let sql = open_login_database(database)?;
    let snapshot = sql.unchecked_transaction()?;
    let row = load(&snapshot, account_id)?;
    ensure_not_moving(&snapshot, &row)?;
    ensure_no_pending_move(&snapshot, &row.provider, &row.provider_account_id)?;
    if !row.enabled {
        return Err(AccountError::Invalid {
            field: "enabled",
            reason: format!("account {account_id} is turned off; turn it on in Settings, Accounts"),
        });
    }
    let Binding::Cliproxy { base_url, .. } = row.binding else {
        return Ok(None);
    };
    let client_ref = row
        .client_secret_ref
        .ok_or_else(|| no_client_key(account_id))?;
    issued_client_slot(&client_ref, &row.provider, account_id)?;
    let state = credential_state(&snapshot, account_id)?
        .ok_or_else(|| AccountError::NotFound(account_id.to_owned()))?;
    Ok(Some(KeyRow {
        provider: row.provider,
        base_url,
        client_ref,
        generation: state.generation,
        epoch: state.epoch,
    }))
}

async fn read_row_off_thread(
    database: &Path,
    account_id: &str,
) -> Result<Option<KeyRow>, AccountError> {
    let (database, account_id) = (database.to_path_buf(), account_id.to_owned());
    tokio::task::spawn_blocking(move || key_row(&database, &account_id))
        .await
        .map_err(|error| {
            AccountError::Daemon(DaemonError::Invalid(format!(
                "the account was not read: {error}"
            )))
        })?
}

fn no_client_key(account_id: &str) -> AccountError {
    AccountError::Invalid {
        field: "client_key_ref",
        reason: format!(
            "account {account_id} has no stored client key; store one in Settings, Accounts"
        ),
    }
}

/// The key, base URL and generation that belong together: the row, the vault, the row again, repeated once, then refused.
/// `None`: not a CLIProxy account. Disabled, moving and missing rows and a missing key are errors.
pub async fn read_client_key(
    state_dir: &Path,
    vault: &dyn SecretVault,
    account_id: &str,
) -> Result<Option<ClientKeyGrant>, AccountError> {
    let database = state_dir.join(crate::storage::DATABASE_FILE);
    let mut refusal = no_client_key(account_id);
    for _ in 0..2 {
        let Some(row) = read_row_off_thread(&database, account_id).await? else {
            return Ok(None);
        };
        let name = secret_key(&row.client_ref).ok_or_else(|| no_client_key(account_id))?;
        let key = vault.get(name).await?;
        if read_row_off_thread(&database, account_id).await?.as_ref() != Some(&row) {
            refusal = AccountError::Invalid {
                field: "client_key_ref",
                reason: format!("account {account_id} kept changing while its client key was read"),
            };
            continue;
        }
        let Some(key) = key else {
            refusal = no_client_key(account_id);
            continue;
        };
        validate_secret(&key)?;
        let text = std::str::from_utf8(&key).map_err(|_| no_client_key(account_id))?;
        return Ok(Some(ClientKeyGrant {
            provider: row.provider,
            base_url: row.base_url,
            generation: row.generation,
            epoch: row.epoch,
            key: Zeroizing::new(text.to_owned()),
        }));
    }
    tracing::warn!(
        code = "client_key_unreadable",
        account_id,
        error = %refusal,
        "the client key of a CLIProxy account could not be read"
    );
    Err(refusal)
}

/// Points the account at the slot `client_ref` just written: a new generation and a new login. Runs in the caller's
/// transaction, which also calls `credential_restored_in_tx`. `replaces` is the reference the caller read before writing.
pub fn publish_client_key(
    sql: &Connection,
    account_id: &str,
    replaces: Option<&str>,
    client_ref: &str,
    now_ms: i64,
) -> Result<AccountSource, AccountError> {
    atomic(sql, || {
        let current = load(sql, account_id)?;
        ensure_takes_client_key(sql, &current)?;
        let (_, slot) = issued_client_slot(client_ref, &current.provider, account_id)?;
        let active = active_slot(&current)?;
        if current.client_secret_ref.as_deref() != replaces || active == Some(slot) {
            return Err(AccountError::MoveTokenMismatch(
                "the active client key changed meanwhile",
            ));
        }
        sql.execute(
            "UPDATE account_sources SET client_secret_ref = ?2, generation = generation + 1,
               updated_at_ms = ?3 WHERE account_id = ?1",
            params![account_id, client_ref, now_ms],
        )?;
        advance_credential_epoch(sql, account_id)?;
        load(sql, account_id)
    })
}

/// Refuses a client key for a row that is no CLIProxy source or is part of a pending move.
pub fn ensure_takes_client_key(sql: &Connection, row: &AccountSource) -> Result<(), AccountError> {
    ensure_proxied(row)?;
    ensure_not_moving(sql, row)
}

pub fn ensure_proxied(row: &AccountSource) -> Result<(), AccountError> {
    match row.binding {
        Binding::Cliproxy { .. } => Ok(()),
        _ => Err(AccountError::Invalid {
            field: "source_id",
            reason: "names an account that does not run through a CLIProxy".into(),
        }),
    }
}

/// The slot `row` reads its client key from now.
pub fn active_slot(row: &AccountSource) -> Result<Option<ClientSlot>, AccountError> {
    row.client_secret_ref
        .as_deref()
        .map(|client_ref| issued_client_slot(client_ref, &row.provider, &row.account_id))
        .transpose()
        .map(|issued| issued.map(|(_, slot)| slot))
}

#[cfg(all(test, unix))]
#[path = "client_key_tests.rs"]
mod tests;
