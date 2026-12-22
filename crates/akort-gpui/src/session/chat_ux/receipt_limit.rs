//! A receipt that must come in time; composers never use it, because their request may still commit.

use std::time::Duration;

use akort_client::{ClientError, Rpc};

use crate::v1;

const RECEIPT_TIMEOUT: Duration = Duration::from_secs(60);

/// `rpc`, or an error once no receipt came within [`RECEIPT_TIMEOUT`].
pub(in crate::session) async fn bounded_receipt(
    rpc: Rpc<v1::Receipt>,
) -> Result<v1::Receipt, ClientError> {
    receipt_within(rpc, RECEIPT_TIMEOUT).await
}

async fn receipt_within(
    rpc: Rpc<v1::Receipt>,
    limit: Duration,
) -> Result<v1::Receipt, ClientError> {
    tokio::time::timeout(limit, rpc).await.unwrap_or_else(|_| {
        Err(ClientError::Transport(format!(
            "no receipt within {}s; check the thread before sending again",
            limit.as_secs()
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_receipt_fails_after_the_limit() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let never: Rpc<v1::Receipt> = Box::pin(std::future::pending());
        let outcome = rt.block_on(receipt_within(never, Duration::from_millis(5)));
        assert!(matches!(outcome, Err(ClientError::Transport(m)) if m.contains("no receipt")));
    }
}
