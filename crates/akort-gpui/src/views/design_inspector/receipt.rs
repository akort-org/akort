//! The one receipt path of the inspector: every send learns whether the backend accepted it.

use std::time::Duration;

use akort_client::Rpc;

use super::*;
use crate::session::{ReceiptOutcome, classify_receipt};

const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs `rpc` and hands `on_done` the backend's answer, or an error when none arrives in time.
pub(super) fn await_receipt(
    session: &DesktopSession,
    action: &'static str,
    rpc: Rpc<v1::Receipt>,
    cx: &mut Context<DesktopSession>,
    on_done: impl FnOnce(&mut DesktopSession, Result<(), String>, &mut Context<DesktopSession>)
    + 'static,
) {
    let handle = session
        .rt
        .spawn(async move { tokio::time::timeout(ANSWER_TIMEOUT, rpc).await });
    cx.spawn(async move |this, cx| {
        let result = match handle.await {
            Ok(Ok(Ok(receipt))) => match classify_receipt(action, &receipt) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => Ok(()),
                ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(message),
            },
            Ok(Ok(Err(error))) => Err(format!("{action}: {error}")),
            Ok(Err(_)) => Err(format!(
                "{action}: no answer within {}s; check before sending again",
                ANSWER_TIMEOUT.as_secs()
            )),
            Err(join) => Err(format!("{action}: {join}")),
        };
        if let Err(reason) = &result {
            tracing::warn!(%reason, action, "design inspector send failed");
        }
        this.update(cx, |session, cx| {
            on_done(session, result, cx);
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}
