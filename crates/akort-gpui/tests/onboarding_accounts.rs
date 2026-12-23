//! Step 01 on screen: what it finds, copies and signs in, and where its button is at every window size.

use std::path::{Path, PathBuf};

use akort_client::v1::IssueCode;
use akort_gpui::session::OnboardingStep as Step;
use gpui::{TestAppContext, px};
use tokio::sync::oneshot;

#[path = "onboarding_accounts/host.rs"]
mod host;

use host::{Answer, Setup};

const UUID: &str = "0f7d6a52-93d1-4c7b-8e55-1b2c3d4e5f60";
const CLAUDE: &str = "found-claude";
const CODEX: &str = "found-codex";

/// A home folder with only what a test puts in it.
struct Home(PathBuf);

impl Home {
    fn empty() -> Self {
        let name = format!("akort-setup-{}", uuid::Uuid::now_v7());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn with_two_logins() -> Self {
        let home = Self::empty();
        home.sign_in_claude();
        home.put(
            ".codex/auth.json",
            r#"{"tokens":{"id_token":"i","access_token":"a","refresh_token":"r"}}"#,
        );
        home
    }

    fn sign_in_claude(&self) {
        let login = format!(r#"{{"claudeAiOauth":{{"refreshToken":"r","accountUuid":"{UUID}"}}}}"#);
        self.put(".claude/.credentials.json", &login);
    }

    fn put(&self, file: &str, body: &str) {
        let path = self.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn title(text: &str) -> String {
    format!("onboarding-title:{text}")
}

fn button(label: &str) -> String {
    format!("accounts-continue:{label}")
}

#[gpui::test]
fn two_found_logins_are_added_with_one_click(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    assert_eq!(setup.step(), Some(Step::Connect));
    assert!(setup.has(title("Akort found 2 accounts on this computer")));
    assert!(setup.has("onboarding-step-pill:Step 1 of 4"));
    setup.rename(CODEX, "Client work");
    setup.click(button("Use 2 accounts"));
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Project));

    let copies = setup.host.copies.lock().clone();
    let sent: Vec<_> = copies
        .iter()
        .map(|copy| {
            let source = copy.source.as_ref().unwrap();
            let id = source.r#ref.as_ref().unwrap().id.as_str();
            (id, source.label.as_str(), copy.import_source_path.clone())
        })
        .collect();
    let folder = |name: &str| Some(home.path().join(name).to_string_lossy().into_owned());
    assert_eq!(
        sent,
        [
            ("claude-personal", "Personal", folder(".claude")),
            ("codex-client-work", "Client work", folder(".codex")),
        ]
    );
    let identity = |at: usize| copies[at].source.clone().unwrap().upstream_identity;
    assert_eq!(identity(0), format!("claude-acct:{UUID}"));
    assert_eq!(identity(1), "local:codex:client-work", "a token may change");

    setup.show(Step::Connect);
    assert!(setup.has(title("Your accounts are ready")));
    assert!(setup.has(format!("accounts-detail-{CODEX}:Client work")));
    setup.click(button("Continue"));
    assert_eq!(setup.step(), Some(Step::Project));
    assert_eq!(setup.host.copies.lock().len(), 2, "nothing is sent twice");
}

#[gpui::test]
fn copying_shows_each_row_and_holds_the_step(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    let (release, released) = oneshot::channel();
    setup
        .host
        .copy_answers
        .lock()
        .extend([None, Some(Answer::After(released))]);
    setup.click("accounts-continue");
    setup.settle();
    assert!(setup.has(title("Adding your accounts")));
    assert!(setup.has("accounts-footer:1 of 2 done"));
    assert!(setup.has(button("Adding accounts…")));
    assert!(!setup.has("accounts-add") && !setup.has(format!("accounts-name-{CODEX}")));
    setup.click("accounts-continue");
    setup.settle();
    assert_eq!(setup.host.copies.lock().len(), 2);
    assert_eq!(setup.step(), Some(Step::Connect));
    release.send(()).unwrap();
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Project));
}

#[gpui::test]
fn an_unticked_login_is_not_sent(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    setup.click(format!("accounts-tick-{CLAUDE}"));
    setup.click(button("Use 1 account"));
    setup.settle();
    let copies = setup.host.copies.lock().clone();
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].source.as_ref().unwrap().harness_key, "codex");

    setup.show(Step::Connect);
    setup.click(format!("accounts-tick-{CLAUDE}"));
    assert!(setup.has(button("Use 1 account")));
    setup.click(format!("accounts-tick-{CLAUDE}"));
    setup.click(button("Continue"));
    assert_eq!(setup.step(), Some(Step::Project));
}

