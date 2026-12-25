//! What became of a named sign-in, read from the receipt the host settles when the provider's login ends.

use super::StoreSnapshot;
use crate::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedLoginOutcome {
    /// Still running, or the host has not answered yet.
    Open,
    Added {
        account_id: String,
    },
    AlreadyConnected {
        account_id: String,
    },
    /// The host refused what the sign-in saved, without naming an account.
    Refused,
    Failed,
}

/// `client_request_id` is the one on the receipt of `AkortStore::launch_named_account_login`, or of a new sign-in to an account when its provider takes a pasted code.
pub fn named_login_outcome(snapshot: &StoreSnapshot, client_request_id: &str) -> NamedLoginOutcome {
    let Some(receipt) = snapshot.receipts.get(client_request_id) else {
        return NamedLoginOutcome::Open;
    };
    let phase = receipt
        .phase
        .and_then(|phase| v1::ReceiptPhase::try_from(phase).ok());
    match phase {
        None | Some(v1::ReceiptPhase::Accepted) => NamedLoginOutcome::Open,
        Some(v1::ReceiptPhase::Completed) => account_id(receipt.result.as_ref())
            .map_or(NamedLoginOutcome::Failed, |account_id| {
                NamedLoginOutcome::Added { account_id }
            }),
        Some(v1::ReceiptPhase::Rejected) => receipt
            .issue
            .as_ref()
            .filter(|issue| issue.code == Some(v1::IssueCode::GateBlocked as i32))
            .and_then(|issue| account_id(issue.blockers.as_ref()))
            .map_or(NamedLoginOutcome::Refused, |account_id| {
                NamedLoginOutcome::AlreadyConnected { account_id }
            }),
        Some(v1::ReceiptPhase::Failed) => NamedLoginOutcome::Failed,
    }
}

fn account_id(row: Option<&v1::Ref>) -> Option<String> {
    row.filter(|r| matches!(r.kind.as_str(), "account_source" | "account_sources"))
        .filter(|r| !r.id.is_empty())
        .map(|r| r.id.clone())
}
