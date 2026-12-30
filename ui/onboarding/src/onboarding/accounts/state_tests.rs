use gpui::TestAppContext;
use parking_lot::Mutex;

use super::super::copy::Stage;
use super::super::found::path_row_id;
use super::super::model::RowState;
use super::super::provider::tests::{demo_five, descriptor};
use super::super::test_host::{Answer, Host, Page};
use super::*;
use akort_ui_session::session::{
    AccountCopy, AccountCopyState, AccountsBatch, ManagementView, OnboardingStep,
};

fn login(provider: &str, folder: &str, key: &str) -> v1::DetectedLogin {
    v1::DetectedLogin {
        provider_key: provider.to_owned(),
        source_path: folder.to_owned(),
        keys: vec![v1::DetectedLoginKey {
            key: key.to_owned(),
            strength: Some(v1::LoginKeyStrength::Account as i32),
        }],
    }
}

fn scan(logins: &[(&str, &str, &str)]) -> Answer {
    let logins = logins
        .iter()
        .map(|(provider, folder, key)| login(provider, folder, key));
    Answer::Scan(v1::LocalLoginScan {
        logins: logins.collect(),
        issues: Vec::new(),
    })
}

fn ids(view: &StepView) -> Vec<&str> {
    view.rows.iter().map(|row| row.id.as_str()).collect()
}

#[gpui::test]
fn opening_the_step_searches_once_and_check_again_searches_anew(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.answers([scan(&[]), scan(&[]), scan(&[("claude", "/a", "k1")])]);
    assert_eq!(*page.host.searches.lock(), 0);
    assert_eq!(page.view(cx).stage, Stage::Checking);
    assert_eq!(page.searched(cx).stage, Stage::Empty);
    page.searched(cx);
    assert_eq!(
        *page.host.searches.lock(),
        1,
        "nothing is searched by itself"
    );

    for _ in 0..2 {
        page.update(cx, |s, cx| check_again(s, cx));
        assert_eq!(page.view(cx).stage, Stage::Checking);
    }
    assert_eq!(page.searched(cx).stage, Stage::Empty);
    assert_eq!(*page.host.searches.lock(), 2, "one search at a time");
    page.update(cx, |s, cx| check_again(s, cx));
    let view = page.searched(cx);
    assert_eq!(
        (view.stage, ids(&view)),
        (Stage::Found, vec!["found-claude"])
    );
    assert_eq!(*page.host.searches.lock(), 3);
}

#[gpui::test]
fn the_demo_host_has_four_logins_found_and_ticked(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    let view = page.searched(cx);
    assert_eq!(
        ids(&view),
        [
            "found-claude",
            "found-codex",
            "found-antigravity",
            "found-opencode"
        ]
    );
    assert_eq!((view.ticked(), view.selected()), (4, (4, 4)));
    let labels: Vec<&str> = view.sign_ins.iter().map(|p| p.label.as_str()).collect();
    assert_eq!(labels, ["Claude", "Codex", "Antigravity", "OpenCode"]);
    assert!(view.notes.is_empty());
    assert_eq!(view.notice, None);
}

#[gpui::test]
fn another_session_starts_over(cx: &mut TestAppContext) {
    let (first, second) = (
        Page::open(cx, Host::default()),
        Page::open(cx, Host::default()),
    );
    assert_eq!(first.searched(cx).ticked(), 4);
    first.update(cx, |_, cx| {
        found_mut("found-claude", cx).unwrap().ticked = false;
    });
    assert_eq!(first.view(cx).ticked(), 3);
    assert_eq!(second.searched(cx).ticked(), 4);
}

