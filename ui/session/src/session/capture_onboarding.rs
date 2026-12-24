//! The states of Step 01 the capture harness can show. A real host is never touched and no folder is read.

use akort_client::shadow::atlas::{HARNESS_CLAUDE, HARNESS_CODEX};
use akort_proto::account_name::named_account;

use super::{
    AccountCopy, AccountCopyFailure, AccountCopyState, AccountsBatch, DesktopSession,
    NamedSignInPhase,
};

/// The name of the account a board adds.
#[doc(hidden)]
pub const CAPTURED_NAME: &str = "Client work";

/// The row of Step 01 for the login found on this machine for a provider.
#[doc(hidden)]
pub fn found_row_id(provider_key: &str) -> String {
    format!("found-{provider_key}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum OnboardingCapture {
    Checking,
    Copying,
    Failed,
    None,
    Add,
    SigningIn,
    Returning,
    Many,
    Duplicate,
}

impl OnboardingCapture {
    fn from_stem(stem: &str) -> Option<Self> {
        Some(match stem.strip_prefix("w2-onboarding-connect-")? {
            "checking" => Self::Checking,
            "copying" => Self::Copying,
            "failed" => Self::Failed,
            "none" => Self::None,
            "add" => Self::Add,
            "signing-in" => Self::SigningIn,
            "returning" => Self::Returning,
            "many" => Self::Many,
            "duplicate" => Self::Duplicate,
            _ => return None,
        })
    }
}

impl DesktopSession {
    #[doc(hidden)]
    pub fn onboarding_capture(&self) -> Option<OnboardingCapture> {
        self.onboarding_capture
    }

    /// Shows the state of Step 01 that `stem` names, and forgets the one shown before.
    pub(super) fn capture_onboarding(&mut self, stem: &str) {
        if self.onboarding_capture.take().is_some() {
            self.onboarding_accounts_batch = AccountsBatch::default();
            self.drop_captured_sign_ins();
        }
        let Some(capture) = OnboardingCapture::from_stem(stem) else {
            return;
        };
        if !self.is_shadow() {
            tracing::warn!(
                stem,
                "this board is only filled in on the simulated host; the page opens as it is"
            );
            return;
        }
        self.onboarding_capture = Some(capture);
        self.seed_onboarding_capture(capture);
    }

    /// Copies and sign-ins, which the session keeps; the step fills in the rest itself.
    fn seed_onboarding_capture(&mut self, capture: OnboardingCapture) {
        let added = |provider: &str| AccountCopyState::Added {
            account_id: format!("{provider}-personal"),
        };
        let codex = match capture {
            OnboardingCapture::Copying => Some(AccountCopyState::Copying),
            OnboardingCapture::Failed => {
                Some(AccountCopyState::Failed(AccountCopyFailure::NoLogin))
            }
            OnboardingCapture::Returning => Some(added(HARNESS_CODEX)),
            _ => None,
        };
        if let Some(codex) = codex {
            let copy = |provider: &str, state| AccountCopy {
                row_id: found_row_id(provider),
                state,
            };
            self.onboarding_accounts_batch = AccountsBatch {
                running: capture == OnboardingCapture::Copying,
                copies: vec![
                    copy(HARNESS_CLAUDE, added(HARNESS_CLAUDE)),
                    copy(HARNESS_CODEX, codex),
                ],
            };
        }
        let phase = match capture {
            OnboardingCapture::SigningIn => NamedSignInPhase::Open,
            OnboardingCapture::Duplicate => NamedSignInPhase::AlreadyConnected {
                label: "Personal".to_owned(),
            },
            _ => return,
        };
        match named_account(HARNESS_CODEX, CAPTURED_NAME) {
            Ok(account) => self.capture_named_sign_in(HARNESS_CODEX, account, phase),
            Err(error) => tracing::warn!(%error, "the capture has no sign-in to show"),
        }
    }
}
