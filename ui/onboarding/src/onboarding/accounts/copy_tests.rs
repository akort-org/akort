use super::super::found::{AccountName, FoundLogin};
use super::super::model::tests::{accounts as saved, added, batch, found_two, sign_in};
use super::super::model::{SignIn, account_rows};
use super::super::parts::row_text;
use super::super::provider::tests::{demo_five, descriptor, listing};
use super::*;
use akort_client::{ProviderListing, v1};
use akort_ui_session::session::{AccountCopyState, AccountsBatch, NamedSignInPhase};

struct Case {
    found: Vec<FoundLogin>,
    batch: AccountsBatch,
    sign_ins: Vec<SignIn>,
    saved: akort_client::StoreSnapshot,
    checking: bool,
    issues: Vec<v1::LocalLoginIssue>,
    end: SearchEnd,
}

fn hookless() -> v1::ProviderDescriptor {
    let mut provider = descriptor("nohooks", "NoHooks");
    provider.hooks = None;
    provider
}

fn with_hookless() -> akort_client::StoreSnapshot {
    let mut providers = demo_five();
    providers.push(hookless());
    listing(providers)
}

fn uncopyable(provider: &str) -> v1::LocalLoginIssue {
    v1::LocalLoginIssue {
        provider_key: provider.to_owned(),
        source_path: format!("/home/me/.{provider}"),
        reason: "it is kept elsewhere".to_owned(),
        uncopyable: true,
    }
}

impl Case {
    fn new(found: Vec<FoundLogin>) -> Self {
        Self {
            found,
            batch: AccountsBatch::default(),
            sign_ins: Vec::new(),
            saved: saved(&[]),
            checking: false,
            issues: Vec::new(),
            end: SearchEnd::Searched,
        }
    }

    /// With logins of these providers that cannot be copied.
    fn view_with(&self, providers: &[&str]) -> StepView {
        let issues: Vec<_> = providers.iter().map(|key| uncopyable(key)).collect();
        self.view_of(&issues)
    }

    fn view(&self) -> StepView {
        self.view_of(&self.issues)
    }

