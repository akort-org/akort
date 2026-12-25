// SPDX-License-Identifier: AGPL-3.0-only
//! Settles the command receipt of a named sign-in once its login ended, so the client that asked learns the result.

use std::sync::{Arc, Weak};

use super::{AccountSource, LocalLoginOutcome};
use crate::daemon::{Actor, AkortDaemon};
use crate::error::{Rejection, issue};
use crate::storage::{self, Tx};
use crate::v1;

/// The result kind of a sign-in that was accepted and still runs.
pub(crate) const LOGIN_SESSION_KIND: &str = "local_account_login";

/// The session a committed receipt asks to run; a refused or already settled one asks for none.
pub(crate) fn open_session(receipt: &v1::Receipt) -> Option<String> {
    let session = receipt.result.as_ref()?;
    (is_open(receipt) && session.kind == LOGIN_SESSION_KIND).then(|| session.id.clone())
}

fn is_open(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Accepted as i32)
}

/// What is left to tell the client about a login that ended.
pub(crate) enum LoginEnd {
    /// The transaction that added the account settled the receipt too.
    Settled,
    Refused(Rejection),
    Failed(Rejection),
}

impl LoginEnd {
    pub(crate) fn failed() -> Self {
        Self::Failed(issue(v1::IssueCode::ProviderFailure))
    }
}

#[derive(Clone)]
pub(crate) struct LoginReceipt {
    daemon: Weak<AkortDaemon>,
    actor: String,
    device: String,
    accepted: v1::Receipt,
}

impl LoginReceipt {
    /// `actor` is the one `accepted` is stored under.
    pub(crate) fn new(daemon: Weak<AkortDaemon>, actor: &Actor, accepted: &v1::Receipt) -> Self {
        Self {
            daemon,
            actor: actor.principal.clone(),
            device: actor.device.clone(),
            accepted: accepted.clone(),
        }
    }

    pub(super) fn daemon(&self) -> Option<Arc<AkortDaemon>> {
        self.daemon.upgrade()
    }

    /// Settles with the refusal inside the transaction that acts on it.
    pub(super) fn refuse_in_tx(&self, tx: &mut Tx, rejection: Rejection) -> Result<(), Rejection> {
        self.settle_in_tx(tx, self.ended(v1::ReceiptPhase::Rejected, rejection))
    }

    fn ended(&self, phase: v1::ReceiptPhase, rejection: Rejection) -> v1::Receipt {
        v1::Receipt {
            phase: Some(phase as i32),
            revision: rejection.issue().current_revision.unwrap_or_default(),
            result: None,
            issue: Some(rejection.into_issue()),
            ..self.accepted.clone()
        }
    }

    pub(super) fn complete_in_tx(&self, tx: &mut Tx, row: &AccountSource) -> Result<(), Rejection> {
        let settled = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: row.generation,
            result: Some(super::source_ref(row)),
            ..self.accepted.clone()
        };
        self.settle_in_tx(tx, settled)
    }

    /// Tells the client why the sign-in did not work; a daemon that is gone settles nothing.
    pub(crate) async fn settle(self, end: LoginEnd) {
        let (phase, rejection) = match end {
            LoginEnd::Settled => return,
            LoginEnd::Refused(rejection) => (v1::ReceiptPhase::Rejected, rejection),
            LoginEnd::Failed(rejection) => (v1::ReceiptPhase::Failed, rejection),
        };
        let request_id = self.accepted.client_request_id.clone();
        let Some(daemon) = self.daemon.upgrade() else {
            tracing::warn!(%request_id, "sign-in receipt not settled: the daemon is gone");
            return;
        };
        let settled = self.ended(phase, rejection);
        match daemon.host(move |tx| self.settle_in_tx(tx, settled)).await {
            Ok(Ok(())) => {}
            Ok(Err(rejection)) => {
                tracing::warn!(%request_id, issue = ?rejection.issue(), "sign-in receipt not settled");
            }
            Err(status) => tracing::warn!(%request_id, %status, "sign-in receipt not settled"),
        }
    }

    /// Settles once: a receipt that already left `Accepted` keeps its result.
    fn settle_in_tx(&self, tx: &mut Tx, settled: v1::Receipt) -> Result<(), Rejection> {
        let request_id = &self.accepted.client_request_id;
        let stored =
            storage::lookup_receipt(tx.sql(), &self.actor, &self.device, tx.env, request_id)
                .map_err(|error| super::rejection(error.into()))?;
        if stored.as_ref().is_some_and(is_open) {
            tx.settle_receipt(self.actor.clone(), self.device.clone(), settled);
        } else {
            tracing::warn!(%request_id, found = stored.is_some(), "sign-in receipt is not open; left as it is");
        }
        Ok(())
    }
}

/// The outcome of a login whose account was refused, and what its receipt says.
pub(super) fn refused(
    reason: impl Into<std::borrow::Cow<'static, str>>,
    end: LoginEnd,
) -> (LocalLoginOutcome, LoginEnd) {
    let reason = reason.into();
    (LocalLoginOutcome::Refused { reason }, end)
}
