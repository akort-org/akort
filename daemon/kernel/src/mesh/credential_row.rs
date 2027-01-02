use rusqlite::{OptionalExtension, params};

use crate::error::{DaemonError, Rejection};
use crate::mesh::CredentialAccountState;

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("credential sharing needs a secret vault on this host")]
    NoVault,
    #[error("host keys are not installed")]
    NoHostKeys,
    #[error("host-pinned opaque CLI accounts cannot share refresh (D8)")]
    OpaqueCli,
    #[error("credential account or grant not found")]
    NotFound,
    #[error("permission denied: {0}")]
    Denied(&'static str),
    #[error("stale credential fence: {0}")]
    Stale(&'static str),
    #[error("credential grant is tombstoned")]
    Tombstoned,
    #[error("lease expired")]
    Expired,
    #[error("account needs interactive re-authorization")]
    AuthRequired,
    #[error("an owner transfer is in progress")]
    TransferInProgress,
    #[error("purge proof rejected: {0}")]
    BadProof(&'static str),
    /// Class 1 keys are not single-owner; there is nothing to transfer.
    #[error("static (Class 1) credentials cannot change owner")]
    StaticNotTransferable,
    /// The successor already applied this exact transfer; the old owner counts it as the ack.
    #[error("this transfer is already activated")]
    AlreadyActivated,
    #[error("sealed lease rejected")]
    Seal,
    #[error("token endpoint unavailable: {0}")]
    Unavailable(String),
    #[error(transparent)]
    Daemon(#[from] DaemonError),
    #[error("writer: {0}")]
    Status(#[from] tonic::Status),
    #[error("writer rejected the transaction")]
    Rejected(Rejection),
}

impl From<CredentialError> for tonic::Status {
    fn from(error: CredentialError) -> Self {
        use tonic::Status;
        let message = error.to_string();
        match error {
            CredentialError::NoVault | CredentialError::NoHostKeys => Status::unavailable(message),
            CredentialError::OpaqueCli
            | CredentialError::Denied(_)
            | CredentialError::BadProof(_)
            | CredentialError::Seal => Status::permission_denied(message),
            CredentialError::NotFound => Status::not_found(message),
            CredentialError::Stale(_)
            | CredentialError::Tombstoned
            | CredentialError::Expired
            | CredentialError::TransferInProgress
            | CredentialError::StaticNotTransferable => Status::failed_precondition(message),
            CredentialError::AuthRequired => Status::unauthenticated(message),
            CredentialError::AlreadyActivated => Status::already_exists(message),
            CredentialError::Unavailable(_) => Status::unavailable(message),
            CredentialError::Daemon(error) => error.into(),
            CredentialError::Status(status) => status,
            CredentialError::Rejected(rejection) => crate::error::issue_status(rejection),
        }
    }
}

/// Wake key of every commit that may end what holds an account: a refresh or transfer mark below, or a pending source move.
pub const ACCOUNT_HOLD: &str = "account_hold";

/// `credential_accounts` row.
#[derive(Debug, Clone)]
pub struct AccountRow {
    pub account_key: String,
    pub owner_env_id: String,
    pub owner_epoch: u64,
    pub state: CredentialAccountState,
    pub transfer_id: Option<String>,
    pub successor_env_id: Option<String>,
    pub refresh_in_progress: bool,
    pub old_token_digest: Option<Vec<u8>>,
    pub purge_proof: Option<Vec<u8>>,
    pub updated_at_ms: i64,
    /// `static` or `oauth_lease`; fixed at enrollment (by trigger).
    pub kind: String,
    pub token_revision: u64,
    pub activation_acked_at_ms: Option<i64>,
    pub activated_transfer_id: Option<String>,
}

pub fn load_account(
    sql: &rusqlite::Connection,
    account_key: &str,
) -> Result<Option<AccountRow>, CredentialError> {
    let row = sql
        .query_row(
            "SELECT owner_env_id, owner_epoch, state, transfer_id, successor_env_id,
                    refresh_in_progress, old_token_digest, purge_proof, updated_at_ms, kind,
                    token_revision, activation_acked_at_ms, activated_transfer_id
             FROM credential_accounts WHERE account_key = ?1",
            params![account_key],
            |row| {
                Ok((
                    AccountRow {
                        account_key: account_key.to_owned(),
                        owner_env_id: row.get(0)?,
                        owner_epoch: row.get::<_, i64>(1)? as u64,
                        state: CredentialAccountState::Active,
                        transfer_id: row.get(3)?,
                        successor_env_id: row.get(4)?,
                        refresh_in_progress: row.get(5)?,
                        old_token_digest: row.get(6)?,
                        purge_proof: row.get(7)?,
                        updated_at_ms: row.get(8)?,
                        kind: row.get(9)?,
                        token_revision: row.get::<_, i64>(10)? as u64,
                        activation_acked_at_ms: row.get(11)?,
                        activated_transfer_id: row.get(12)?,
                    },
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(mut account, state)| {
        account.state = CredentialAccountState::parse(&state)
            .ok_or(CredentialError::Denied("unknown credential account state"))?;
        Ok(account)
    })
    .transpose()
}

impl From<rusqlite::Error> for CredentialError {
    fn from(error: rusqlite::Error) -> Self {
        CredentialError::Daemon(DaemonError::Sqlite(error))
    }
}