    fn view_of(&self, issues: &[v1::LocalLoginIssue]) -> StepView {
        let progress = Progress {
            checking: self.checking,
            copying: self.batch.running,
            finished: self.batch.finished(),
            total: self.batch.copies.len(),
        };
        let rows = account_rows(&self.found, &self.batch, &self.sign_ins, &self.saved);
        let sources = Sources {
            snapshot: &self.saved,
            found: &self.found,
            issues,
            end: &self.end,
        };
        StepView::new(rows, progress, sources)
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
    let view = case.view_with(&["nohooks"]);
    assert_eq!(view.stage, Stage::Checking);
    assert_eq!(view.title, "Looking for accounts on this computer");
    assert_eq!(view.button.kind, ButtonKind::Off);
    assert!(view.notes.is_empty());
}

#[test]
fn found_accounts_are_one_click_away() {
    let mut case = Case::new(found_two());
    case.saved = with_hookless();
    let view = case.view_with(&["nohooks", "antigravity"]);
    assert_eq!(view.stage, Stage::Found);
    assert_eq!(view.title, "Akort found 2 accounts on this computer");
    assert_eq!(
        view.subtitle,
        "Use them as they are, or rename them first. Akort copies each login and leaves the original alone."
    );
    assert_eq!(button(&view), ("Use 2 accounts", ButtonKind::Primary));
    assert_eq!(view.button.action, ButtonAction::CopyTicked);
    assert_eq!(
        view.notes,
        [
            "NoHooks and Antigravity are signed in here too. Akort cannot copy those logins yet: it is kept elsewhere."
        ]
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
    let view = case.view_with(&["nohooks"]);
    assert_eq!(view.title, "Akort found 1 account on this computer");
    assert_eq!(
        view.notes,
        ["NoHooks is signed in here too. Akort cannot copy that login yet: it is kept elsewhere."]
    );
}

#[test]
fn a_bad_name_stops_the_button_until_it_is_changed_or_unticked() {
    let mut case = Case::new(found_two());
    case.found[1].name = AccountName::new("codex", "a/b");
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
    let detail = "The host did not accept this login folder or name. Check them and try again.";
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
    case.saved = with_hookless();
    let view = case.view_with(&["nohooks"]);
    assert_eq!(view.stage, Stage::Empty);
    assert!(view.is_sign_in_only());
    assert_eq!(view.title, "Connect your first account");
    assert_eq!(button(&view), ("Continue without one", ButtonKind::Quiet));
    assert_eq!(
        view.notes,
        ["NoHooks is signed in here. Akort cannot copy that login yet: it is kept elsewhere."]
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
    case.saved = with_hookless();
    case.sign_ins = vec![sign_in(
        "codex-client",
        "Client work",
        NamedSignInPhase::Open,
    )];
    let view = case.view_with(&["nohooks"]);
    assert_eq!(button(&view), ("Use 2 accounts", ButtonKind::Primary));
    assert_eq!(view.title, "Akort found 2 accounts on this computer");
    assert_eq!(
        view.notes,
        [
            "You do not have to wait. Client work appears in Settings, Accounts once it is signed in.",
            "NoHooks is signed in here too. Akort cannot copy that login yet: it is kept elsewhere.",
        ]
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
    let provider = ProviderView::of(&saved(&[]), "codex");
    let mut said: Vec<String> = failures
        .iter()
        .map(|failure| failure_sentence(*failure, &provider))
        .collect();
    let mut cases = vec![Case::new(Vec::new()), Case::new(found_two())];
    let mut one_failed = Case::new(found_two());
    one_failed.batch = batch(&[("found-codex", failed(AccountCopyFailure::NoLogin))]);
    cases.push(one_failed);
    for case in &cases {
        let view = case.view_with(&["nohooks"]);
        let rows = view.rows.iter().map(row_text);
        said.extend(rows.flat_map(|(title, detail)| [title, detail]));
        said.extend([view.summary(), view.title, view.subtitle, view.footer]);
        said.extend(view.notes);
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

#[test]
fn every_problem_of_the_search_has_its_own_line() {
    let mut case = Case::new(found_two());
    let issue = |provider: &str, path: &str, reason: &str| v1::LocalLoginIssue {
        provider_key: provider.to_owned(),
        source_path: path.to_owned(),
        reason: reason.to_owned(),
        uncopyable: false,
    };
    case.issues = vec![
        issue(
            "codex",
            "/home/me/.codex",
            "auth.json belongs to another user",
        ),
        issue("", "", "8 more problems are not listed."),
        issue("claude", "", "odd"),
    ];
    let mut other = uncopyable("antigravity");
    other.reason = "no safe place for it".to_owned();
    case.issues.extend([uncopyable("nohooks"), other]);
    let mut providers = demo_five();
    providers.push(hookless());
    case.saved.provider_listing = ProviderListing::Ready {
        providers: providers.into(),
        dropped: 1,
    };
    assert_eq!(
        case.view().notes,
        [
            "NoHooks is signed in here too. Akort cannot copy that login yet: it is kept elsewhere.",
            "Antigravity is signed in here too. Akort cannot copy that login yet: no safe place for it.",
            "Akort could not check Codex in ~/.codex completely: auth.json belongs to another user.",
            "Akort could not check this computer completely: 8 more problems are not listed.",
            "Akort could not check Claude completely: odd.",
            "Akort could not read 1 provider this host lists.",
        ]
    );
}

#[test]
fn a_found_login_without_a_way_to_copy_it_is_named() {
    let mut case = Case::new(found_two());
    let mut five = demo_five();
    five[1].hooks = None;
    case.saved = listing(five);
    let view = case.view();
    assert_eq!(view.rows.len(), 1);
    assert_eq!(
        view.notes,
        [
            "Codex is signed in here too. Akort cannot copy that login yet: this host does not offer to copy it."
        ]
    );
}

#[test]
fn a_host_without_a_provider_list_says_so_and_keeps_its_accounts() {
    for (state, text) in [
        (
            ProviderListing::HostTooOld,
            "This host runs an older Akort that does not list its providers. Update it to add accounts.",
        ),
        (
            ProviderListing::Denied,
            "This device cannot manage accounts on this host.",
        ),
    ] {
        let mut case = Case::new(Vec::new());
        case.saved.provider_listing = state.clone();
        let view = case.view();
        assert_eq!(view.stage, Stage::Blocked);
        assert_eq!(view.notice.as_deref(), Some(text));
        assert!(!view.can_add());
        assert_eq!(view.button.kind, ButtonKind::Quiet);

        case.saved = saved(&[("claude-work", "Work", "claude-acct:7", true)]);
        case.saved.provider_listing = state;
        case.checking = true;
        assert_eq!(
            (case.view().stage, case.view().notice),
            (Stage::Checking, None)
        );
        case.checking = false;
        let view = case.view();
        assert_eq!(view.notice.as_deref(), Some(text));
        assert_eq!(view.summary(), "1 account ready: claude");
        assert_eq!(button(&view), ("Continue", ButtonKind::Primary));
    }
}

#[test]
fn a_search_that_did_not_happen_is_not_nothing_found() {
    let mut case = Case::new(Vec::new());
    case.end = SearchEnd::Failed("transport: host down".to_owned());
    let failed = "The search for accounts failed: transport: host down.";
    let view = case.view();
    assert_eq!(view.stage, Stage::NotSearched);
    assert_eq!(view.notice.as_deref(), Some(failed));
    assert!(view.can_add());

    case.saved.provider_listing = ProviderListing::Unloaded;
    assert_eq!(
        case.view().notice.as_deref(),
        Some(failed),
        "not for ever checking"
    );
    case.end = SearchEnd::Searched;
    assert_eq!(case.view().stage, Stage::Checking);
    case.end = SearchEnd::NotSearched;
    assert_eq!(case.view().stage, Stage::Checking);

    case.saved = saved(&[]);
    let view = case.view();
    assert_eq!(view.stage, Stage::NotSearched);
    assert!(
        view.notice
            .is_some_and(|text| text.contains("did not search"))
    );
    case.found = found_two();
    let view = case.view();
    assert_eq!(view.stage, Stage::Found);
    assert!(view.notice.is_some(), "the rows of before stay beside it");
}

#[test]
fn a_provider_nobody_has_heard_of_reads_like_the_others() {
    let mut case = Case::new(Vec::new());
    let mut five = demo_five();
    five.insert(1, descriptor("sixth", "Sixth Sense"));
    case.saved = listing(five);
    let view = case.view();
    let keys: Vec<&str> = view.sign_ins.iter().map(|p| &*p.key).collect();
    assert_eq!(keys, ["claude", "sixth", "codex", "antigravity", "opencode"]);
    assert_eq!(
        command_text(&view.commands),
        "the claude, sixth, codex, antigravity or opencode command"
    );
    assert_eq!(command_text(&[]), "the provider's own command");
    assert_eq!(command_text(&view.commands[..1]), "the claude command");
}

#[test]
fn a_blocked_sign_in_is_named_at_the_failed_copy_it_could_replace() {
    let mut case = Case::new(found_two());
    let mut five = demo_five();
    five[1].login_blocker = "Install a browser first.".to_owned();
    case.saved = listing(five);
    assert_eq!(case.view().ticked(), 2, "a found login can still be copied");
    case.batch = batch(&[("found-codex", failed(AccountCopyFailure::NoLogin))]);
    let detail = row_text(&case.view().rows[1]).1;
    assert_eq!(
        detail,
        "The host did not accept this login folder or name. Check them and try again. Install a browser first."
    );
}

#[test]
fn a_login_the_host_cannot_copy_names_its_provider() {
    let mut case = Case::new(found_two());
    case.batch = batch(&[("found-codex", failed(AccountCopyFailure::Unsupported))]);
    let view = case.view();
    let detail = "This host cannot copy a login for Codex.";
    assert_eq!(row_text(&view.rows[1]).1, detail);
    assert_eq!(view.failures(), [format!("Codex was not added. {detail}")]);
}
