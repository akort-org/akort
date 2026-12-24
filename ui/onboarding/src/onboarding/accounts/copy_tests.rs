use super::super::model::tests::{accounts as saved, added, batch, found_two, sign_in};
use super::super::model::{AccountName, FoundLogin, SignIn, account_rows};
use super::super::parts::row_text;
use super::*;
use akort_ui_session::session::{AccountCopyState, AccountsBatch, NamedSignInPhase};

struct Case {
    found: Vec<FoundLogin>,
    batch: AccountsBatch,
    sign_ins: Vec<SignIn>,
    saved: akort_client::StoreSnapshot,
    checking: bool,
}

impl Case {
    fn new(found: Vec<FoundLogin>) -> Self {
        Self {
            found,
            batch: AccountsBatch::default(),
            sign_ins: Vec::new(),
            saved: saved(&[]),
            checking: false,
        }
    }

    fn view(&self) -> StepView {
        self.view_with(&[])
    }

    fn view_with(&self, not_copyable: &[Provider]) -> StepView {
        let progress = Progress {
            checking: self.checking,
            copying: self.batch.running,
            finished: self.batch.finished(),
            total: self.batch.copies.len(),
        };
        let rows = account_rows(&self.found, &self.batch, &self.sign_ins, &self.saved);
        StepView::new(rows, progress, not_copyable)
    }
}

fn button(view: &StepView) -> (&str, ButtonKind) {
    (view.button.label.as_str(), view.button.kind)
}

fn failed(failure: AccountCopyFailure) -> AccountCopyState {
    AccountCopyState::Failed(failure)
}

#[test]
fn checking_shows_nothing_to_press() {
    let mut case = Case::new(Vec::new());
    case.checking = true;
    let view = case.view_with(&[Provider::OpenCode]);
    assert_eq!(view.stage, Stage::Checking);
    assert_eq!(view.title, "Looking for accounts on this computer");
    assert_eq!(view.button.kind, ButtonKind::Off);
    assert_eq!(view.note, None);
}

#[test]
fn found_accounts_are_one_click_away() {
    let mut case = Case::new(found_two());
    let view = case.view_with(&[Provider::OpenCode, Provider::Antigravity]);
    assert_eq!(view.stage, Stage::Found);
    assert_eq!(view.title, "Akort found 2 accounts on this computer");
    assert_eq!(
        view.subtitle,
        "Use them as they are, or rename them first. Akort copies each login and leaves the original alone."
    );
    assert_eq!(button(&view), ("Use 2 accounts", ButtonKind::Primary));
    assert_eq!(view.button.action, ButtonAction::CopyTicked);
    assert_eq!(
        view.note.as_deref(),
        Some(
            "OpenCode and Antigravity are signed in here too. Akort cannot copy those logins yet."
        )
    );
    assert_eq!(view.footer, "Change this any time in Settings, Accounts.");
    let (title, detail) = row_text(&view.rows[0]);
    assert_eq!(
        (title.as_str(), detail.as_str()),
        ("Claude", "Signed in on this computer")
    );

    case.found[0].ticked = false;
    assert_eq!(button(&case.view()), ("Use 1 account", ButtonKind::Primary));
    case.found[1].ticked = false;
    let view = case.view();
    assert_eq!(
        button(&view),
        ("Continue without an account", ButtonKind::Quiet)
    );
    assert_eq!(view.button.action, ButtonAction::NextStep);
    assert_eq!(
        view.footer,
        "Agents cannot run until an account is connected."
    );

    case.found.truncate(1);
    let view = case.view_with(&[Provider::OpenCode]);
    assert_eq!(view.title, "Akort found 1 account on this computer");
    assert_eq!(
        view.note.as_deref(),
        Some("OpenCode is signed in here too. Akort cannot copy that login yet.")
    );
}

#[test]
fn a_bad_name_stops_the_button_until_it_is_changed_or_unticked() {
    let mut case = Case::new(found_two());
    case.found[1].name = AccountName::new(Provider::Codex, "a/b");
    let view = case.view();
    assert_eq!(button(&view), ("Use 2 accounts", ButtonKind::Off));
    assert_eq!(view.footer, "Change the marked name first.");
    case.found[1].ticked = false;
    assert_eq!(button(&case.view()), ("Use 1 account", ButtonKind::Primary));
}