#[gpui::test]
fn a_login_akort_already_has_cannot_be_sent(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    setup.has_account("claude-work", "Work", &format!("claude-acct:{UUID}"));
    assert!(setup.has(format!(
        "accounts-detail-{CLAUDE}:Already connected as Work"
    )));
    assert!(!setup.has(format!("accounts-tick-{CLAUDE}")));
    assert!(
        !setup.has("accounts-row-claude-work"),
        "one login is one row"
    );
    setup.click(button("Use 1 account"));
    setup.settle();
    let copies = setup.host.copies.lock().clone();
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].source.as_ref().unwrap().harness_key, "codex");
}

#[gpui::test]
fn one_failed_copy_can_be_tried_again_alone(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    let refuse = || Some(Answer::Refuse(IssueCode::InvalidArgument));
    setup.host.copy_answers.lock().extend([None, refuse()]);
    setup.click("accounts-continue");
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Connect));
    assert!(setup.has(title("Claude was added. Codex was not")));
    let reason = "No login was found when Akort tried to copy it.";
    assert!(setup.has(format!("accounts-detail-{CODEX}:{reason}")));
    assert!(setup.has(button("Continue with Claude")));

    setup.host.copy_answers.lock().push_back(Some(Answer::Lose));
    setup.click(format!("accounts-retry-{CODEX}"));
    setup.settle();
    let lost = "Akort did not get an answer in time. Try again.";
    assert!(setup.has(format!("accounts-detail-{CODEX}:{lost}")));

    setup.click(format!("accounts-retry-{CODEX}"));
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Project));
    let copies = setup.host.copies.lock().clone();
    let providers: Vec<_> = copies
        .iter()
        .map(|copy| copy.source.as_ref().unwrap().harness_key.as_str())
        .collect();
    assert_eq!(providers, ["claude", "codex", "codex", "codex"]);
}

#[gpui::test]
fn setup_goes_on_with_what_worked_and_names_what_did_not(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    let refuse = Some(Answer::Refuse(IssueCode::InvalidArgument));
    setup.host.copy_answers.lock().extend([None, refuse]);
    setup.click("accounts-continue");
    setup.settle();
    setup.click(button("Continue with Claude"));
    assert_eq!(setup.step(), Some(Step::Project));
    setup.show(Step::Launch);
    assert!(setup.has("onboard-summary-accounts:Claude was added. Codex was not"));
    let reason = "Codex was not added. No login was found when Akort tried to copy it.";
    assert!(setup.has(format!("onboard-start-failures:{reason}")));
}

#[gpui::test]
fn a_duplicate_only_the_host_can_see_says_which_account_it_is(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    setup.has_account("claude-old", "Old", "local:claude:old");
    let duplicate = Some(Answer::AlreadyIs("claude-old"));
    setup.host.copy_answers.lock().push_back(duplicate);
    setup.click(button("Use 2 accounts"));
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Connect), "it is worth reading");
    assert!(setup.has(format!("accounts-detail-{CLAUDE}:Already connected as Old")));
    assert!(setup.has(title("Your accounts are ready")));
    setup.click(button("Continue"));
    assert_eq!(setup.step(), Some(Step::Project));
}

#[gpui::test]
fn a_name_the_host_has_seen_before_can_be_changed(cx: &mut TestAppContext) {
    let home = Home::empty();
    home.sign_in_claude();
    let mut setup = Setup::open(cx, home.path());
    let taken = Some(Answer::Refuse(IssueCode::RevisionConflict));
    setup.host.copy_answers.lock().push_back(taken);
    setup.click(button("Use 1 account"));
    setup.settle();
    let problem = "Claude already has an account with this name. Choose another one.";
    let shown = format!("accounts-problem-{CLAUDE}:{problem}");
    assert!(setup.has(shown.clone()));
    setup.click("accounts-continue");
    setup.settle();
    assert_eq!(setup.host.copies.lock().len(), 1, "the button waits");
    setup.rename(CLAUDE, "Work");
    assert!(!setup.has(shown));
    setup.click(button("Use 1 account"));
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Project));
}

#[gpui::test]
fn no_login_offers_sign_in_and_checks_again(cx: &mut TestAppContext) {
    let home = Home::empty();
    let mut setup = Setup::open(cx, home.path());
    assert!(setup.has(title("Connect your first account")));
    assert!(setup.has("accounts-sign-in-claude") && setup.has("accounts-sign-in-codex"));
    home.sign_in_claude();
    setup.click("accounts-check-again");
    setup.settle();
    assert!(setup.has(title("Akort found 1 account on this computer")));
    assert!(setup.has(button("Use 1 account")));
    assert!(!setup.has("accounts-check-again"));
}

#[gpui::test]
fn setup_can_go_on_without_an_account(cx: &mut TestAppContext) {
    let home = Home::empty();
    let mut setup = Setup::open(cx, home.path());
    setup.click(button("Continue without one"));
    assert_eq!(setup.step(), Some(Step::Project));
    assert!(setup.host.copies.lock().is_empty() && setup.host.sign_ins.lock().is_empty());
}

