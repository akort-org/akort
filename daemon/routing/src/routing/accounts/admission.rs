use super::*;

pub(super) fn io_error(error: std::io::Error) -> AccountError {
    AccountError::Daemon(DaemonError::Invalid(format!("account home: {error}")))
}

/// Writes an account's API key under the one name the secret store files it and returns its `secret_ref`.
pub async fn mint_account_secret(
    vault: &dyn akort_daemon_kernel::mesh::SecretVault,
    scheme: SecretScheme,
    provider: &str,
    account_id: &str,
    secret: &[u8],
) -> Result<String, AccountError> {
    single_component("provider", provider)?;
    single_component("account_id", account_id)?;
    if secret.is_empty() {
        return Err(AccountError::Invalid {
            field: "secret",
            reason: "must not be empty".into(),
        });
    }
    let secret_ref = account_secret_ref(scheme, provider, account_id);
    let key = secret_key(&secret_ref).expect("an issued secret_ref names a key");
    vault.put(key, secret).await?;
    Ok(secret_ref)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationAttemptRecord {
    pub attempt_id: String,
    pub agent_id: String,
    pub provider: String,
    pub from_account_id: Option<String>,
    pub to_account_id: Option<String>,
    pub reason: String,
    pub outcome: String,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
}

/// Agent rotation history, oldest first; owner source moves (`MOVE_AGENT_ID`) never appear in it.
pub fn list_rotation_attempts(
    sql: &Connection,
    agent_id: Option<&str>,
) -> Result<Vec<RotationAttemptRecord>, AccountError> {
    let mut stmt = sql.prepare(
        "SELECT attempt_id, agent_id, provider, from_account_id, to_account_id, reason, outcome,
           started_at_ms, finished_at_ms
         FROM rotation_attempts
         WHERE agent_id <> ?1 AND (?2 IS NULL OR agent_id = ?2)
         ORDER BY started_at_ms, attempt_id",
    )?;
    let rows = stmt
        .query_map(params![MOVE_AGENT_ID, agent_id], |row| {
            Ok(RotationAttemptRecord {
                attempt_id: row.get(0)?,
                agent_id: row.get(1)?,
                provider: row.get(2)?,
                from_account_id: row.get(3)?,
                to_account_id: row.get(4)?,
                reason: row.get(5)?,
                outcome: row.get(6)?,
                started_at_ms: row.get(7)?,
                finished_at_ms: row.get(8)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Whether `agent_id`'s open session handles all run on `expected_account_id`: `Ok(false)` when it has none, an error on any other account.
pub fn assert_session_account_key(
    sql: &Connection,
    agent_id: &str,
    expected_account_id: &str,
) -> Result<bool, AccountError> {
    let open: Vec<_> = session::list_for_agent(sql, agent_id)?
        .into_iter()
        .filter(|handle| handle.state != HandleState::Closed)
        .collect();
    if let Some(handle) = open
        .iter()
        .find(|handle| handle.key.account_key != expected_account_id)
    {
        return Err(AccountError::Invalid {
            field: "account_key",
            reason: format!(
                "agent {agent_id} has a session on account {}, not {expected_account_id}",
                handle.key.account_key
            ),
        });
    }
    Ok(!open.is_empty())
}

/// Boot, inside `AkortDaemon::open` before `settle_interrupted_refreshes`: settles nothing synchronously.
/// Every move has a Local or CLIProxy side, whose home pin or upstream state only `recover_moves_async` can prove, so each stays
/// pending (and its refresh fence held) until that pass.
#[doc(hidden)]
pub fn recover_moves_at_boot(_tx: &mut Tx) -> Result<usize, Rejection> {
    Ok(0)
}

#[doc(hidden)]
pub enum RecoverError {
    /// The store itself failed; recovery cannot go on.
    Fatal(String),
    /// This move alone could not be settled.
    Move(String),
}

/// Stands in for CLIProxy when the host has no vault: every read fails, so nothing is ever proven enabled or quiesced upstream.
#[doc(hidden)]
pub struct NoVaultProxyReader;

impl ProxyReader for NoVaultProxyReader {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> crate::Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        Box::pin(async { Err(CliProxyError::ManagementKeyUnavailable) })
    }
}

/// What a command's async admission proved, handed to its transactional half.
#[doc(hidden)]
pub struct AdmittedAccountOp(#[doc(hidden)] pub Result<Admitted, Rejection>);

/// Serializes add/update admission per `account_id` from its pre-probe checks through the writer's commit.
#[doc(hidden)]
pub fn account_admission_locks() -> &'static AccountLocks {
    static LOCKS: std::sync::OnceLock<AccountLocks> = std::sync::OnceLock::new();
    LOCKS.get_or_init(AccountLocks::new)
}

#[doc(hidden)]
pub enum Admitted {
    Add {
        pool: AccountPool,
        account: NewAccount,
        label: String,
        enabled: bool,
        reads: ProxyReads,
        import: Option<Box<identity::AdmittedImport>>,
        state_dir: PathBuf,
        _admission: OwnedMutexGuard<()>,
        /// Held when the row is enabled without an import, which brings its own.
        _provider: Option<OwnedMutexGuard<()>>,
    },
    Update {
        pool: AccountPool,
        /// Held only by an update that found the row disabled; no other one may enable it.
        enabling: Option<OwnedMutexGuard<()>>,
        reads: ProxyReads,
        state_dir: PathBuf,
        _admission: OwnedMutexGuard<()>,
    },
    /// Removal needs nothing from admission: its whole check runs in the transaction.
    Remove,
}

impl AdmittedAccountOp {
    #[doc(hidden)]
    pub fn admitted(self) -> Result<Admitted, Rejection> {
        self.0
    }
}