#[gpui::test]
fn a_second_profile_appears_and_ticks_and_names_stay(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    let one = [("claude", "/a", "k1"), ("codex", "/x", "k2")];
    page.answers([scan(&one)]);
    page.searched(cx);
    page.update(cx, |s, cx| {
        rename(s, "found-claude", "Work".to_owned(), cx);
        found_mut("found-codex", cx).unwrap().ticked = false;
    });

    page.answers([scan(&[("claude", "/b", "k3"), one[0], one[1]])]);
    let view = page.check_again(cx);
    let second = path_row_id("claude", "/b", 0);
    assert_eq!(ids(&view), ["found-claude", &second, "found-codex"]);
    let names: Vec<&str> = view.rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, ["Work", "Personal", "Personal"]);
    let ticks: Vec<bool> = view.rows.iter().map(|row| row.is_ticked()).collect();
    assert_eq!(ticks, [true, true, false]);
}

#[gpui::test]
fn an_open_rename_survives_check_again(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    let folders = ["/a", "/b", "/c", "/d", "/e", "/f"];
    let six = folders.map(|folder| ("claude", folder, folder));
    page.answers([scan(&six), scan(&six)]);
    assert!(page.searched(cx).compact);
    page.update(cx, |s, cx| {
        super::super::rename::start(s, "found-claude", cx);
        let input = super::super::rename::draft_input(0.0, cx);
        input.update(cx, |input, cx| input.sync_external("Half typed", cx));
        let row = found_mut("found-claude", cx).unwrap();
        row.draft = Some(AccountName::new("claude", "Half typed"));
    });
    let view = page.check_again(cx);
    assert!(view.rows[0].renaming);
    page.update(cx, super::super::rename::save);
    assert_eq!(page.view(cx).rows[0].name, "Half typed");
}

#[gpui::test]
fn an_empty_provider_list_is_a_failed_search_that_can_be_retried(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.answers([Answer::Empty, scan(&[("claude", "/a", "k1")])]);
    let view = page.searched(cx);
    assert_eq!((view.stage, view.can_add()), (Stage::NotSearched, true));
    let notice = view.notice.expect("a notice");
    assert!(
        notice.starts_with("The search for accounts failed: "),
        "{notice}"
    );
    let view = page.check_again(cx);
    assert_eq!((view.stage, view.notice), (Stage::Found, None));
}

#[gpui::test]
fn a_device_that_may_not_list_providers_is_offered_nothing(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.answers([Answer::Denied]);
    let view = page.searched(cx);
    assert_eq!((view.stage, view.can_add()), (Stage::Blocked, false));
    let text = "This device cannot manage accounts on this host.";
    assert_eq!(view.notice.as_deref(), Some(text));

    page.update(cx, |_, cx| step(cx).page = StepPage::AddAccount);
    assert!(
        !page.view(cx).is_adding(),
        "Add account is not there either"
    );
}

#[gpui::test]
fn a_failed_search_says_so_and_keeps_the_rows(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.answers([Answer::Down, Answer::NoScan]);
    let view = page.searched(cx);
    assert_eq!(view.stage, Stage::NotSearched);
    assert!(view.notice.unwrap().contains("host down"));
    let view = page.check_again(cx);
    assert_eq!(view.stage, Stage::NotSearched);
    assert!(view.notice.unwrap().contains("did not search"));

    assert_eq!(page.check_again(cx).ticked(), 4);
    page.update(cx, |_, cx| {
        found_mut("found-codex", cx).unwrap().ticked = false;
    });
    page.answers([Answer::Down]);
    let view = page.check_again(cx);
    assert_eq!((view.stage, view.ticked()), (Stage::Found, 3));
    assert!(view.notice.is_some());
}

#[gpui::test]
fn issues_and_uncopyable_logins_are_told_with_their_reason(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    let issue = |provider: &str, reason: &str, uncopyable| v1::LocalLoginIssue {
        provider_key: provider.to_owned(),
        source_path: format!("/home/me/.{provider}"),
        reason: reason.to_owned(),
        uncopyable,
    };
    let keyring = "this computer cannot keep it apart from the login in its keyring";
    page.answers([Answer::Scan(v1::LocalLoginScan {
        logins: vec![login("claude", "/a", "k1")],
        issues: vec![
            issue("codex", "auth.json is too large", false),
            issue("antigravity", keyring, true),
        ],
    })]);
    assert_eq!(
        page.searched(cx).notes,
        [
            "Antigravity is signed in here too. Akort cannot copy that login yet: this computer cannot keep it apart from the login in its keyring.",
            "Akort could not check Codex in ~/.codex completely: auth.json is too large.",
        ]
    );
}