#[test]
fn copying_counts_the_rows_that_are_done() {
    let mut case = Case::new(found_two());
    case.batch = batch(&[
        ("found-claude", added("claude-personal")),
        ("found-codex", AccountCopyState::Copying),
    ]);
    case.batch.running = true;
    let view = case.view();
    assert_eq!(view.stage, Stage::Copying);
    assert_eq!(view.title, "Adding your accounts");
    assert!(view.subtitle.ends_with("when both are added."));
    assert_eq!(view.footer, "1 of 2 done");
    assert_eq!(button(&view), ("Adding accounts…", ButtonKind::Off));
    assert_eq!(view.rows[1].state, RowState::Copying);
    assert_eq!(row_text(&view.rows[1]).1, "Personal");
    assert_eq!(view.summary(), "Adding accounts… 1 of 2 done");
}

#[test]
fn a_failed_copy_leaves_the_rest_usable() {
    let mut case = Case::new(found_two());
    case.batch = batch(&[
        ("found-claude", added("claude-personal")),
        ("found-codex", failed(AccountCopyFailure::NoLogin)),
    ]);
    let view = case.view();
    assert_eq!(view.stage, Stage::Failed);
    assert_eq!(view.title, "Claude was added. Codex was not");
    assert_eq!(
        view.subtitle,
        "Nothing was changed in your existing Codex login."
    );
    assert_eq!(
        view.footer,
        "You can add Codex later in Settings, Accounts."
    );
    assert_eq!(button(&view), ("Continue with Claude", ButtonKind::Primary));
    let detail = "No login was found when Akort tried to copy it.";
    assert_eq!(row_text(&view.rows[1]).1, detail);
    assert_eq!(view.summary(), "Claude was added. Codex was not");
    assert_eq!(view.failures(), [format!("Codex was not added. {detail}")]);

    case.batch = batch(&[
        ("found-claude", failed(AccountCopyFailure::NoAnswer)),
        ("found-codex", failed(AccountCopyFailure::Unknown)),
    ]);
    let view = case.view();
    assert_eq!(view.title, "Claude and Codex were not added");
    assert_eq!(
        button(&view),
        ("Continue without an account", ButtonKind::Quiet)
    );

    case.saved = saved(&[("claude-work", "Work", "claude-acct:7", true)]);
    assert_eq!(button(&case.view()), ("Continue", ButtonKind::Primary));
}

#[test]
fn a_duplicate_is_neither_added_nor_failed() {
    let mut case = Case::new(found_two());
    let account_id = "claude-old".to_owned();
    case.batch = batch(&[
        (
            "found-claude",
            AccountCopyState::AlreadyConnected { account_id },
        ),
        ("found-codex", failed(AccountCopyFailure::NoLogin)),
    ]);
    case.saved = saved(&[("claude-old", "Old", "local:claude:old", true)]);
    let view = case.view();
    assert_eq!(view.title, "Codex was not added");
    assert_eq!(button(&view), ("Continue with Claude", ButtonKind::Primary));
    assert_eq!(row_text(&view.rows[0]).1, "Already connected as Old");
}

#[test]
fn accounts_of_an_earlier_visit_are_ready() {
    let mut case = Case::new(Vec::new());
    case.saved = saved(&[
        ("claude-work", "Work", "claude-acct:7", true),
        ("codex-work", "Work", "codex-email:7", true),
        ("codex-home", "Home", "codex-email:8", true),
        ("codex-old", "Old", "codex-email:9", false),
    ]);
    let view = case.view();
    assert_eq!(view.stage, Stage::Returning);
    assert_eq!(view.title, "Your accounts are ready");
    assert_eq!(button(&view), ("Continue", ButtonKind::Primary));
    assert_eq!(
        view.summary(),
        "3 accounts ready: Claude, Codex (Home), Codex (Work)"
    );
    case.found = found_two();
    let view = case.view();
    assert_eq!(view.title, "Akort found 2 more accounts on this computer");
}

