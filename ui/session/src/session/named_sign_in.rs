//! The sign-ins this session started for new named accounts, and how each one stands.

use akort_client::{NamedLoginOutcome, StoreSnapshot, named_login_outcome};
use akort_proto::account_name::{NamedAccount, named_account};
use gpui::Context;

use super::{DesktopSession, ReceiptOutcome, classify_receipt};
use crate::providers::provider_title;
use crate::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedSignInPhase {
    Starting,
    Open,
    Added,
    /// `label` is the existing account's label, or its id when it has none.
    AlreadyConnected {
        label: String,
    },
    /// The host did not start it.
    Refused {
        at: RefusedAt,
        message: String,
    },
    /// It opened but did not finish.
    Failed {
        message: String,
    },
}

/// What the user has to change after a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedAt {
    Name,
    SignIn,
    /// The host cannot open this provider's sign-in at all, so only another way can help.
    Machine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal {
    at: RefusedAt,
    message: String,
}

#[derive(Debug, Clone)]
enum Attempt {
    Starting,
    Open {
        request_id: String,
    },
    Refused(Refusal),
    /// What a capture shows; no host was asked.
    Shown(NamedSignInPhase),
}

#[derive(Debug, Clone)]
pub struct NamedSignIn {
    pub provider: &'static str,
    pub account: NamedAccount,
    attempt_id: u64,
    attempt: Attempt,
    /// Request of an attempt before this one that may still be running on the host.
    earlier: Option<String>,
}

impl NamedSignIn {
    pub fn is_for(&self, provider: &str, account_id: &str) -> bool {
        self.provider == provider && self.account.account_id == account_id
    }

    /// A sign-in window opened before this attempt may still be waiting for the user.
    #[doc(hidden)]
    pub fn has_earlier_window(&self) -> bool {
        self.earlier.is_some()
    }

    fn outcome(&self, snapshot: &StoreSnapshot, request_id: &str) -> NamedLoginOutcome {
        match named_login_outcome(snapshot, request_id) {
            NamedLoginOutcome::Open if snapshot.accounts.contains_key(&self.account.account_id) => {
                NamedLoginOutcome::Added {
                    account_id: self.account.account_id.clone(),
                }
            }
            outcome => outcome,
        }
    }

    fn still_running(&self, snapshot: &StoreSnapshot) -> Option<String> {
        let request_id = match &self.attempt {
            Attempt::Open { request_id } => Some(request_id),
            Attempt::Starting | Attempt::Refused(_) => self.earlier.as_ref(),
            Attempt::Shown(_) => None,
        }?;
        (self.outcome(snapshot, request_id) == NamedLoginOutcome::Open).then(|| request_id.clone())
    }

    fn phase(&self, snapshot: &StoreSnapshot) -> NamedSignInPhase {
        let earlier = || Some(self.outcome(snapshot, self.earlier.as_deref()?));
        match &self.attempt {
            Attempt::Open { request_id } => {
                self.phase_of(snapshot, self.outcome(snapshot, request_id))
            }
            Attempt::Starting => match earlier() {
                Some(NamedLoginOutcome::Added { .. }) => NamedSignInPhase::Added,
                _ => NamedSignInPhase::Starting,
            },
            Attempt::Refused(refusal) => match earlier() {
                None | Some(NamedLoginOutcome::Open) => NamedSignInPhase::Refused {
                    at: refusal.at,
                    message: refusal.message.clone(),
                },
                Some(ended) => self.phase_of(snapshot, ended),
            },
            Attempt::Shown(phase) => phase.clone(),
        }
    }

    fn phase_of(&self, snapshot: &StoreSnapshot, outcome: NamedLoginOutcome) -> NamedSignInPhase {
        match outcome {
            NamedLoginOutcome::Open => NamedSignInPhase::Open,
            NamedLoginOutcome::Added { .. } => NamedSignInPhase::Added,
            NamedLoginOutcome::AlreadyConnected { account_id } => {
                NamedSignInPhase::AlreadyConnected {
                    label: account_label(snapshot, account_id),
                }
            }
            NamedLoginOutcome::Failed => NamedSignInPhase::Failed {
                message: format!(
                    "The sign-in to {} did not finish, so no account was added.",
                    title(self.provider)
                ),
            },
        }
    }
}

