//! The account pool's answer to a mesh credential refresh.

use crate::mesh::AccountPoolFence;
use crate::mesh::credentials::CredentialError;

/// Fences mesh refresh: a pending move or zero enabled account-pool owner blocks it, and a
/// non-local enabled owner (CLIProxy / Custom) keeps refresh out of the mesh's hands.
pub(crate) struct RoutingAccountFence;

impl AccountPoolFence for RoutingAccountFence {
    fn check(&self, sql: &rusqlite::Connection, account_key: &str) -> Result<(), CredentialError> {
        use crate::routing::accounts::{self, AccountError, Binding};
        let Some((provider, provider_account_id)) = account_key.split_once(':') else {
            return Ok(());
        };
        let map_error = |error: AccountError| match error {
            AccountError::MoveInProgress { .. } => CredentialError::TransferInProgress,
            other => CredentialError::Daemon(crate::error::DaemonError::Invalid(other.to_string())),
        };
        match accounts::refresh_owner(sql, provider, provider_account_id) {
            Ok(Some(owner)) => match owner.binding {
                Binding::Local { .. } => Ok(()),
                Binding::Cliproxy { .. } | Binding::Custom { .. } => Err(CredentialError::Denied(
                    "account refresh is not locally owned",
                )),
            },
            Ok(None) => {
                let managed = accounts::list(sql, provider)
                    .map_err(map_error)?
                    .iter()
                    .any(|row| row.provider_account_id == provider_account_id);
                if managed {
                    Err(CredentialError::TransferInProgress)
                } else {
                    Ok(())
                }
            }
            Err(error) => Err(map_error(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;

    fn pool_db() -> rusqlite::Connection {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open");
        crate::storage::migrate_through(&mut conn, i64::MAX).expect("migrate");
        conn
    }

    fn insert_source(
        conn: &rusqlite::Connection,
        account_id: &str,
        provider_account_id: &str,
        kind: &str,
        enabled: bool,
    ) {
        let (owner, home, base_url, secret_ref) = match kind {
            "local" => ("local_harness", Some("/tmp/akort-home"), None, None),
            "cliproxy" => (
                "cliproxy",
                None,
                Some("https://proxy.test"),
                Some("keychain:p"),
            ),
            "custom" => ("none", None, Some("https://custom.test"), None),
            other => panic!("kind {other}"),
        };
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, base_url, secret_ref,
               created_at_ms, updated_at_ms)
             VALUES (?1, 'claude', ?2, ?3, 0, ?4, ?5, ?6, ?7, ?8, 1, 1)",
            params![
                account_id,
                provider_account_id,
                kind,
                enabled,
                owner,
                home,
                base_url,
                secret_ref
            ],
        )
        .expect("insert source");
    }

    #[test]
    fn fence_allows_unmanaged_credential_account_key() {
        let conn = pool_db();
        assert!(
            RoutingAccountFence
                .check(&conn, "claude:org-unmanaged")
                .is_ok()
        );
        assert!(RoutingAccountFence.check(&conn, "no-colon").is_ok());
    }

    #[test]
    fn fence_allows_enabled_local_source() {
        let conn = pool_db();
        insert_source(&conn, "local-1", "org-1", "local", true);
        assert!(RoutingAccountFence.check(&conn, "claude:org-1").is_ok());
    }

    #[test]
    fn fence_refuses_pending_move_even_with_enabled_source() {
        let conn = pool_db();
        insert_source(&conn, "local-1", "org-1", "local", false);
        insert_source(&conn, "proxy-1", "org-1", "cliproxy", false);
        conn.execute(
            "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('attempt-1', ?1, 'claude', 'local-1', 'proxy-1', ?2, 'pending', 1)",
            params![
                crate::routing::accounts::MOVE_AGENT_ID,
                crate::routing::accounts::MOVE_REASON
            ],
        )
        .expect("insert pending move");
        // Even a source row enabled outside the move (e.g. stale state) cannot bypass the pending fence.
        conn.execute(
            "UPDATE account_sources SET enabled = 1 WHERE account_id = 'proxy-1'",
            [],
        )
        .expect("enable");
        assert!(matches!(
            RoutingAccountFence.check(&conn, "claude:org-1"),
            Err(CredentialError::TransferInProgress)
        ));
    }

    #[test]
    fn fence_refuses_quiesced_account_with_no_enabled_owner() {
        let conn = pool_db();
        insert_source(&conn, "local-1", "org-1", "local", false);
        assert!(matches!(
            RoutingAccountFence.check(&conn, "claude:org-1"),
            Err(CredentialError::TransferInProgress)
        ));
    }

    #[test]
    fn fence_refuses_non_local_owners() {
        for kind in ["cliproxy", "custom"] {
            let conn = pool_db();
            insert_source(&conn, "acct-1", "org-1", kind, true);
            assert!(
                matches!(
                    RoutingAccountFence.check(&conn, "claude:org-1"),
                    Err(CredentialError::Denied(_))
                ),
                "{kind} owner must be refused"
            );
        }
    }
}
