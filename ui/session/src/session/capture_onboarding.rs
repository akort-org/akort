//! The states of Step 01 the capture harness can show. A real host is never touched and no folder is read.

use std::sync::Arc;

use akort_accounts::account_name::named_account;
use akort_client::shadow::atlas::{HARNESS_ANTIGRAVITY, HARNESS_CLAUDE, HARNESS_CODEX};

use super::{
    AccountCopy, AccountCopyFailure, AccountCopyState, AccountsBatch, DesktopSession,
    NamedSignInPhase,
};
use crate::providers::descriptor;

/// The name of the account a board adds.
#[doc(hidden)]
pub const CAPTURED_NAME: &str = "Client work";

/// The name of the account whose sign-in waits for a pasted code on a board.
pub(super) const PASTE_CODE_NAME: &str = "Work";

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
    /// Like `Add`, on a machine that cannot use Antigravity.
    AddHeld,
    SigningIn,
    PasteCode,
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
            "add-held" => Self::AddHeld,
            "signing-in" => Self::SigningIn,
            "paste-code" => Self::PasteCode,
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
        self.seed_onboarding_capture(stem, capture);
    }

    /// Copies and sign-ins, which the session keeps; the step fills in the rest itself.
    fn seed_onboarding_capture(&mut self, stem: &str, capture: OnboardingCapture) {
        let added = |provider: &str| AccountCopyState::Added {
            account_id: format!("{provider}-personal"),
        };
        let codex = match capture {
            OnboardingCapture::Copying => Some(AccountCopyState::Copying),
            OnboardingCapture::Failed => {
                Some(AccountCopyState::Failed(AccountCopyFailure::NoLogin))
            }
            OnboardingCapture::Returning => Some(added(&self.demo_provider(HARNESS_CODEX))),
            _ => None,
        };
        if let Some(codex) = codex {
            let codex_key = self.demo_provider(HARNESS_CODEX);
            let claude_key = self.demo_provider(HARNESS_CLAUDE);
            let copy = |provider: &str, state| AccountCopy {
                row_id: found_row_id(provider),
                state,
            };
            self.onboarding_accounts_batch = AccountsBatch {
                running: capture == OnboardingCapture::Copying,
                copies: vec![
                    copy(&claude_key, added(&claude_key)),
                    copy(&codex_key, codex),
                ],
            };
        }
        let (provider, name, phase) = match capture {
            OnboardingCapture::SigningIn => (HARNESS_CODEX, CAPTURED_NAME, NamedSignInPhase::Open),
            OnboardingCapture::AddHeld => {
                self.capture_held_provider(stem);
                return;
            }
            OnboardingCapture::PasteCode => {
                let provider = self.demo_provider(HARNESS_ANTIGRAVITY);
                self.capture_waiting_sign_in(stem, provider, PASTE_CODE_NAME);
                return;
            }
            OnboardingCapture::Duplicate => {
                let label = "Personal".to_owned();
                let phase = NamedSignInPhase::AlreadyConnected { label };
                (HARNESS_CODEX, CAPTURED_NAME, phase)
            }
            _ => return,
        };
        let provider = self.demo_provider(provider);
        match named_account(&provider, name) {
            Ok(account) => self.capture_named_sign_in(provider, account, phase),
            Err(error) => tracing::warn!(%error, "the capture has no sign-in to show"),
        }
    }

    /// A demo row's provider, by the key the host lists it under.
    pub(super) fn demo_provider(&self, key: &str) -> Arc<str> {
        let Some(provider) = descriptor(&self.snapshot, key) else {
            tracing::warn!(
                key,
                "the host does not list this board's provider; its demo key is used"
            );
            return key.into();
        };
        provider.provider_key.as_str().into()
    }
}