fn title(provider: &'static str) -> &'static str {
    provider_title(provider).unwrap_or(provider)
}

fn account_label(snapshot: &StoreSnapshot, account_id: String) -> String {
    let source = snapshot.account_sources.get(&account_id);
    let account = snapshot.accounts.get(&account_id);
    let labels = [
        source.map(|source| &source.label),
        account.map(|account| &account.label),
    ];
    let label = labels
        .into_iter()
        .flatten()
        .find(|label| !label.trim().is_empty());
    label.cloned().unwrap_or(account_id)
}

/// Why the host did not start the sign-in, in words, and the step where it can be fixed.
fn refusal_of(provider: &str, name: &str, receipt: &v1::Receipt) -> Option<Refusal> {
    let detail = match classify_receipt("Sign-in did not start", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => return None,
        ReceiptOutcome::Rejected(detail) | ReceiptOutcome::Failed(detail) => detail,
    };
    let code = receipt.issue.as_ref().and_then(|issue| issue.code);
    let (at, message) = match code.and_then(|raw| v1::IssueCode::try_from(raw).ok()) {
        Some(v1::IssueCode::InvalidArgument) => (
            RefusedAt::Name,
            "This machine does not accept that name. Choose another one.".to_owned(),
        ),
        Some(v1::IssueCode::RevisionConflict) => (
            RefusedAt::Name,
            format!(
                "{provider} already has an account with this name, or had one that was removed. Choose another name."
            ),
        ),
        Some(v1::IssueCode::GateBlocked) => (
            RefusedAt::SignIn,
            format!(
                "A sign-in for {name} is still open. Finish it in its window, or try again after closing it."
            ),
        ),
        Some(v1::IssueCode::Unsupported) => (
            RefusedAt::Machine,
            format!("This machine cannot open {provider}'s sign-in."),
        ),
        _ => (RefusedAt::SignIn, format!("{detail}.")),
    };
    tracing::warn!(provider, ?at, code, "the host refused a sign-in");
    Some(Refusal { at, message })
}

fn not_started(provider: &str, error: &dyn std::fmt::Display) -> Refusal {
    tracing::warn!(provider, %error, "a sign-in did not start");
    Refusal {
        at: RefusedAt::SignIn,
        message: format!("Sign-in did not start: {error}."),
    }
}

impl DesktopSession {
    /// Asks the host to open `provider`'s own sign-in for a new account called `name`.
    pub fn start_named_sign_in(
        &mut self,
        provider: &'static str,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        let account = match named_account(provider, name) {
            Ok(account) => account,
            Err(reason) => {
                tracing::warn!(provider, reason, "no sign-in can start for this name");
                self.fail(reason, cx);
                return;
            }
        };
        let rpc = self
            .store
            .launch_named_account_login(provider, &account.label);
        let attempt_id = self.put_named_sign_in(provider, account.clone(), Attempt::Starting);
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let answer = match handle.await {
                Ok(Ok(receipt)) => match refusal_of(title(provider), &account.label, &receipt) {
                    Some(refusal) => Err(refusal),
                    None => Ok(receipt.client_request_id),
                },
                Ok(Err(error)) if error.is_transport() => {
                    tracing::warn!(provider, %error, "no answer to a sign-in");
                    Err(Refusal {
                        at: RefusedAt::SignIn,
                        message: "The host did not answer, so the sign-in may not have opened. Try again."
                            .to_owned(),
                    })
                }
                Ok(Err(error)) => Err(not_started(provider, &error)),
                Err(error) => Err(not_started(provider, &error)),
            };
            this.update(cx, |session, cx| {
                session.named_sign_in_answered(provider, &account.account_id, attempt_id, answer, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// In start order, one per provider and account id; one started again keeps its place.
    pub fn named_sign_ins(&self) -> &[NamedSignIn] {
        &self.named_sign_ins
    }

    pub fn named_sign_in_phase(&self, sign_in: &NamedSignIn) -> NamedSignInPhase {
        sign_in.phase(&self.snapshot)
    }

    /// Forgets the sign-in here; one already open on the host goes on and can still add its account.
    pub fn dismiss_named_sign_in(
        &mut self,
        provider: &str,
        account_id: &str,
        cx: &mut Context<Self>,
    ) {
        let before = self.named_sign_ins.len();
        self.named_sign_ins
            .retain(|sign_in| !sign_in.is_for(provider, account_id));
        if self.named_sign_ins.len() != before {
            cx.notify();
        }
    }

    /// Shows a capture a sign-in that stands at `phase`; the host is not asked for one.
    pub(crate) fn capture_named_sign_in(
        &mut self,
        provider: &'static str,
        account: NamedAccount,
        phase: NamedSignInPhase,
    ) {
        self.put_named_sign_in(provider, account, Attempt::Shown(phase));
    }

    pub(super) fn drop_captured_sign_ins(&mut self) {
        self.named_sign_ins
            .retain(|sign_in| !matches!(sign_in.attempt, Attempt::Shown(_)));
    }

    fn put_named_sign_in(
        &mut self,
        provider: &'static str,
        account: NamedAccount,
        attempt: Attempt,
    ) -> u64 {
        self.named_sign_in_seq += 1;
        let attempt_id = self.named_sign_in_seq;
        let place = self
            .named_sign_ins
            .iter()
            .position(|sign_in| sign_in.is_for(provider, &account.account_id));
        let earlier = place.and_then(|at| self.named_sign_ins[at].still_running(&self.snapshot));
        let sign_in = NamedSignIn {
            provider,
            account,
            attempt_id,
            attempt,
            earlier,
        };
        match place {
            Some(at) => self.named_sign_ins[at] = sign_in,
            None => self.named_sign_ins.push(sign_in),
        }
        attempt_id
    }

    /// `answer` is the request id of a sign-in the host opened.
    fn named_sign_in_answered(
        &mut self,
        provider: &'static str,
        account_id: &str,
        attempt_id: u64,
        answer: Result<String, Refusal>,
        cx: &mut Context<Self>,
    ) {
        if let Ok(request_id) = &answer {
            self.follow_named_sign_in(provider, account_id.to_owned(), request_id.clone(), cx);
        }
        let sign_in = self
            .named_sign_ins
            .iter_mut()
            .find(|sign_in| sign_in.is_for(provider, account_id));
        let Some(sign_in) = sign_in else {
            return;
        };
        match answer {
            Ok(request_id) if sign_in.attempt_id == attempt_id => {
                sign_in.attempt = Attempt::Open { request_id };
                sign_in.earlier = None;
            }
            Err(refusal) if sign_in.attempt_id == attempt_id => {
                sign_in.attempt = Attempt::Refused(refusal);
            }
            // The host runs one sign-in per account, so an open newer attempt means this one is over.
            Ok(request_id) if !matches!(sign_in.attempt, Attempt::Open { .. }) => {
                sign_in.earlier = Some(request_id);
            }
            Ok(_) | Err(_) => {}
        }
        cx.notify();
    }

    /// The account's sign-in source is not streamed, so it is read once the account is there.
    fn follow_named_sign_in(
        &self,
        provider: &'static str,
        account_id: String,
        request_id: String,
        cx: &mut Context<Self>,
    ) {
        let (id, request) = (account_id.clone(), request_id.clone());
        let ended = self.store.wait_for(move |snapshot| {
            snapshot.accounts.contains_key(&id)
                || named_login_outcome(snapshot, &request) != NamedLoginOutcome::Open
        });
        let handle = self.rt.spawn(ended);
        cx.spawn(async move |this, cx| match handle.await {
            Ok(Ok(snapshot)) => {
                let outcome = named_login_outcome(&snapshot, &request_id);
                let added = matches!(outcome, NamedLoginOutcome::Added { .. });
                if added || snapshot.accounts.contains_key(&account_id) {
                    this.update(cx, |session, cx| session.refresh_account_sources(cx))
                        .ok();
                } else {
                    let duplicate = matches!(outcome, NamedLoginOutcome::AlreadyConnected { .. });
                    tracing::warn!(provider, duplicate, "a sign-in ended without a new account");
                }
            }
            Ok(Err(error)) => tracing::debug!(%error, "stopped waiting for a sign-in to end"),
            Err(error) => tracing::warn!(%error, "waiting for a sign-in to end failed"),
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(code: Option<v1::IssueCode>) -> v1::Receipt {
        v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: code.map(|code| v1::Issue {
                code: Some(code as i32),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn an_unforeseen_refusal_still_says_something() {
        let of = |code| refusal_of("Codex", "Work", &receipt(code)).expect("refused");
        assert_eq!(of(None).message, "Sign-in did not start: rejected.");
        let denied = of(Some(v1::IssueCode::PermissionDenied));
        assert_eq!(denied.at, RefusedAt::SignIn);
        assert!(denied.message.contains("permission denied"));
    }
}
