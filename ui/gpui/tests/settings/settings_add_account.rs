//! Add account: provider, name and sign-in against a host whose answers are scripted, and the other ways in.

use std::sync::Arc;

use akort_client::v1;
use akort_gpui::session::SettingsPage;
use akort_gpui::views::routing::{
    AddSourceSubmissionState, add_source_submission_state, reset_add_account_for_test,
};
use gpui::{TestAppContext, px};

use crate::add_account_host::{Answer, Page};

const NAME: &str = "add-account-name";
const SIGN_IN: &str = "add-account-sign-in";
const CONNECTED: &str = "add-account-connected:Client work is connected";

/// Opens the page with nothing left over from the test before.
fn open(cx: &mut TestAppContext, provider: Option<&str>) -> Page {
    let mut page = Page::open(cx);
    reset_add_account_for_test(page.session.entity_id());
    page.show(provider);
    page
}

fn on(key: &str) -> SettingsPage {
    SettingsPage::AddAccount(Some(key.to_owned()))
}

/// Starts a sign-in the host opens but nobody has finished yet.
fn start_client_work(page: &mut Page) {
    page.write(NAME, "Client work");
    page.host.answers.lock().push_back(Answer::Open);
    page.click(SIGN_IN);
    page.settle();
    assert!(page.has("add-account-started"));
}

#[gpui::test]
fn the_route_chooses_the_provider_and_nothing_else_changes_it(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    page.write(NAME, "Client work");
    let path = "add-account-path:~/.akort/accounts/codex/codex-client-work";
    assert!(page.has(path));

    page.edit(|snapshot| {
        Arc::make_mut(&mut snapshot.harnesses).retain(|key, _| key != "codex");
    });
    assert!(page.has("add-account-provider-codex") && page.has(path));
    page.click(SIGN_IN);
    page.settle();
    assert!(page.host.sign_ins.lock().is_empty(), "codex is gone");

    page.until("the registry again", |s| !s.harnesses.is_empty());
    page.show(None);
    assert!(!page.has(path), "no provider is chosen for the user");
    page.click(SIGN_IN);
    assert!(page.host.sign_ins.lock().is_empty());
    page.click("add-account-provider-claude");
    assert_eq!(page.page(), Some(on("claude")));
    assert!(page.has("add-account-path:~/.akort/accounts/claude/claude-client-work"));
}

#[gpui::test]
fn the_folder_follows_the_name_and_is_left_out_when_the_host_reports_none(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    page.write(NAME, "Müşteri");
    assert!(page.has("add-account-path:~/.akort/accounts/codex/codex-musteri"));
    page.write(NAME, "Müşteri 2");
    let path = "add-account-path:~/.akort/accounts/codex/codex-musteri-2";
    assert!(page.has(path));
    page.edit(|snapshot| snapshot.accounts_root = None);
    assert!(!page.has(path));
    page.host.answers.lock().push_back(Answer::Open);
    page.click(SIGN_IN);
    page.settle();
    assert_eq!(page.host.sign_ins.lock().len(), 1, "it can still sign in");
}

#[gpui::test]
fn a_bad_or_taken_name_is_flagged_before_anything_is_sent(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    page.click(SIGN_IN);
    page.write(NAME, "a/b");
    assert!(page.has("add-account-name-problem:The name can't contain / or \\."));
    page.click(SIGN_IN);
    page.edit(|snapshot| {
        let account = v1::Account {
            harness_key: "codex".to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.accounts).insert("codex-client-work".to_owned(), account);
    });
    page.write(NAME, "client WORK");
    assert!(page.has(
        "add-account-name-problem:Codex already has an account with this name. Choose another one."
    ));
    page.click(SIGN_IN);
    page.settle();
    assert!(page.host.sign_ins.lock().is_empty());
}

#[gpui::test]
fn a_double_click_signs_in_once(cx: &mut TestAppContext) {
    for at_once in [true, false] {
        let mut page = open(cx, Some("codex"));
        page.write(NAME, "Client work");
        for _ in 0..2 {
            page.host.answers.lock().push_back(Answer::Open);
        }
        page.double_click(SIGN_IN, at_once);
        assert_eq!(page.host.sign_ins.lock().len(), 1, "at once: {at_once}");
    }
}

