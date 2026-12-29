//! The one question the mesh asks the account pool.

use super::credentials::CredentialError;

/// Whether the account pool lets the mesh refresh this login; the daemon answers from its routing ledger.
pub trait AccountPoolFence: Send + Sync {
    fn check(&self, sql: &rusqlite::Connection, account_key: &str) -> Result<(), CredentialError>;
}
