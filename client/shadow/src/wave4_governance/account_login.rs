// SPDX-License-Identifier: AGPL-3.0-only
//! `ContinueAccountLogin` as the daemon answers it: a direct call that leaves no receipt and keeps neither link nor code.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_accounts::account_name::NamedAccount;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

use super::named_login::add_named_account;
use super::{R, Shared, serves};
use crate::atlas::{REJECTED_SIGN_IN_CODE, SIGN_IN_URL};
use crate::world::World;
use crate::{
    ClientError, Ctx, Rejection, ShadowControls, current_caller_device_id, issue, receipt_key, v1,
};

const OWNER_ONLY: &str = "ContinueAccountLogin is restricted to the owner";
const NOT_YOURS: &str = "No sign-in that you started on this device is waiting for a code.";
const CODE_USED: &str =
    "This sign-in takes only one code and is finishing now. If it fails, start again.";
const ALREADY_ENDED: &str = "This sign-in has already ended. Start again.";

/// The daemon's `Starting` is missing: the demo's link is there at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    AwaitingCode,
    Finishing,
    Ended,
}

#[derive(Debug)]
struct SignIn {
    device_id: String,
    provider: String,
    /// The account it signs in to; empty when it has neither a name nor a source.
    account_id: String,
    /// The account it adds; `None` when it renews one or has neither a name nor a source.
    adds: Option<NamedAccount>,
    state: State,
}

/// The sign-ins with a pasted code, by the key of the receipt that started each.
#[derive(Debug, Default)]
pub(crate) struct SignIns {
    all: BTreeMap<String, SignIn>,
    held: Option<oneshot::Receiver<()>>,
}

pub(super) fn open(
    w: &mut World,
    ctx: &Ctx,
    provider: &str,
    account_id: &str,
    adds: Option<NamedAccount>,
) {
    let sign_in = SignIn {
        device_id: ctx.device_id.clone(),
        provider: provider.to_owned(),
        account_id: account_id.to_owned(),
        adds,
        state: State::AwaitingCode,
    };
    let key = receipt_key(&ctx.device_id, &ctx.request_id);
    w.sign_ins.all.insert(key, sign_in);
}

pub(super) fn is_pending(w: &World, account_id: &str) -> bool {
    let mut all = w.sign_ins.all.values();
    all.any(|one| one.state != State::Ended && one.account_id.eq_ignore_ascii_case(account_id))
}

/// Ends the sign-in that `device_id` left waiting for `account_id`; one that has its code goes on.
pub(super) fn replace(w: &mut World, device_id: &str, account_id: &str) {
    let mut all = w.sign_ins.all.iter();
    let waiting = all.find(|(_, one)| {
        one.state == State::AwaitingCode
            && one.device_id == device_id
            && one.account_id == account_id
    });
    let Some(key) = waiting.map(|(key, _)| key.clone()) else {
        return;
    };
    tracing::info!(
        account_id,
        "a sign-in gives way to a newer one with its name"
    );
    end(w, &key, Err(failed()));
}

fn failed() -> (v1::ReceiptPhase, Rejection) {
    let failure = issue(v1::IssueCode::ProviderFailure);
    (v1::ReceiptPhase::Failed, failure)
}

/// Returns the device that started it.
fn set_ended(w: &mut World, key: &str) -> Option<String> {
    let Some(sign_in) = w.sign_ins.all.get_mut(key) else {
        tracing::warn!("an unknown sign-in cannot end");
        return None;
    };
    sign_in.state = State::Ended;
    Some(sign_in.device_id.clone())
}

/// Settles the receipt that started the sign-in: with the new account source, or with why there is none.
fn end(w: &mut World, key: &str, outcome: Result<v1::Ref, (v1::ReceiptPhase, Rejection)>) {
    let Some(device_id) = set_ended(w, key) else {
        return;
    };
    let Some(stored) = w.receipts.get(key) else {
        tracing::warn!("a sign-in ended without a receipt to settle");
        return;
    };
    let accepted = stored.receipt.clone();
    let settled = match outcome {
        Ok(source) => v1::Receipt {
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: source.revision,
            result: Some(source),
            ..accepted
        },
        Err((phase, issue)) => v1::Receipt {
            phase: Some(phase as i32),
            revision: issue.current_revision.unwrap_or_default(),
            result: None,
            issue: Some(*issue),
            ..accepted
        },
    };
    w.settle_receipt(&device_id, settled);
}

