//! What the capture harness shows on Step 01. Everything is made up and only the demo host gets it.

use akort_proto::account_name::named_account;
use gpui::Context;

use crate::session::{
    AccountCopy, AccountCopyFailure, AccountCopyState, AccountsBatch, DesktopSession,
    NamedSignInPhase, OnboardingCapture,
};

use super::add_form::AddForm;
use super::detect::{DetectedLogin, Detection};
use super::model::{AccountName, FoundLogin};
use super::provider::Provider;
use super::rename;
use super::state::{StepPage, step};

const NEW_NAME: &str = "Client work";

/// Provider, name, folder and tick of each row.
const MANY: [(Provider, &str, &str, bool); 10] = [
    (Provider::Claude, "Personal", ".claude", true),
    (Provider::Claude, "Client work", ".claude-work", true),
    (Provider::Claude, "Side project", ".claude-side", true),
    (Provider::Claude, "Research", ".claude-research", true),
    (Provider::Claude, "Open source", ".claude-oss", true),
    (Provider::Codex, "Personal", ".codex", true),
    (Provider::Codex, "Old laptop", ".codex-old", false),
    (Provider::Codex, "Client work", ".codex-work", true),
    (Provider::Codex, "Side project", ".codex-side", true),
    (Provider::Codex, "Weekend", ".codex-weekend", true),
];
const RENAMED: usize = 1;

fn login(provider: Provider, folder: &str) -> DetectedLogin {
    DetectedLogin {
        provider,
        folder: format!("/home/me/{folder}"),
        identities: Vec::new(),
    }
}

/// Copies and sign-ins, which the session keeps.
pub(crate) fn seed(session: &mut DesktopSession, capture: OnboardingCapture) {
    let added = |provider: Provider| AccountCopyState::Added {
        account_id: format!("{}-personal", provider.key()),
    };
    let codex = match capture {
        OnboardingCapture::Copying => Some(AccountCopyState::Copying),
        OnboardingCapture::Failed => Some(AccountCopyState::Failed(AccountCopyFailure::NoLogin)),
        OnboardingCapture::Returning => Some(added(Provider::Codex)),
        _ => None,
    };
    if let Some(codex) = codex {
        let copy = |provider: Provider, state| AccountCopy {
            row_id: FoundLogin::new(login(provider, "")).row_id,
            state,
        };
        session.onboarding_accounts_batch = AccountsBatch {
            running: capture == OnboardingCapture::Copying,
            copies: vec![
                copy(Provider::Claude, added(Provider::Claude)),
                copy(Provider::Codex, codex),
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
    let provider = Provider::Codex.key();
    match named_account(provider, NEW_NAME) {
        Ok(account) => session.capture_named_sign_in(provider, account, phase),
        Err(error) => tracing::warn!(%error, "the capture has no sign-in to show"),
    }
}

/// The logins and the page, which the step keeps.
pub(super) fn fill(capture: OnboardingCapture, cx: &mut Context<DesktopSession>) {
    let step = step(cx);
    step.found = match capture {
        OnboardingCapture::Checking | OnboardingCapture::None => Vec::new(),
        OnboardingCapture::Many => {
            step.not_copyable = Detection::demo().not_copyable;
            many()
        }
        _ => {
            let logins = Detection::demo().logins;
            logins.into_iter().map(FoundLogin::new).collect()
        }
    };
    if capture == OnboardingCapture::Add {
        step.page = StepPage::AddAccount;
        step.form = AddForm {
            provider: Provider::Codex,
            name: NEW_NAME.to_owned(),
            replaces: None,
        };
        super::actions::focus_form_name(cx);
    }
    if capture == OnboardingCapture::Many {
        rename::open(&many_id(RENAMED), false, cx);
    }
}

fn many_id(at: usize) -> String {
    format!("found-many-{at}")
}

fn many() -> Vec<FoundLogin> {
    let rows = MANY.iter().enumerate();
    rows.map(|(at, &(provider, name, folder, ticked))| FoundLogin {
        row_id: many_id(at),
        name: AccountName::new(provider, name),
        ticked,
        keeps_name: true,
        ..FoundLogin::new(login(provider, folder))
    })
    .collect()
}