#[test]
fn nothing_found_offers_the_sign_in() {
    let mut case = Case::new(Vec::new());
    let view = case.view_with(&[Provider::OpenCode]);
    assert_eq!(view.stage, Stage::Empty);
    assert!(view.is_sign_in_only());
    assert_eq!(view.title, "Connect your first account");
    assert_eq!(button(&view), ("Continue without one", ButtonKind::Quiet));
    assert_eq!(
        view.note.as_deref(),
        Some("OpenCode is signed in here. Akort cannot copy that login yet.")
    );
    assert_eq!(
        view.footer,
        "Agents cannot run until an account is connected."
    );

    case.sign_ins = vec![sign_in(
        "claude-personal",
        "Personal",
        NamedSignInPhase::Open,
    )];
    let view = case.view();
    assert_eq!(view.stage, Stage::SigningIn);
    assert_eq!(view.title, "Finish signing in");
    assert_eq!(
        button(&view),
        ("Continue without an account", ButtonKind::Quiet)
    );
    let message = "It did not finish.".to_owned();
    case.sign_ins[0].phase = NamedSignInPhase::Failed { message };
    assert_eq!(case.view().title, "The sign-in did not finish");
}

#[test]
fn an_open_sign_in_never_holds_the_button() {
    let mut case = Case::new(found_two());
    case.sign_ins = vec![sign_in(
        "codex-client",
        "Client work",
        NamedSignInPhase::Open,
    )];
    let view = case.view_with(&[Provider::OpenCode]);
    assert_eq!(button(&view), ("Use 2 accounts", ButtonKind::Primary));
    assert_eq!(view.title, "Akort found 2 accounts on this computer");
    assert_eq!(
        view.note.as_deref(),
        Some(
            "You do not have to wait. Client work appears in Settings, Accounts once it is signed in."
        )
    );
    let (title, detail) = row_text(&view.rows[2]);
    assert_eq!(title, "Codex, Client work");
    assert_eq!(detail, "Finish signing in in your browser.");

    case.sign_ins[0].phase = NamedSignInPhase::AlreadyConnected {
        label: "Work".to_owned(),
    };
    assert_eq!(
        row_text(&case.view().rows[2]).1,
        "Already connected as Work. Sign in with a different account."
    );
}

#[test]
fn six_rows_ask_for_the_compact_list() {
    let mut case = Case::new(found_two());
    let ids = ["claude-a", "claude-b", "codex-a", "codex-b"];
    let rows = ids.map(|id| (id, id, id, true));
    case.saved = saved(&rows[..3]);
    assert!(!case.view().compact);
    case.saved = saved(&rows);
    assert!(case.view().compact);
}

#[test]
fn no_text_uses_a_word_from_the_inside() {
    let failures = [
        AccountCopyFailure::NoLogin,
        AccountCopyFailure::NameTaken,
        AccountCopyFailure::NotAllowed,
        AccountCopyFailure::Unsupported,
        AccountCopyFailure::NoAnswer,
        AccountCopyFailure::Unknown,
    ];
    let mut said: Vec<String> = failures
        .iter()
        .map(|failure| failure_sentence(*failure).to_owned())
        .collect();
    let mut cases = vec![Case::new(Vec::new()), Case::new(found_two())];
    let mut one_failed = Case::new(found_two());
    one_failed.batch = batch(&[("found-codex", failed(AccountCopyFailure::NoLogin))]);
    cases.push(one_failed);
    for case in &cases {
        let view = case.view_with(&[Provider::OpenCode]);
        let rows = view.rows.iter().map(row_text);
        said.extend(rows.flat_map(|(title, detail)| [title, detail]));
        said.extend([view.summary(), view.title, view.subtitle, view.footer]);
        said.extend(view.note);
        said.push(view.button.label);
    }
    let words = said.join(" ").to_lowercase();
    let words: Vec<&str> = words.split(|c: char| !c.is_alphanumeric()).collect();
    for banned in ["harness", "oauth", "sub", "v1", "upstream", "credential"] {
        assert!(!words.contains(&banned), "{banned}");
    }
    assert!(
        !said
            .iter()
            .any(|text| text.contains("~/") || text.contains("/v1"))
    );
}