/// What the provider's CLI does with its one code.
fn finish(w: &mut World, key: &str, code_is_good: bool) {
    let Some(sign_in) = w.sign_ins.all.get(key) else {
        tracing::warn!("an unknown sign-in cannot finish");
        return;
    };
    let provider = sign_in.provider.clone();
    let (adds, renews) = (sign_in.adds.clone(), sign_in.account_id.clone());
    let outcome = match adds {
        // As on the daemon, a receipt of such a sign-in stays accepted; only the poll tells that it ended.
        None if renews.is_empty() => {
            tracing::info!(provider, code_is_good, "a sign-in without an account ended");
            set_ended(w, key);
            return;
        }
        _ if !code_is_good => Err(failed()),
        Some(account) => add_named_account(w, &provider, account)
            .map_err(|refused| (v1::ReceiptPhase::Rejected, refused)),
        None => {
            let source = w.governance.sources.get(&renews);
            source
                .and_then(|source| source.r#ref.clone())
                .ok_or_else(failed)
        }
    };
    if let Err((phase, issue)) = &outcome {
        tracing::warn!(provider, ?phase, ?issue, "a sign-in failed");
    }
    end(w, key, outcome);
}

impl Shared {
    fn check_continue(&self, request: &v1::ContinueAccountLoginRequest) -> R<()> {
        self.require_owner("ContinueAccountLogin")
            .map_err(|_| ClientError::Unauthorized(OWNER_ONLY.into()))?;
        serves(&self.world.lock(), request.target.as_ref())?;
        Ok(akort_proto::validate_continue_account_login(request)?)
    }

    pub(crate) fn continue_account_login(
        &self,
        mut request: v1::ContinueAccountLoginRequest,
    ) -> R<v1::ContinueAccountLoginResponse> {
        use v1::AccountLoginState as Wire;

        let checked = self.check_continue(&request);
        let code = request.code.take().map(Zeroizing::new);
        checked?;
        let key = receipt_key(&current_caller_device_id(), &request.client_request_id);
        let mut guard = self.world.lock();
        let sign_ins = &mut guard.sign_ins;
        let sign_in = sign_ins.all.get_mut(&key);
        let sign_in = sign_in.ok_or_else(|| ClientError::NotFound(NOT_YOURS.into()))?;
        // How a client sees the daemon's `FailedPrecondition`.
        let refused = |text: &str| Err(ClientError::InvalidPageCut(text.into()));
        let (state, link) = match (sign_in.state, code) {
            (State::AwaitingCode, None) => (Wire::AwaitingCode, SIGN_IN_URL),
            (State::Finishing, None) => (Wire::Finishing, ""),
            (State::Ended, None) => (Wire::Ended, ""),
            (State::Finishing, Some(_)) => return refused(CODE_USED),
            (State::Ended, Some(_)) => return refused(ALREADY_ENDED),
            (State::AwaitingCode, Some(code)) => {
                sign_in.state = State::Finishing;
                let code_is_good = code.as_str() != REJECTED_SIGN_IN_CODE;
                let (world, held) = (Arc::clone(&self.world), sign_ins.held.take());
                tokio::spawn(async move {
                    if let Some(held) = held {
                        // A dropped sender lets the sign-in go on too.
                        held.await.ok();
                    }
                    finish(&mut world.lock(), &key, code_is_good);
                });
                (Wire::Finishing, "")
            }
        };
        Ok(v1::ContinueAccountLoginResponse {
            state: Some(state as i32),
            sign_in_url: link.to_owned(),
        })
    }
}

impl ShadowControls {
    /// The next sign-in that gets its code stays `Finishing` until the sender is used or dropped.
    pub fn hold_next_sign_in(&self) -> oneshot::Sender<()> {
        let (go_on, held) = oneshot::channel();
        self.shared.world.lock().sign_ins.held = Some(held);
        go_on
    }
}

#[cfg(test)]
mod tests;