#[gpui::test]
fn a_refusal_says_why_at_its_step_and_keeps_the_name(cx: &mut TestAppContext) {
    use v1::IssueCode::{GateBlocked, InvalidArgument, RevisionConflict, Unsupported};
    let mut page = open(cx, Some("codex"));
    for (name, answer, shown) in [
        (
            "One",
            Answer::Refuse(InvalidArgument),
            "add-account-name-problem:This machine does not accept that name. Choose another one.",
        ),
        (
            "Two",
            Answer::Refuse(RevisionConflict),
            "add-account-name-problem:Codex already has an account with this name, or had one that was removed. Choose another name.",
        ),
        (
            "Three",
            Answer::Refuse(GateBlocked),
            "add-account-refusal:A sign-in for Three is still open. Finish it in its window, or try again after closing it.",
        ),
        (
            "Four",
            Answer::Refuse(Unsupported),
            "add-account-refusal:This machine cannot open Codex's sign-in. Use one of the other ways below.",
        ),
        (
            "Five",
            Answer::Lose,
            "add-account-refusal:The host did not answer, so the sign-in may not have opened. Try again.",
        ),
    ] {
        page.write(NAME, name);
        page.host.answers.lock().push_back(answer);
        page.click(SIGN_IN);
        page.settle();
        assert!(page.has(shown), "{shown}");
        assert!(!page.has("add-account-started"));
        assert_eq!(page.text(NAME), name);
    }
    page.write(NAME, "Six");
    page.click(SIGN_IN);
    page.settle();
    assert!(page.has("add-account-connected:Six is connected"));
}

#[gpui::test]
fn the_account_joins_under_its_name_and_only_then_is_it_connected(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    start_client_work(&mut page);
    assert!(!page.has(CONNECTED), "opening a sign-in is not success");
    assert!(!page.stored().accounts.contains_key("codex-client-work"));

    page.go(SettingsPage::Accounts);
    page.show(Some("codex"));
    assert!(page.has("add-account-started"), "it is remembered");

    page.verify("codex", "Client work");
    page.until("the account", |s| {
        s.accounts.contains_key("codex-client-work")
            && s.account_sources.contains_key("codex-client-work")
    });
    assert!(page.has(CONNECTED));
    let stored = page.stored();
    assert_eq!(stored.accounts["codex-client-work"].label, "Client work");
    let sent = page.host.sign_ins.lock()[0].clone();
    assert_eq!(sent.account_name.as_deref(), Some("Client work"));
    assert_eq!(
        (sent.provider_key.as_str(), sent.source_id.as_str()),
        ("codex", "")
    );

    page.click("add-account-open-provider");
    assert_eq!(
        page.page(),
        Some(SettingsPage::Provider("codex".to_owned()))
    );
    page.show(Some("codex"));
    assert!(
        !page.has(CONNECTED) && page.has(SIGN_IN),
        "ready for another"
    );
}

#[gpui::test]
fn a_sign_in_can_be_started_again_until_it_is_verified(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    start_client_work(&mut page);
    let blocked = Answer::Refuse(v1::IssueCode::GateBlocked);
    page.host.answers.lock().push_back(blocked);
    page.click("add-account-again");
    page.settle();
    assert_eq!(page.host.sign_ins.lock().len(), 2);
    assert!(page.has("add-account-started"));
    assert!(page.has(
        "add-account-refusal:A sign-in for Client work is still open. Finish it in its window, or try again after closing it."
    ));
    page.verify("codex", "Client work");
    page.until("the account", |s| {
        s.accounts.contains_key("codex-client-work")
    });
    assert!(page.has(CONNECTED), "the first one still counts");
    page.click("add-account-back");
    assert_eq!(page.page(), Some(SettingsPage::Accounts));
    assert!(page.has("accounts-row-codex-client-work"));
}

