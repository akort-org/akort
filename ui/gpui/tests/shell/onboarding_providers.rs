//! Step 01 with every provider the host lists: what it finds, what it cannot do, and hosts that say nothing.

use akort_client::v1;
use akort_gpui::session::OnboardingStep as Step;
use akort_gpui::views::onboarding::{awaits_account_search, found_row_id_at};
use gpui::TestAppContext;
use tokio::sync::oneshot;

use crate::onboarding_host::{
    Answer, Host, Listing, Setup, claude_login, codex_login, login, two_logins, uncopyable_opencode,
};

const CLAUDE: &str = "found-claude";
const CODEX: &str = "found-codex";
const ANTIGRAVITY: &str = "found-antigravity";
const TOO_OLD: &str = "accounts-notice:This host runs an older Akort that does not list its providers. Update it to add accounts.";
const DENIED: &str = "accounts-notice:This device cannot manage accounts on this host.";
const BLOCKER: &str = "No browser can be opened on this machine.";

fn three_logins() -> Vec<v1::DetectedLogin> {
    let folder = ".gemini/antigravity-acp";
    let key = "antigravity-email:0123456789abcdef0123456789abcdef";
    let antigravity = login("antigravity", folder, key, v1::LoginKeyStrength::Account);
    vec![claude_login(), codex_login(), antigravity]
}

/// Provider, account id, name and copied folder of every import the host was asked for.
fn sent(setup: &Setup) -> Vec<(String, String, String, String)> {
    let copies = setup.host.copies.lock().clone();
    let copies = copies.into_iter().map(|copy| {
        let source = copy.source.expect("a source");
        let id = source.r#ref.expect("an id").id;
        let folder = copy.import_source_path.expect("a folder");
        (source.harness_key, id, source.label, folder)
    });
    copies.collect()
}

fn import(provider: &str, id: &str, name: &str, folder: &str) -> (String, String, String, String) {
    let folder = format!("/home/me/{folder}");
    (provider.to_owned(), id.to_owned(), name.to_owned(), folder)
}

/// Nothing on screen adds an account.
fn offers_nothing(setup: &mut Setup) -> bool {
    let cards = ["claude", "codex", "antigravity"].map(|key| format!("accounts-sign-in-{key}"));
    let rows = [CLAUDE, CODEX, ANTIGRAVITY].map(|id| format!("accounts-row-{id}"));
    let add = ["accounts-add".to_owned()];
    let mut all = cards.into_iter().chain(rows).chain(add);
    !all.any(|id| setup.has(id))
}

#[gpui::test]
fn claude_codex_and_antigravity_are_found_ticked_and_copied(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, three_logins());
    assert!(setup.has("onboarding-title:Akort found 3 accounts on this computer"));
    let tops = [CLAUDE, CODEX, ANTIGRAVITY].map(|id| {
        assert!(setup.has(format!("accounts-detail-{id}:Signed in on this computer")));
        assert!(setup.has(format!("accounts-tick-{id}")));
        setup.bounds(format!("accounts-row-{id}")).top()
    });
    assert!(tops.is_sorted(), "in the host's order");
    setup.rename(ANTIGRAVITY, "Studio");
    setup.click("accounts-continue:Use 3 accounts");
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Project));
    assert_eq!(
        sent(&setup),
        [
            import("claude", "claude-personal", "Personal", ".claude"),
            import("codex", "codex-personal", "Personal", ".codex"),
            import(
                "antigravity",
                "antigravity-studio",
                "Studio",
                ".gemini/antigravity-acp"
            ),
        ]
    );

    setup.show(Step::Connect);
    assert!(setup.has("onboarding-title:Your accounts are ready"));
    assert!(setup.has(format!("accounts-detail-{ANTIGRAVITY}:Studio")));
}

#[gpui::test]
fn a_second_profile_appears_after_a_new_search_and_ticks_and_names_stay(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, two_logins());
    setup.rename(CLAUDE, "Work");
    setup.click(format!("accounts-tick-{CODEX}"));
    assert!(setup.has("accounts-continue:Use 1 account"));

    *setup.host.listing.lock() = Listing::Denied;
    setup.refresh();
    assert!(setup.has(DENIED) && offers_nothing(&mut setup));

    *setup.host.listing.lock() = Listing::Ready;
    let key = "claude-acct:7c1f9a34-5d20-4b8e-a6f3-9e8d7c6b5a41";
    let work = login("claude", ".claude-work", key, v1::LoginKeyStrength::Account);
    setup.check_again(vec![work, claude_login(), codex_login()]);
    let second = found_row_id_at("claude", "/home/me/.claude-work");
    for id in [CLAUDE, CODEX, &second] {
        assert!(setup.has(format!("accounts-row-{id}")), "{id}");
    }
    setup.click("accounts-continue:Use 2 accounts");
    setup.settle();
    assert_eq!(
        sent(&setup),
        [
            import("claude", "claude-work", "Work", ".claude"),
            import("claude", "claude-personal", "Personal", ".claude-work"),
        ]
    );
}