#[gpui::test]
fn a_blocked_provider_and_a_made_up_one_work_like_any_other(cx: &mut TestAppContext) {
    let mut providers = demo_five();
    providers[0].login_blocker = "No browser on this machine.".to_owned();
    providers.push(descriptor("sixth", "Sixth Sense"));
    let host = Host {
        providers: Mutex::new(Some(providers)),
        ..Host::default()
    };
    let page = Page::open(cx, host);
    page.answers([scan(&[("sixth", "/s", "k6"), ("claude", "/a", "k1")])]);
    let view = page.searched(cx);
    assert_eq!(ids(&view), ["found-claude", "found-sixth"]);
    assert_eq!(view.ticked(), 2, "a blocker stops only the sign-in");
    assert_eq!(view.rows[1].provider.label, "Sixth Sense");
    let open: Vec<bool> = view.sign_ins.iter().map(|p| p.can_sign_in()).collect();
    assert_eq!(open, [false, true, true, true, true]);

    page.update(cx, |_, cx| step(cx).page = StepPage::AddAccount);
    let adding = page.view(cx).adding.expect("a provider is chosen");
    assert_eq!(&*adding.key, "codex", "the first that can be signed in to");
}

#[gpui::test]
fn a_login_akort_already_has_is_connected_and_not_ticked(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.update(cx, |s, cx| {
        s.add_account_source(
            v1::AccountSource {
                r#ref: Some(v1::Ref {
                    kind: "account_sources".to_owned(),
                    id: "claude-work".to_owned(),
                    ..Default::default()
                }),
                kind: Some(v1::AccountSourceKind::Local as i32),
                harness_key: "claude".to_owned(),
                label: "Work".to_owned(),
                enabled: true,
                upstream_identity: "k-weak".to_owned(),
                refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
                generation: 1,
                ..Default::default()
            },
            cx,
        );
    });
    page.settle(cx);
    let mut known = login("claude", "/a", "k-strong");
    known
        .keys
        .push(login("claude", "/a", "k-weak").keys.remove(0));
    page.answers([Answer::Scan(v1::LocalLoginScan {
        logins: vec![known, login("codex", "/x", "k2")],
        issues: Vec::new(),
    })]);
    let view = page.searched(cx);
    assert_eq!(ids(&view), ["found-claude", "found-codex"]);
    let label = Some("Work".to_owned());
    assert_eq!(view.rows[0].state, RowState::AlreadyConnected { label });
    assert_eq!(view.ticked(), 1);
}

fn copying(row_id: &str) -> AccountsBatch {
    AccountsBatch {
        running: true,
        copies: vec![AccountCopy {
            row_id: row_id.to_owned(),
            state: AccountCopyState::Copying,
        }],
    }
}

#[gpui::test]
fn no_search_begins_while_a_login_is_copied(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    let claude = [("claude", "/a", "k1")];
    page.answers([scan(&claude), scan(&[("claude", "/a", "k9")])]);
    page.searched(cx);
    page.update(cx, |s, _| {
        s.onboarding_accounts_batch = copying("found-claude");
    });
    page.check_again(cx);
    page.update(cx, |s, _| s.onboarding_accounts_batch.running = false);
    assert!(!page.view(cx).searching, "the button asked for nothing");

    page.update(cx, |s, _| s.onboarding_accounts_batch.running = true);
    page.go(cx, Some(OnboardingStep::Project));
    page.go(cx, Some(OnboardingStep::Connect));
    let view = page.searched(cx);
    assert_eq!(view.stage, Stage::Copying);
    assert_eq!(view.rows[0].state, RowState::Copying);
    assert_eq!(*page.host.searches.lock(), 1);

    page.update(cx, |s, _| s.onboarding_accounts_batch.running = false);
    let view = page.searched(cx);
    assert_eq!(*page.host.searches.lock(), 2, "opening is made up for");
    assert!(view.rows[0].is_ticked(), "another account has no copy yet");
    page.update(cx, |s, _| {
        assert!(s.onboarding_accounts_batch.copies.is_empty());
    });
}

