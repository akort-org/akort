//! The keys of a CLIProxy account, from the clipboard to the host: never in a command, a draft or a log.

use akort_client::{ClientError, Rpc};
use gpui::{ClipboardEntry, ClipboardItem, Context};
use zeroize::Zeroizing;

use super::receipts::BackgroundCall;
use super::{DesktopSession, ReceiptOutcome, classify_receipt};
use crate::v1::{self, AccountLifecycleStatus as Status};

pub(super) const ACCOUNT_CHANGED: &str = "This account changed meanwhile. Check it and try again.";
const STILL_REJECTED: &str =
    "The proxy still rejects this key. Replace it, or allow it in CLIProxy and reconnect.";
const PROXY_SILENT: &str =
    "Akort could not ask the proxy about this key. Check that the proxy runs and try again.";

/// A pasted key. It has no `Debug` and no way to read it back, and its bytes are wiped when it is dropped.
pub struct AccountKey(Zeroizing<Vec<u8>>);

impl AccountKey {
    /// The first text of `item`, without the space or line break that is often copied with a key.
    pub fn from_clipboard(item: ClipboardItem) -> Option<Self> {
        item.into_entries().find_map(|entry| {
            let ClipboardEntry::String(text) = entry else {
                return None;
            };
            let text = Zeroizing::new(text.into_text());
            let key = text.trim();
            (!key.is_empty()).then(|| Self(Zeroizing::new(key.as_bytes().to_vec())))
        })
    }

    /// One more buffer with the same key, for a request that may have to be repeated.
    pub fn duplicate(&self) -> Self {
        Self(self.0.clone())
    }

    pub fn same_as(&self, other: &Self) -> bool {
        *self.0 == *other.0
    }
}

fn issue_code(receipt: &v1::Receipt) -> Option<v1::IssueCode> {
    let code = receipt.issue.as_ref()?.code?;
    v1::IssueCode::try_from(code).ok()
}

/// Whether the host refused a change because the row it was made from is outdated.
pub(super) fn is_conflict(receipt: &v1::Receipt) -> bool {
    issue_code(receipt) == Some(v1::IssueCode::RevisionConflict)
}

/// The host's own words, without the names of the error and the field around them.
fn host_text(error: &ClientError) -> String {
    let text = match error {
        ClientError::InvalidArgument(text)
        | ClientError::InvalidPageCut(text)
        | ClientError::Unauthorized(text)
        | ClientError::OwnerOnly(text)
        | ClientError::NotFound(text)
        | ClientError::Conflict(text)
        | ClientError::Transport(text) => text.as_str(),
        other => return other.to_string(),
    };
    text.strip_prefix("account source field ")
        .and_then(|rest| rest.split_once(" is invalid: "))
        .map_or(text, |(_, reason)| reason)
        .to_owned()
}

fn reconnect_answer(receipt: &v1::Receipt) -> Result<(), String> {
    let reason = match classify_receipt("reconnect account", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => return Ok(()),
        ReceiptOutcome::Rejected(reason) | ReceiptOutcome::Failed(reason) => reason,
    };
    tracing::warn!(
        code = "rejected_account_not_reconnected",
        %reason,
        "the host did not reconnect a rejected account"
    );
    Err(match issue_code(receipt) {
        Some(v1::IssueCode::GateBlocked) => STILL_REJECTED.to_owned(),
        Some(v1::IssueCode::Unsupported) => PROXY_SILENT.to_owned(),
        Some(v1::IssueCode::RevisionConflict) => ACCOUNT_CHANGED.to_owned(),
        _ => reason,
    })
}

impl DesktopSession {
    /// Stores one key and gives `on_settled` its reference, or the host's reason. Neither can hold the key.
    pub fn store_account_key(
        &mut self,
        provider_key: &str,
        source_id: &str,
        kind: v1::AccountSecretKind,
        key: AccountKey,
        cx: &mut Context<Self>,
        on_settled: impl FnOnce(&mut Self, Result<String, String>, &mut Context<Self>) + 'static,
    ) {
        let stored = self
            .store
            .store_account_secret(provider_key, source_id, kind, key.0);
        let rpc: Rpc<Result<String, ClientError>> = Box::pin(async move { Ok(stored.await) });
        let call = BackgroundCall::new("store account key", source_id);
        let accept = |stored: Result<String, ClientError>| stored.map_err(|e| host_text(&e));
        self.run_background(call, rpc, cx, accept, on_settled);
    }

    /// Reads the account sources again and says whether that worked, with the new rows already in `snapshot`.
    pub fn reload_account_sources(
        &mut self,
        cx: &mut Context<Self>,
        on_settled: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let rpc = self.store.refresh_account_sources();
        let call = BackgroundCall::new("reload account sources", "all accounts");
        self.run_background(call, rpc, cx, |_| Ok(()), on_settled);
    }

    /// Asks the host to try a rejected proxy account again. The mark itself only goes with the host's own event.
    pub fn reconnect_rejected_account(
        &mut self,
        harness_key: &str,
        account_id: &str,
        cx: &mut Context<Self>,
        on_settled: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let account_id = account_id.to_owned();
        let status = self.snapshot.accounts.get(&account_id);
        let status = status.and_then(|account| account.status);
        // The host resumes such an account whether or not its key works now.
        let only_resumes = [Status::AccountStatusDraining, Status::AccountStatusDisabled]
            .iter()
            .any(|held| status == Some(*held as i32));
        let handle = self.rt.spawn(self.store.set_account_status(
            harness_key,
            &account_id,
            Status::AccountStatusActive,
            v1::AccountDrainPolicy::AccountDrainKeepPins,
        ));
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.receive_store_snapshot(session.store.snapshot(), cx);
                let answer = match outcome {
                    Ok(Ok(receipt)) => reconnect_answer(&receipt),
                    Ok(Err(error)) => {
                        tracing::warn!(%error, account_id, "a reconnect was not answered");
                        Err(host_text(&error))
                    }
                    Err(join) => {
                        tracing::warn!(error = %join, account_id, "a reconnect stopped early");
                        Err("The reconnect stopped unexpectedly. Try again.".to_owned())
                    }
                };
                let account = session.snapshot.accounts.get(&account_id);
                let is_marked = account.is_some_and(|one| one.sign_in_required.is_some());
                let answer = answer.and_then(|()| match only_resumes && is_marked {
                    true => Err(STILL_REJECTED.to_owned()),
                    false => Ok(()),
                });
                on_settled(session, answer, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests;