#[gpui::test]
fn a_sign_in_that_ended_without_an_account_says_why_and_can_start_again(cx: &mut TestAppContext) {
    use v1::{IssueCode, ReceiptPhase};
    let mut page = open(cx, Some("codex"));
    let duplicate =
        "add-account-refusal:Already connected as Personal. Sign in with a different account.";
    let failed =
        "add-account-refusal:The sign-in to Codex did not finish, so no account was added.";
    let ends = [
        (
            ReceiptPhase::Rejected,
            IssueCode::GateBlocked,
            Some(("codex-personal", "Personal")),
            duplicate,
        ),
        (
            ReceiptPhase::Failed,
            IssueCode::ProviderFailure,
            None,
            failed,
        ),
        (
            ReceiptPhase::Rejected,
            IssueCode::RevisionConflict,
            None,
            failed,
        ),
    ];
    start_client_work(&mut page);
    for (asked, (phase, code, existing, shown)) in ends.into_iter().enumerate() {
        page.end_last(phase, code, existing);
        assert!(page.has(shown), "{shown}");
        assert!(!page.has("add-account-started") && !page.has(CONNECTED));
        assert_eq!(page.text(NAME), "Client work");
        page.host.answers.lock().push_back(Answer::Open);
        page.click("add-account-again");
        page.settle();
        assert_eq!(page.host.sign_ins.lock().len(), asked + 2);
        assert!(page.has("add-account-started") && !page.has(shown));
    }
}

#[gpui::test]
fn two_names_sign_in_side_by_side(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    start_client_work(&mut page);
    page.write(NAME, "Side job");
    assert!(page.has(SIGN_IN), "the other one does not block it");
    page.host.answers.lock().push_back(Answer::Open);
    page.click(SIGN_IN);
    page.settle();
    page.verify("codex", "Side job");
    page.until("the account", |s| s.accounts.contains_key("codex-side-job"));
    assert!(page.has("add-account-connected:Side job is connected"));
    page.write(NAME, "Client work");
    assert!(page.has("add-account-started") && !page.has(CONNECTED));
}

#[gpui::test]
fn antigravity_starts_a_sign_in_like_the_others(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("antigravity"));
    assert!(page.has(SIGN_IN) && !page.has("add-account-no-sign-in"));
    page.write(NAME, "Client work");
    let path = "add-account-path:~/.akort/accounts/antigravity/antigravity-client-work";
    assert!(page.has(path));
    page.host.answers.lock().push_back(Answer::Open);
    page.click(SIGN_IN);
    page.settle();
    assert!(page.has("add-account-started"));
    assert_eq!(page.host.sign_ins.lock()[0].provider_key, "antigravity");
}

#[gpui::test]
fn only_a_provider_with_an_endpoint_has_the_form_for_one_and_it_asks_for_no_key(
    cx: &mut TestAppContext,
) {
    let mut page = open(cx, Some("claude"));
    for key in ["claude", "codex", "antigravity", "opencode"] {
        page.show(Some(key));
        assert!(page.has(SIGN_IN) && page.has("add-way-folder"), "{key}");
        assert!(!page.has("add-way-custom"), "{key} has no endpoint");
        assert!(!page.has("add-source-submit-folder"), "closed until asked");
    }
    page.click("add-account-provider-opencode");
    assert!(page.has(SIGN_IN) && page.has("add-way-folder") && page.has("add-way-proxy"));

    page.click("add-account-provider-local_v1");
    assert!(page.has("add-account-no-sign-in") && !page.has(SIGN_IN));
    assert!(page.has("add-source-submit-custom") && !page.has("add-way-folder"));
    for field in ["secret", "keychain", "vault"] {
        assert!(!page.has(format!("add-custom-{field}")), "{field}");
    }
    page.write(NAME, "Own gateway");
    for refused in ["http://localhost:11434", "http://192.168.1.20:8000"] {
        page.write("add-custom-address", refused);
        page.click("add-source-submit-custom");
        page.settle();
        assert!(page.has("add-way-failed:Use an https address, or http on 127.0.0.1."));
        assert!(page.host.added.lock().is_empty(), "{refused} was sent");
    }
    page.write("add-custom-address", "http://127.0.0.1:8080/v1");
    page.click("add-source-submit-custom");
    page.settle();
    assert!(page.has("add-way-added:Own gateway is added."));
    let added = page.host.added.lock().clone();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].kind, Some(v1::AccountSourceKind::Custom as i32));
    let address = Some("http://127.0.0.1:8080/v1");
    assert_eq!(added[0].base_url.as_deref(), address);
    assert_eq!(added[0].secret_ref, None);
}

