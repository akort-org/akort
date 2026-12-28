//! What the capture harness shows on Step 01. Everything is made up and only the demo host gets it.

use akort_client::shadow::atlas::{HARNESS_CLAUDE as CLAUDE, HARNESS_CODEX as CODEX};
use akort_client::v1;
use gpui::Context;

use akort_ui_session::session::{CAPTURED_NAME, DesktopSession, OnboardingCapture, found_row_id};

use super::add_form::AddForm;
use super::found::{AccountName, DetectedLogin, FoundLogin};
use super::provider::ProviderView;
use super::rename;
use super::state::{StepPage, step};

/// Provider, name, folder and tick of each row.
const MANY: [(&str, &str, &str, bool); 10] = [
    (CLAUDE, "Personal", ".claude", true),
    (CLAUDE, "Client work", ".claude-work", true),
    (CLAUDE, "Side project", ".claude-side", true),
    (CLAUDE, "Research", ".claude-research", true),
    (CLAUDE, "Open source", ".claude-oss", true),
    (CODEX, "Personal", ".codex", true),
    (CODEX, "Old laptop", ".codex-old", false),
    (CODEX, "Client work", ".codex-work", true),
    (CODEX, "Side project", ".codex-side", true),
    (CODEX, "Weekend", ".codex-weekend", true),
];
const RENAMED: usize = 1;

fn login(session: &DesktopSession, provider: &str, folder: &str) -> DetectedLogin {
    DetectedLogin {
        provider: ProviderView::of(&session.snapshot, provider).key.clone(),
        folder: format!("/home/me/{folder}"),
        identities: Vec::new(),
    }
}

/// The logins and the page, which the step keeps.
pub(super) fn fill(
    capture: OnboardingCapture,
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    let step = step(cx);
    step.found = match capture {
        OnboardingCapture::Checking | OnboardingCapture::None => Vec::new(),
        OnboardingCapture::Many => {
            step.issues = vec![v1::LocalLoginIssue {
                provider_key: "antigravity".to_owned(),
                source_path: "/home/me/.gemini/antigravity-acp".to_owned(),
                reason: "this computer cannot keep it apart from the login in its keyring"
                    .to_owned(),
                uncopyable: true,
            }];
            many(session)
        }
        _ => {
            let demo = [(CLAUDE, ".claude"), (CODEX, ".codex")];
            let logins = demo.map(|(provider, folder)| login(session, provider, folder));
            let rows = logins.into_iter();
            rows.map(|login| FoundLogin::new(found_row_id(&login.provider), login))
                .collect()
        }
    };
    if matches!(capture, OnboardingCapture::Add | OnboardingCapture::AddHeld) {
        step.page = StepPage::AddAccount;
        step.form = AddForm {
            provider: Some(login(session, CODEX, "").provider),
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

fn many(session: &DesktopSession) -> Vec<FoundLogin> {
    let rows = MANY.iter().enumerate();
    rows.map(|(at, &(provider, name, folder, ticked))| {
        let login = login(session, provider, folder);
        FoundLogin {
            name: AccountName::new(&login.provider, name),
            ticked,
            keeps_name: true,
            ..FoundLogin::new(many_id(at), login)
        }
    })
    .collect()
}
