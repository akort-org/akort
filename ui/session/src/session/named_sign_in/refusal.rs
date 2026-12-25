//! Why a sign-in did not start, in words.

use akort_client::{ClientError, StoreSnapshot};
use tokio::task::JoinError;

use crate::providers::descriptor;
use crate::session::{ReceiptOutcome, classify_receipt};
use crate::v1;

/// What the user has to change after a refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedAt {
    Name,
    SignIn,
    /// The host cannot open this provider's sign-in at all, so only another way can help.
    Machine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    pub(super) at: RefusedAt,
    pub(super) message: String,
    /// The receipt did not say why, so the provider's `login_blocker` says it better.
    pub(super) is_generic: bool,
}

/// The request id of a sign-in the host opened, or why it did not.
pub(super) fn answer_of(
    title: &str,
    name: &str,
    paste_code: bool,
    outcome: Result<Result<v1::Receipt, ClientError>, JoinError>,
) -> Result<String, Refusal> {
    match outcome {
        Ok(Ok(receipt)) => match refusal_of(title, name, paste_code, &receipt) {
            Some(refusal) => Err(refusal),
            None => Ok(receipt.client_request_id),
        },
        Ok(Err(error)) if error.is_transport() => {
            tracing::warn!(provider = title, %error, "no answer to a sign-in");
            Err(Refusal {
                at: RefusedAt::SignIn,
                message: "The host did not answer, so the sign-in may not have opened. Try again."
                    .to_owned(),
                is_generic: false,
            })
        }
        Ok(Err(error)) => Err(not_started(title, &error)),
        Err(error) => Err(not_started(title, &error)),
    }
}

/// Why the host did not start the sign-in, and the step where it can be fixed.
fn refusal_of(title: &str, name: &str, paste_code: bool, receipt: &v1::Receipt) -> Option<Refusal> {
    let detail = match classify_receipt("Sign-in did not start", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => return None,
        ReceiptOutcome::Rejected(detail) | ReceiptOutcome::Failed(detail) => detail,
    };
    let raw = receipt.issue.as_ref().and_then(|issue| issue.code);
    let code = raw.and_then(|raw| v1::IssueCode::try_from(raw).ok());
    let (at, message) = match code {
        Some(v1::IssueCode::InvalidArgument) => (
            RefusedAt::Name,
            "This machine does not accept that name. Choose another one.".to_owned(),
        ),
        Some(v1::IssueCode::RevisionConflict) => (
            RefusedAt::Name,
            format!(
                "{title} already has an account with this name, or had one that was removed. Choose another name."
            ),
        ),
        Some(v1::IssueCode::GateBlocked) if paste_code => (
            RefusedAt::SignIn,
            format!(
                "A sign-in for {name} is still running on this machine. It ends by itself within 10 minutes; then try again."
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
            format!("This machine cannot open {title}'s sign-in."),
        ),
        _ => (RefusedAt::SignIn, format!("{detail}.")),
    };
    let is_generic = matches!(
        code,
        None | Some(v1::IssueCode::Unsupported | v1::IssueCode::ProviderFailure)
    );
    tracing::warn!(
        provider = title,
        ?at,
        code = raw,
        "the host refused a sign-in"
    );
    Some(Refusal {
        at,
        message,
        is_generic,
    })
}

fn not_started(title: &str, error: &dyn std::fmt::Display) -> Refusal {
    tracing::warn!(provider = title, %error, "a sign-in did not start");
    Refusal {
        at: RefusedAt::SignIn,
        message: format!("Sign-in did not start: {error}."),
        is_generic: false,
    }
}

/// The host's own words for why the provider's sign-in cannot run there.
pub(super) fn login_blocker(snapshot: &StoreSnapshot, provider: &str) -> Option<String> {
    let blocker = descriptor(snapshot, provider)?.login_blocker.trim();
    (!blocker.is_empty()).then(|| blocker.to_owned())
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
        let of = |code| refusal_of("Codex", "Work", false, &receipt(code)).expect("refused");
        assert_eq!(of(None).message, "Sign-in did not start: rejected.");
        assert!(of(None).is_generic);
        let denied = of(Some(v1::IssueCode::PermissionDenied));
        assert_eq!(denied.at, RefusedAt::SignIn);
        assert!(denied.message.contains("permission denied"));
        assert!(!denied.is_generic);
        assert!(of(Some(v1::IssueCode::ProviderFailure)).is_generic);
        for code in [
            v1::IssueCode::IdempotencyConflict,
            v1::IssueCode::NotFound,
            v1::IssueCode::StaleTurn,
        ] {
            assert!(!of(Some(code)).is_generic, "{code:?}");
        }
    }
}