#[gpui::test]
fn a_blocked_sign_in_says_why_and_the_other_ways_stay_open(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    page.write(NAME, "Client work");
    page.list_providers(|providers| {
        let mut own = providers.iter_mut();
        let codex = own.find(|provider| provider.provider_key == "codex");
        codex.expect("codex").login_blocker = "No browser can be opened here.".to_owned();
    });
    let blocker = "add-account-blocker:No browser can be opened here.";
    assert!(page.has(blocker));
    page.click(SIGN_IN);
    page.settle();
    assert!(page.host.sign_ins.lock().is_empty());

    page.click("add-way-folder");
    page.write("add-folder-signed-in-as", "me@example.com");
    page.click("add-source-submit-folder");
    page.settle();
    assert!(page.has("add-way-added:Client work is added."));

    page.show(Some("claude"));
    assert!(page.has(SIGN_IN) && !page.has(blocker));
}

#[gpui::test]
fn an_open_sign_in_cannot_start_again_while_the_provider_is_blocked(cx: &mut TestAppContext) {
    const AGAIN: &str = "add-account-again";
    let blocker = "add-account-blocker:No browser can be opened here.";
    let mut page = open(cx, Some("codex"));
    start_client_work(&mut page);
    page.list_providers(|providers| {
        let mut own = providers.iter_mut();
        let codex = own.find(|provider| provider.provider_key == "codex");
        codex.expect("codex").login_blocker = "No browser can be opened here.".to_owned();
    });
    assert!(page.has("add-account-started") && page.has(blocker));
    page.click(AGAIN);
    page.settle();
    assert_eq!(page.host.sign_ins.lock().len(), 1);

    page.list_providers(|_| {});
    assert!(page.has("add-account-started") && !page.has(blocker));
    page.host.answers.lock().push_back(Answer::Open);
    page.click(AGAIN);
    page.settle();
    assert_eq!(page.host.sign_ins.lock().len(), 2, "it can start again");
}

#[gpui::test]
fn an_empty_provider_list_is_reported_as_a_failed_read_and_keeps_the_last_one(
    cx: &mut TestAppContext,
) {
    let mut page = open(cx, Some("codex"));
    page.write(NAME, "Client work");
    page.list_providers(Vec::clear);
    let failed = |page: &Page| {
        page.session
            .read_with(&page.vcx, |s, _| s.last_error.clone())
    };
    let error = failed(&page).expect("the read failed");
    assert!(error.starts_with("refresh account sources: "), "{error}");
    for key in ["claude", "codex", "antigravity", "opencode", "local_v1"] {
        assert!(page.has(format!("add-account-provider-{key}")), "{key}");
    }

    page.list_providers(|_| {});
    assert_eq!(failed(&page), None);
    assert!(page.has("add-account-provider-codex"));
    page.click(SIGN_IN);
    page.settle();
    assert_eq!(page.host.sign_ins.lock().len(), 1);
}

#[gpui::test]
fn a_sign_in_folder_is_added_under_the_name(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    page.write(NAME, "Client work");
    page.click("add-way-folder");
    page.write("add-folder-signed-in-as", "me@example.com");
    page.double_click("add-source-submit-folder", false);
    page.write(NAME, "Side job");
    page.write("add-folder-id", "side");
    page.write("add-folder-signed-in-as", "you@example.com");
    page.click("add-source-submit-folder");
    page.settle();
    assert!(page.has("add-way-added:Side job is added."));
    let added: Vec<_> = page
        .host
        .added
        .lock()
        .iter()
        .map(|source| {
            let id = source.r#ref.as_ref().map(|r| r.id.clone());
            let home = source.home_path.clone().unwrap_or_default();
            (id.unwrap_or_default(), source.label.clone(), home)
        })
        .collect();
    let row = |id: &str, label: &str| {
        let home = format!("/Users/me/.akort/accounts/codex/{id}");
        (id.to_owned(), label.to_owned(), home)
    };
    assert_eq!(
        added,
        [
            row("codex-client-work", "Client work"),
            row("side", "Side job")
        ]
    );
    assert_eq!(page.stored().account_sources["side"].label, "Side job");
}

