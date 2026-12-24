//! What the capture harness shows on Step 01. Everything is made up and only the demo host gets it.

use gpui::Context;

use akort_ui_session::session::{CAPTURED_NAME, DesktopSession, OnboardingCapture};

use super::add_form::AddForm;
use super::detect::{DetectedLogin, Detection};
use super::model::{AccountName, FoundLogin};
use super::provider::Provider;
use super::rename;
use super::state::{StepPage, step};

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
            name: CAPTURED_NAME.to_owned(),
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
