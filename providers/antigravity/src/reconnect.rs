//! What a daemon does first on a host an earlier connection used: end the prompts nobody can follow any more.

use std::collections::BTreeSet;

use tokio::sync::OnceCell;

use super::*;

/// Kept by a reconnected host. ACP cannot report on a prompt of an earlier connection, so all of them are cancelled.
#[derive(Default)]
pub(super) struct Recovery {
    cancelled: OnceCell<()>,
    /// One session at a time, so that closing old cards never meets a card of a new turn.
    adopting: tokio::sync::Mutex<()>,
}

pub(super) fn cancel_notification(external_session_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": external_session_id },
    })
}

impl AcpHost {
    /// Sends one `session/cancel` to every bound session, once per reconnect; only a failure is tried again, and until then no session may start.
    pub(super) async fn cancel_earlier_prompts(&self, deadline: Duration) -> Result<(), PoolError> {
        let Some(recovery) = &self.recovery else {
            return Ok(());
        };
        let cancelled = recovery.cancelled.get_or_try_init(|| async {
            let sessions: BTreeSet<String> = self
                .conn
                .read_bindings()?
                .into_iter()
                .filter(|record| !record.unbound)
                .filter_map(|record| record.external_session_id)
                .collect();
            let conn = self.conn.clone();
            // A write cut off midway would corrupt the stream, so it runs detached and only the wait is bounded.
            let writes = tokio::spawn(async move {
                for session in &sessions {
                    conn.send(&cancel_notification(session)).await?;
                }
                Ok::<(), PoolError>(())
            });
            match tokio::time::timeout(deadline, writes).await {
                Ok(written) => written.map_err(|error| {
                    PoolError::Launch(format!("acp: cancel after a reconnect: {error}"))
                })?,
                Err(_) => Err(PoolError::Launch(
                    "acp: the host does not read its input, so its earlier prompts could not be cancelled".into(),
                )),
            }
        });
        cancelled.await.map(|_| ())
    }

    /// Runs `register` for a session bound before the reconnect, after closing the cards its cancelled prompt left.
    pub(super) async fn adopt(
        &self,
        agent_id: &str,
        external_session_id: &str,
        session_gen: i64,
        register: impl FnOnce() + Send,
    ) {
        let Some(recovery) = &self.recovery else {
            return register();
        };
        let _adopting = recovery.adopting.lock().await;
        if self.conn.session(external_session_id).is_none() {
            permissions::close_outstanding(&self.conn, agent_id, session_gen).await;
        }
        register();
    }
}

#[cfg(all(test, unix))]
#[path = "reconnect_tests.rs"]
mod tests;