#[gpui::test]
fn a_proxy_keeps_the_name_and_never_echoes_a_secret(cx: &mut TestAppContext) {
    const RAW: &str = "sk-live-abc123";
    let mut page = open(cx, Some("claude"));
    let session_id = page.session.entity_id();
    let id = "claude-office-proxy";
    page.write(NAME, "Office proxy");
    page.click("add-way-proxy");
    page.write("add-proxy-address", "https://gateway.example/v1");
    page.write("add-proxy-secret", RAW);
    page.click("add-source-submit-proxy");
    match add_source_submission_state(session_id) {
        AddSourceSubmissionState::Failed { message } => {
            assert!(!message.contains(RAW) && message.contains("keychain:"));
            assert!(page.has(format!("add-way-failed:{message}")));
        }
        other => panic!("a raw token was not refused: {other:?}"),
    }
    assert!(!page.stored().account_sources.contains_key(id));

    page.click("add-source-clear-proxy");
    page.write("add-proxy-address", "https://gateway.example/v1");
    page.click("add-proxy-keychain");
    page.click("add-source-submit-proxy");
    page.settle();
    assert!(page.has("add-way-added:Office proxy is added."));
    let source = page.stored().account_sources[id].clone();
    assert_eq!(source.label, "Office proxy");
    assert_eq!(
        source.secret_ref,
        Some(format!("keychain:akort/account/claude/{id}/api-key"))
    );
    assert_eq!(page.host.added.lock().len(), 1);
}

#[gpui::test]
fn cancel_returns_to_accounts_and_keeps_the_draft(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    page.write(NAME, "Client work");
    page.click("add-way-proxy");
    page.write("add-proxy-address", "https://proxy.example");
    page.click("add-account-cancel");
    assert_eq!(page.page(), Some(SettingsPage::Accounts));
    assert!(page.host.sign_ins.lock().is_empty());

    page.show(Some("codex"));
    assert!(page.has("add-account-path:~/.akort/accounts/codex/codex-client-work"));
    page.click("add-proxy-keychain");
    page.click("add-source-submit-proxy");
    page.settle();
    let added = page.host.added.lock()[0].clone();
    assert_eq!(added.base_url.as_deref(), Some("https://proxy.example"));
}

fn stay_in_the_column(page: &mut Page, ids: &[&str]) {
    let column = page.bounds("settings-scroll");
    for &id in ids {
        let bounds = page.bounds(id);
        assert!(
            bounds.left() >= column.left() + px(24.0)
                && bounds.right() <= column.right() - px(24.0),
            "{id}: {bounds:?} in {column:?}"
        );
    }
}

#[gpui::test]
fn the_footer_leads_to_the_other_providers_and_nothing_is_cut_off(cx: &mut TestAppContext) {
    let mut page = open(cx, Some("codex"));
    page.write(NAME, "Client work");
    let footer = "add-account-footer:Looking for Cursor, Grok, Kiro or another one? Akort can see them but cannot connect them yet.";
    assert!(page.has(footer));
    page.click("add-way-folder");
    page.click("add-way-proxy");
    page.resize(620.0, 2400.0);
    stay_in_the_column(
        &mut page,
        &[
            "add-account-provider-claude",
            "add-account-provider-opencode",
            "add-account-provider-local_v1",
            NAME,
            "add-account-path:~/.akort/accounts/codex/codex-client-work",
            "add-folder-id",
            "add-folder-signed-in-as",
            "add-folder-home",
            "add-proxy-secret",
            "add-account-cancel",
            "add-account-other-providers",
        ],
    );
    let first = page.bounds("add-account-provider-claude");
    let last = page.bounds("add-account-provider-local_v1");
    assert!(last.top() >= first.bottom(), "the cards wrap");
    let third = page.bounds("add-account-provider-antigravity");
    assert_eq!(
        third.top(),
        first.top(),
        "three cards fit beside each other"
    );
    page.show(Some("local_v1"));
    stay_in_the_column(
        &mut page,
        &["add-custom-address", "add-source-submit-custom"],
    );
    page.click("add-account-other-providers");
    assert_eq!(page.page(), Some(SettingsPage::OtherProviders));
}
