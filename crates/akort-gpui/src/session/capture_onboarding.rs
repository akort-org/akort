//! The states of Step 01 the capture harness can show. A real host is never touched and no folder is read.

use super::{AccountsBatch, DesktopSession};
use crate::views::onboarding;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnboardingCapture {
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
    pub(crate) fn onboarding_capture(&self) -> Option<OnboardingCapture> {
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
        onboarding::seed_capture(self, capture);
    }
}
