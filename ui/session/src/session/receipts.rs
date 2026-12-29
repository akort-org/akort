//! Runs RPCs off the GPUI thread and folds their receipts back into the session.

use std::time::Duration;

use akort_client::{ClientError, Rpc};
use gpui::{Context, FutureExt as _};
use tokio::task::JoinError;

use super::{DesktopSession, ReceiptOutcome, classify_receipt};
use crate::v1;

/// Longest one background read may take; a large T3 Code import is legitimately slow.
const BACKGROUND_RPC_TIMEOUT: Duration = Duration::from_secs(120);

/// One background RPC: its action label, what it reads, and how long it may take.
pub(super) struct BackgroundCall {
    pub(super) label: &'static str,
    pub(super) subject: String,
    pub(super) timeout: Duration,
}

impl BackgroundCall {
    pub(super) fn new(label: &'static str, subject: impl Into<String>) -> Self {
        Self {
            label,
            subject: subject.into(),
            timeout: BACKGROUND_RPC_TIMEOUT,
        }
    }
}

fn rpc_result<T>(
    label: &str,
    joined: Result<Result<T, ClientError>, JoinError>,
) -> Result<T, String> {
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(format!("{label}: {error}")),
        Err(join) => Err(format!("{label}: {join}")),
    }
}

impl DesktopSession {
    // ---- mutations -------------------------------------------------------

    /// Runs `rpc` on the tokio runtime and folds the outcome back on the GPUI thread.
    pub(super) fn run<T: Send + 'static>(
        &mut self,
        label: &'static str,
        rpc: Rpc<T>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(value)) => {
                        session.last_error = None;
                        on_ok(session, value, cx);
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, action = label, "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(format!("{label}: {error}"));
                    }
                    Err(join) => {
                        session.status_notice = None;
                        session.last_error = Some(format!("{label}: {join}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Runs a read without touching `last_error` or `status_notice`; the deadline ends it, and `on_settled` runs once with the store's rows already in `snapshot`.
    pub(super) fn run_background<T: Send + 'static, U: 'static>(
        &mut self,
        call: BackgroundCall,
        rpc: Rpc<T>,
        cx: &mut Context<Self>,
        accept: impl FnOnce(T) -> Result<U, String> + 'static,
        on_settled: impl FnOnce(&mut Self, Result<U, String>, &mut Context<Self>) + 'static,
    ) {
        let BackgroundCall {
            label,
            subject,
            timeout,
        } = call;
        let mut handle = self.rt.spawn(rpc);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = match (&mut handle).with_timeout(timeout, &executor).await {
                Ok(joined) => rpc_result(label, joined).and_then(accept),
                Err(_) => {
                    handle.abort();
                    // Waits for the abort, so the read cannot store rows after its caller went on.
                    match handle.await {
                        Err(join) if join.is_cancelled() => {
                            Err(format!("{label}: timed out after {timeout:?}"))
                        }
                        joined => rpc_result(label, joined).and_then(accept),
                    }
                }
            };
            if let Err(error) = &result {
                tracing::warn!(%error, action = label, %subject, "background read failed");
            }
            this.update(cx, |session, cx| {
                session.receive_store_snapshot(session.store.snapshot(), cx);
                on_settled(session, result, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Like `run_background` for a command: the deadline settles the caller but never drops `rpc`, and `on_ended` runs once when it ends, with what `judge` made of its answer.
    pub(super) fn run_background_command<T: Send + 'static, E: 'static, U: 'static>(
        &mut self,
        call: BackgroundCall,
        rpc: Rpc<T>,
        cx: &mut Context<Self>,
        (judge, accept): (
            impl FnOnce(Option<&T>) -> E + 'static,
            impl FnOnce(T) -> Result<U, String> + 'static,
        ),
        on_ended: impl FnOnce(&mut Self, E, &mut Context<Self>) + 'static,
        on_settled: impl FnOnce(&mut Self, Result<U, String>, &mut Context<Self>) + 'static,
    ) {
        let BackgroundCall {
            label,
            subject,
            timeout,
        } = call;
        let mut handle = self.rt.spawn(rpc);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let in_time = (&mut handle).with_timeout(timeout, &executor).await.ok();
            let (joined, on_settled) = match in_time {
                Some(joined) => (joined, Some(on_settled)),
                None => {
                    let error = format!("{label}: timed out after {timeout:?}");
                    tracing::warn!(%error, action = label, %subject, "background command is still running");
                    this.update(cx, |session, cx| {
                        session.receive_store_snapshot(session.store.snapshot(), cx);
                        on_settled(session, Err(error), cx);
                        cx.notify();
                    })
                    .ok();
                    (handle.await, None)
                }
            };
            let answer = rpc_result(label, joined);
            let end = judge(answer.as_ref().ok());
            let result = answer.and_then(accept);
            let is_late = on_settled.is_none();
            match &result {
                Err(error) => {
                    tracing::warn!(%error, action = label, %subject, is_late, "background command failed");
                }
                Ok(_) if is_late => {
                    tracing::info!(action = label, %subject, "background command finished after its deadline");
                }
                Ok(_) => {}
            }
            this.update(cx, |session, cx| {
                session.receive_store_snapshot(session.store.snapshot(), cx);
                on_ended(session, end, cx);
                if let Some(on_settled) = on_settled {
                    on_settled(session, result, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Runs a receipt-returning mutation, invoking `on_done` with `Ok(receipt)` on acceptance or `Err(message)` on rejection/failure.
    pub(super) fn run_receipt_with_result(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<v1::Receipt, String>, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                let result = match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            Ok(receipt)
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = label, "receipt rejected");
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            Err(message)
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("{label}: {error}");
                        tracing::warn!(%error, action = label, "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        Err(message)
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        Err(message)
                    }
                };
                on_done(session, result, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Runs a receipt-returning mutation, invoking `on_ok` only on Accepted or Completed receipts.
    pub(super) fn run_receipt(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, v1::Receipt, &mut Context<Self>) + 'static,
    ) {
        self.run_receipt_with_result(label, rpc, cx, move |session, result, cx| {
            if let Ok(receipt) = result {
                on_ok(session, receipt, cx);
            }
        });
    }

    pub(super) fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.status_notice = None;
        self.last_error = Some(message.into());
        cx.notify();
    }

    pub(super) fn run_receipt_with_toast(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        success_toast: Option<&'static str>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, v1::Receipt, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            on_ok(session, receipt, cx);
                            if let Some(title) = success_toast {
                                session.push_info_toast(title, None, cx);
                            }
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = label, "receipt rejected");
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            session.push_error_toast(message, None, cx);
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("{label}: {error}");
                        tracing::warn!(%error, action = label, "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