#[gpui::test]
fn a_host_that_lists_no_providers_says_why_and_offers_nothing(cx: &mut TestAppContext) {
    for (listing, notice) in [(Listing::HostTooOld, TOO_OLD), (Listing::Denied, DENIED)] {
        let host = Host::with(two_logins());
        *host.listing.lock() = listing;
        let mut setup = Setup::on(cx, host);
        assert!(setup.has(notice), "{notice}");
        assert!(setup.has("onboarding-title:No account can be added here"));
        assert!(offers_nothing(&mut setup), "{notice}");
        assert!(!setup.has("accounts-notes"));

        *setup.host.listing.lock() = Listing::Ready;
        setup.check_again(two_logins());
        assert!(!setup.has(notice));
        assert!(setup.has("accounts-continue:Use 2 accounts"));

        *setup.host.listing.lock() = Listing::Denied;
        setup.refresh();
        setup.click("accounts-continue:Continue without an account");
        assert_eq!(setup.step(), Some(Step::Project), "setup goes on");
        assert!(setup.host.copies.lock().is_empty());
    }
}

#[gpui::test]
fn what_the_search_could_not_do_is_told_with_its_reason(cx: &mut TestAppContext) {
    let host = Host::with(vec![claude_login()]);
    let unreadable = v1::LocalLoginIssue {
        provider_key: "codex".to_owned(),
        source_path: "/home/me/.codex".to_owned(),
        reason: "auth.json is too large".to_owned(),
        uncopyable: false,
    };
    host.scan.lock().issues = vec![unreadable, uncopyable_opencode()];
    let mut setup = Setup::on(cx, host);
    assert!(setup.has("accounts-notes"));
    assert!(setup.has(
        "accounts-note:Akort could not check Codex in ~/.codex completely: auth.json is too large."
    ));
    assert!(setup.has("accounts-note:OpenCode is signed in here too. Akort cannot copy that login yet: this login was found, but it cannot be copied."));
    assert!(!setup.has("accounts-row-found-opencode"), "it is no choice");
    assert!(setup.has("accounts-continue:Use 1 account"));
}

#[gpui::test]
fn without_a_login_every_provider_with_a_sign_in_has_a_card(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, Vec::new());
    assert!(setup.has("onboarding-title:Connect your first account"));
    for key in ["claude", "codex", "antigravity"] {
        assert!(setup.has(format!("accounts-sign-in-{key}")), "{key}");
    }
    for key in ["opencode", "local_v1"] {
        assert!(!setup.has(format!("accounts-sign-in-{key}")), "{key}");
    }
    assert!(setup.has(
        "accounts-terminal:Sign in with the claude, codex or antigravity command, then check again."
    ));
    assert!(!setup.has("accounts-notes") && !setup.has("accounts-list-roomy"));
}

#[gpui::test]
fn a_blocker_stops_the_sign_in_and_not_the_copy(cx: &mut TestAppContext) {
    let host = Host::default();
    *host.edit_providers.lock() = Some(|providers| {
        let own = providers.iter_mut();
        for provider in own.filter(|provider| provider.provider_key == "claude") {
            provider.login_blocker = BLOCKER.to_owned();
        }
    });
    let mut setup = Setup::on(cx, host);
    let blocker = |key: &str| format!("accounts-blocker-{key}:{BLOCKER}");
    assert!(setup.has(blocker("claude")) && !setup.has(blocker("codex")));
    setup.click("accounts-sign-in-claude");
    setup.settle();
    assert!(
        setup.host.sign_ins.lock().is_empty(),
        "it cannot be started"
    );

    setup.check_again(vec![claude_login()]);
    setup.click("accounts-add");
    assert!(setup.has(blocker("claude")));
    setup.click("accounts-add-back");
    setup.click("accounts-continue:Use 1 account");
    setup.settle();
    assert_eq!(
        sent(&setup),
        [import("claude", "claude-personal", "Personal", ".claude")]
    );

    setup.show(Step::Connect);
    setup.host.sign_in_answers.lock().push_back(Answer::Accept);
    setup.click("accounts-add");
    setup.vcx.simulate_input("Work");
    setup.vcx.run_until_parked();
    setup.click("accounts-add-sign-in");
    setup.settle();
    let started = setup.host.sign_ins.lock().clone();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].provider_key, "codex");
}

#[gpui::test]
fn a_capture_waits_exactly_until_the_search_has_ended(cx: &mut TestAppContext) {
    let (release, held) = oneshot::channel();
    let host = Host::with(two_logins());
    *host.held_search.lock() = Some(held);
    let mut setup = Setup::on(cx, host);
    let waits = |setup: &mut Setup| {
        let session = setup.session.clone();
        session.update(&mut setup.vcx, |s, cx| awaits_account_search(s, cx))
    };
    let looking = "onboarding-title:Looking for accounts on this computer";
    assert!(setup.has(looking) && waits(&mut setup));
    setup.show(Step::Project);
    assert!(!waits(&mut setup), "another step shows no search");
    setup.show(Step::Connect);
    assert!(waits(&mut setup));
    release.send(()).unwrap();
    setup.settle();
    assert!(!setup.has(looking) && !waits(&mut setup));
}