#[gpui::test]
fn an_answer_during_a_copy_is_asked_for_again_after_it(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    let codex = [("codex", "/x", "k2")];
    page.answers([scan(&[("claude", "/a", "k1")]), scan(&codex), scan(&codex)]);
    page.searched(cx);
    page.update(cx, |s, cx| check_again(s, cx));
    let view = page.view(cx);
    assert!(view.searching && view.stage == Stage::Found);
    let batch = copying("found-claude");
    page.update(cx, |s, _| s.onboarding_accounts_batch = batch.clone());
    page.settle(cx);
    assert_eq!(ids(&page.view(cx)), ["found-claude"]);
    page.update(cx, |s, _| {
        assert_eq!(s.onboarding_accounts_batch, batch);
        s.onboarding_accounts_batch.running = false;
    });
    assert_eq!(ids(&page.searched(cx)), ["found-codex"]);
    assert_eq!(*page.host.searches.lock(), 3);
}

#[gpui::test]
fn a_copy_result_of_before_never_lands_on_a_new_row(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.answers([scan(&[("claude", "/b", "k2")])]);
    let mut batch = copying("found-claude");
    batch.running = false;
    batch.copies[0].state = AccountCopyState::Added {
        account_id: "claude-gone".to_owned(),
    };
    page.update(cx, |s, _| s.onboarding_accounts_batch = batch);
    assert!(page.searched(cx).rows[0].is_ticked());
}

#[gpui::test]
fn every_opening_searches_and_the_rows_stay_meanwhile(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.searched(cx);
    page.update(cx, |_, cx| {
        found_mut("found-codex", cx).unwrap().ticked = false;
    });
    let searches = || *page.host.searches.lock();
    let mut expected = 1;
    for away in [Some(OnboardingStep::Project), None] {
        page.go(cx, away);
        if away.is_some() {
            page.searched(cx);
        }
        assert_eq!(searches(), expected, "another page searches nothing");
        page.go(cx, Some(OnboardingStep::Connect));
        let view = page.view(cx);
        assert!(view.searching);
        assert_eq!((view.stage, view.ticked()), (Stage::Found, 3));
        assert!(!page.searched(cx).searching);
        expected += 1;
        assert_eq!(searches(), expected);
    }
    for page_of in [StepPage::AddAccount, StepPage::List] {
        page.update(cx, |_, cx| step(cx).page = page_of);
        page.searched(cx);
    }
    assert_eq!(searches(), expected, "Add account is inside the step");
}

#[gpui::test]
fn an_answer_for_an_earlier_session_is_dropped(cx: &mut TestAppContext) {
    let (first, second) = (
        Page::open(cx, Host::default()),
        Page::open(cx, Host::default()),
    );
    first.answers([scan(&[("claude", "/a", "k1")])]);
    second.answers([scan(&[("codex", "/x", "k2")])]);
    first.view(cx);
    assert_eq!(second.view(cx).stage, Stage::Checking);
    first.settle(cx);
    assert_eq!(*first.host.searches.lock(), 1);
    let view = second.view(cx);
    assert_eq!((view.stage, view.rows.len()), (Stage::Checking, 0));
    assert_eq!(ids(&second.searched(cx)), ["found-codex"]);
}

#[gpui::test]
fn an_answer_after_the_step_was_left_moves_nobody(cx: &mut TestAppContext) {
    let page = Page::open(cx, Host::default());
    page.view(cx);
    let next = Some(ManagementView::Onboarding(OnboardingStep::Project));
    page.update(cx, |s, cx| s.open_management(next, cx));
    page.settle(cx);
    page.update(cx, |s, cx| {
        assert_eq!(s.active_management, next);
        assert!(step(cx).page == StepPage::List && step(cx).focus_next.is_none());
    });
    assert_eq!(page.view(cx).ticked(), 4);
    assert_eq!(*page.host.searches.lock(), 1);
}