#[gpui::test]
fn an_open_sign_in_can_be_started_again_and_blocks_nothing(cx: &mut TestAppContext) {
    let home = Home::empty();
    let mut setup = Setup::open(cx, home.path());
    for _ in 0..2 {
        setup.host.sign_in_answers.lock().push_back(Answer::Accept);
    }
    setup.click("accounts-sign-in-codex");
    setup.settle();
    let row = "sign-in-codex-personal";
    let detail = format!("accounts-detail-{row}:Finish signing in in your browser.");
    assert!(setup.has(detail.clone()));
    let note =
        "You do not have to wait. Personal appears in Settings, Accounts once it is signed in.";
    assert!(setup.has(format!("accounts-note:{note}")));
    setup.click(format!("accounts-sign-in-{row}"));
    setup.settle();
    assert!(setup.has(detail));
    assert_eq!(setup.host.sign_ins.lock().len(), 2);

    // The next one is answered by the host itself, whose login succeeds at once.
    setup.click(format!("accounts-sign-in-{row}"));
    setup.settle();
    assert!(setup.has(title("Your accounts are ready")));
    setup.click(button("Continue"));
    assert_eq!(setup.step(), Some(Step::Project));
}

#[gpui::test]
fn a_failed_copy_can_become_a_sign_in_and_back(cx: &mut TestAppContext) {
    let home = Home::empty();
    home.sign_in_claude();
    let mut setup = Setup::open(cx, home.path());
    let refuse = Some(Answer::Refuse(IssueCode::InvalidArgument));
    setup.host.copy_answers.lock().push_back(refuse);
    let unsupported = Answer::Refuse(IssueCode::Unsupported);
    setup.host.sign_in_answers.lock().push_back(unsupported);
    setup.click("accounts-continue");
    setup.settle();
    assert!(setup.has(title("Claude was not added")));
    setup.click(format!("accounts-sign-in-{CLAUDE}"));
    setup.settle();
    assert!(
        !setup.has(format!("accounts-row-{CLAUDE}")),
        "one row for it"
    );
    setup.click("accounts-dismiss-sign-in-claude-personal");
    assert!(setup.has(format!("accounts-row-{CLAUDE}")));
}

#[gpui::test]
fn add_another_opens_inside_the_step_and_keeps_the_choices(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    setup.click(format!("accounts-tick-{CLAUDE}"));
    setup.rename(CODEX, "Client work");
    setup.click("accounts-add");
    assert!(setup.has(title("Add another account")));
    assert!(!setup.has("accounts-continue"));
    setup.click("accounts-add-back");
    assert!(setup.has(button("Use 1 account")));
    setup.click("accounts-continue");
    setup.settle();
    let copies = setup.host.copies.lock().clone();
    assert_eq!(copies[0].source.as_ref().unwrap().label, "Client work");
}

#[gpui::test]
fn the_buttons_stay_in_the_window_and_only_the_list_scrolls(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    home.put(".config/opencode/auth.json", r#"{"key":"ok"}"#);
    let mut setup = Setup::open(cx, home.path());
    for at in 0..8 {
        setup.has_account(
            &format!("claude-{at}"),
            &format!("Account {at}"),
            &format!("k{at}"),
        );
    }
    for (w, h) in [(1512.0, 960.0), (1280.0, 720.0), (720.0, 720.0)] {
        setup.resize(w, h);
        let window = |id: &str, setup: &mut Setup| {
            let bounds = setup.bounds(id);
            assert!(
                bounds.left() >= px(0.0) && bounds.right() <= px(w),
                "{id} {w}"
            );
            assert!(
                bounds.top() >= px(0.0) && bounds.bottom() <= px(h),
                "{id} {w}"
            );
            bounds
        };
        let card = window("onboarding-card", &mut setup);
        let button = window("accounts-continue", &mut setup);
        let list = window("accounts-scroll", &mut setup);
        let heading = window(
            &title("Akort found 2 more accounts on this computer"),
            &mut setup,
        );
        assert!(heading.bottom() <= list.top() && list.bottom() <= button.top());
        assert!(list.size.height >= px(200.0), "{w}x{h}");
        let rows = setup.bounds("accounts-list-compact");
        assert!(rows.size.height > list.size.height, "it needs scrolling");

        let narrow = w <= 760.0;
        assert_eq!(setup.has("onboarding-rail"), !narrow);
        assert_eq!(
            setup.has("onboarding-progress:Step 1 of 4: Accounts"),
            narrow
        );
        for step in [Step::Project, Step::Stages, Step::Launch] {
            setup.show(step);
            assert_eq!(setup.bounds("onboarding-card"), card, "{step:?} {w}x{h}");
        }
        setup.show(Step::Launch);
        window("onboard-launch-thread", &mut setup);
        setup.show(Step::Connect);
    }
}
