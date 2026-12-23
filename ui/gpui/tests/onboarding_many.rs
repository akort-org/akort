//! Step 01 with many accounts, and the form that adds another one.

use akort_client::v1::IssueCode;
use akort_gpui::session::OnboardingStep as Step;
use gpui::TestAppContext;

#[allow(dead_code, reason = "shared with onboarding_accounts.rs")]
#[path = "onboarding_accounts/host.rs"]
mod host;

use host::{Answer, Setup, home::Home};

const CLAUDE: &str = "found-claude";
const CODEX: &str = "found-codex";
const TAKEN: &str = "already has an account with this name. Choose another one.";

/// Two found logins and five accounts Akort already has.
fn open_seven(cx: &mut TestAppContext, home: &Home) -> Setup {
    let mut setup = Setup::open(cx, home.path());
    for at in 0..5 {
        let id = format!("claude-{at}");
        setup.has_account(&id, &format!("Account {at}"), &format!("k{at}"));
    }
    assert!(setup.has("accounts-list-compact"));
    setup
}

fn name(id: &str) -> String {
    format!("accounts-name-{id}")
}

fn shows_name(setup: &mut Setup, id: &str, text: &str) -> bool {
    setup.has(format!("accounts-name-text-{id}:{text}"))
}

fn keys(setup: &mut Setup, keys: &str) {
    setup.vcx.simulate_keystrokes(keys);
    setup.vcx.run_until_parked();
}

fn write(setup: &mut Setup, text: &str) {
    keys(setup, "ctrl-a backspace");
    setup.vcx.simulate_input(text);
    setup.vcx.run_until_parked();
}

#[gpui::test]
fn one_name_is_changed_at_a_time_and_saved_with_enter(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = open_seven(cx, &home);
    setup.click(name(CLAUDE));
    write(&mut setup, "Client work");
    assert!(!shows_name(&mut setup, CLAUDE, "Personal"), "it is a field");
    assert!(shows_name(&mut setup, CODEX, "Personal"));
    keys(&mut setup, "enter");
    assert!(shows_name(&mut setup, CLAUDE, "Client work"));

    setup.click(name(CLAUDE));
    write(&mut setup, "Something else");
    keys(&mut setup, "escape");
    assert_eq!(setup.step(), Some(Step::Connect), "Esc stays in the step");
    assert!(shows_name(&mut setup, CLAUDE, "Client work"));

    keys(&mut setup, "f2");
    write(&mut setup, "Side project");
    setup.click(name(CODEX));
    assert!(
        shows_name(&mut setup, CLAUDE, "Side project"),
        "saved on the way"
    );
    assert!(!shows_name(&mut setup, CODEX, "Personal"));
    write(&mut setup, "Spare");
    setup.click("accounts-continue:Use 2 accounts");
    setup.settle();
    let copies = setup.host.copies.lock().clone();
    let labels: Vec<_> = copies
        .iter()
        .map(|copy| copy.source.as_ref().unwrap().label.as_str())
        .collect();
    assert_eq!(
        labels,
        ["Side project", "Spare"],
        "an open name is saved too"
    );
}

#[gpui::test]
fn a_name_that_cannot_be_used_stays_open(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = open_seven(cx, &home);
    setup.click(name(CLAUDE));
    write(&mut setup, "Account 3");
    setup.has_account("claude-account-3", "Taken", "k9");
    let problem = format!("accounts-problem-{CLAUDE}:Claude {TAKEN}");
    assert!(setup.has(problem.clone()));
    assert!(setup.has("accounts-footer:Change the marked name first."));
    keys(&mut setup, "enter");
    setup.click(name(CODEX));
    assert!(setup.has(problem.clone()), "it stays open");
    assert!(
        shows_name(&mut setup, CODEX, "Personal"),
        "and is the only one"
    );
    setup.click("accounts-continue");
    setup.settle();
    assert!(setup.host.copies.lock().is_empty());
    let row = setup.bounds(format!("accounts-row-{CLAUDE}"));
    let below = setup.bounds(problem.clone());
    let field = setup.bounds(name(CLAUDE));
    assert!(below.top() >= field.bottom() && below.bottom() <= row.bottom());
    keys(&mut setup, "escape");
    assert!(!setup.has(problem));
    assert!(shows_name(&mut setup, CLAUDE, "Personal"));
}

#[gpui::test]
fn a_name_the_host_refused_opens_by_itself_and_comes_into_view(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = open_seven(cx, &home);
    for at in 5..12 {
        let id = format!("claude-{at}");
        setup.has_account(&id, &format!("Account {at}"), &format!("k{at}"));
    }
    setup.resize(1280.0, 720.0);
    let list = setup.bounds("accounts-scroll");
    let row = format!("accounts-row-{CODEX}");
    assert!(setup.bounds(row.clone()).top() > list.bottom());
    setup.click(format!("accounts-tick-{CLAUDE}"));
    let taken = Some(Answer::Refuse(IssueCode::RevisionConflict));
    setup.host.copy_answers.lock().push_back(taken);
    setup.click("accounts-continue:Use 1 account");
    setup.settle();
    assert!(setup.has(format!("accounts-problem-{CODEX}:Codex {TAKEN}")));
    let shown = setup.bounds(row);
    assert!(shown.top() >= list.top() && shown.bottom() <= list.bottom());
    write(&mut setup, "");
    keys(&mut setup, "escape");
    assert_eq!(setup.step(), Some(Step::Connect));
    assert!(setup.has(format!("accounts-problem-{CODEX}:Codex {TAKEN}")));
    write(&mut setup, "Spare");
    keys(&mut setup, "enter");
    assert!(shows_name(&mut setup, CODEX, "Spare"));
    assert!(setup.has("accounts-continue:Use 1 account"));
    keys(&mut setup, "escape");
    assert_ne!(
        setup.step(),
        Some(Step::Connect),
        "nothing is open any more"
    );
}

#[gpui::test]
fn the_header_ticks_all_or_none_and_counts(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = open_seven(cx, &home);
    let shown = |setup: &mut Setup, look: &str, count: &str| {
        setup.has(format!("accounts-select-all:{look}"))
            && setup.has(format!("accounts-selected:{count} of 2 selected"))
    };
    assert!(shown(&mut setup, "all", "2"));
    setup.click(format!("accounts-tick-{CODEX}"));
    assert!(shown(&mut setup, "mixed", "1"));
    setup.click("accounts-select-all");
    assert!(shown(&mut setup, "all", "2"));
    setup.click("accounts-select-all");
    assert!(shown(&mut setup, "none", "0"));
    assert!(setup.has("accounts-continue:Continue"));

    setup.click("accounts-select-all");
    let groups = [CLAUDE, CODEX].map(|id| setup.has(format!("accounts-group-{id}")));
    assert_eq!(groups, [true, true]);
    assert!(
        !setup.has("accounts-group-claude-0"),
        "named once per group"
    );
    let left = |setup: &mut Setup, id: &str, text: &str| {
        setup
            .bounds(format!("accounts-name-text-{id}:{text}"))
            .left()
    };
    let names = left(&mut setup, CLAUDE, "Personal");
    assert_eq!(left(&mut setup, "claude-0", "Account 0"), names);
    assert_eq!(left(&mut setup, CODEX, "Personal"), names);
}

#[gpui::test]
fn every_kind_of_row_works_in_the_compact_list(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = open_seven(cx, &home);
    let refuse = Some(Answer::Refuse(IssueCode::InvalidArgument));
    setup.host.copy_answers.lock().extend([None, refuse]);
    setup.click("accounts-continue");
    setup.settle();
    let reason = "No login was found when Akort tried to copy it.";
    assert!(setup.has(format!("accounts-detail-{CODEX}:{reason}")));
    assert!(setup.has("accounts-selected:7 accounts") && !setup.has("accounts-select-all"));
    setup.host.sign_in_answers.lock().push_back(Answer::Accept);
    setup.click(format!("accounts-sign-in-{CODEX}"));
    setup.settle();
    let row = "sign-in-codex-personal";
    let open = format!("accounts-detail-{row}:Finish signing in in your browser.");
    assert!(setup.has(open));
    setup.click(format!("accounts-sign-in-{row}"));
    setup.settle();
    assert!(
        setup.has("accounts-row-codex-personal"),
        "the host signed in"
    );
    setup.click("accounts-continue:Continue");
    assert_eq!(setup.step(), Some(Step::Project));
}

#[gpui::test]
fn another_account_is_a_row_that_blocks_nothing(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    setup.click("accounts-add");
    assert!(setup.has("accounts-footer:Your 2 found accounts are still selected."));
    setup.click("accounts-add-provider-codex");
    write(&mut setup, "Personal");
    assert!(setup.has(format!("accounts-add-problem:Codex {TAKEN}")));
    keys(&mut setup, "enter");
    setup.settle();
    assert!(setup.host.sign_ins.lock().is_empty());

    setup.host.sign_in_answers.lock().push_back(Answer::Accept);
    write(&mut setup, "Client work");
    setup.click("accounts-add-sign-in");
    assert!(setup.has("accounts-list-roomy"), "it goes back at once");
    setup.settle();
    let row = "sign-in-codex-client-work";
    let open = format!("accounts-detail-{row}:Finish signing in in your browser.");
    assert!(setup.has(open));
    assert!(setup.has("accounts-continue:Use 2 accounts"));

    setup.click("accounts-add");
    write(&mut setup, "client WORK");
    setup.click("accounts-add-provider-codex");
    assert!(setup.has(format!("accounts-add-problem:Codex {TAKEN}")));
    keys(&mut setup, "escape");
    assert_eq!(
        setup.step(),
        Some(Step::Connect),
        "Esc goes back to the list"
    );
    setup.click("accounts-continue:Use 2 accounts");
    setup.settle();
    assert_eq!(setup.step(), Some(Step::Project));
}

#[gpui::test]
fn a_refused_name_can_be_changed_and_a_refused_machine_names_another_way(cx: &mut TestAppContext) {
    let home = Home::with_two_logins();
    let mut setup = Setup::open(cx, home.path());
    setup.has_account("codex-old", "Old", "local:codex:old");
    let refused = Answer::Refuse(IssueCode::InvalidArgument);
    setup.host.sign_in_answers.lock().push_back(refused);
    setup.click("accounts-add");
    setup.click("accounts-add-provider-codex");
    write(&mut setup, "Odd");
    keys(&mut setup, "enter");
    setup.settle();
    let reason = "This machine does not accept that name. Choose another one.";
    assert!(setup.has(format!("accounts-detail-sign-in-codex-odd:{reason}")));
    setup.click("accounts-change-name-sign-in-codex-odd");
    assert!(setup.has(format!("accounts-add-problem:{reason}")));

    let machine = Answer::Refuse(IssueCode::Unsupported);
    setup.host.sign_in_answers.lock().push_back(machine);
    write(&mut setup, "Spare");
    keys(&mut setup, "enter");
    setup.settle();
    assert!(
        !setup.has("accounts-row-sign-in-codex-odd"),
        "one row for it"
    );
    let row = "sign-in-codex-spare";
    let other_way = "This computer cannot open Codex's sign-in. You can connect it another way in Settings, Accounts.";
    assert!(setup.has(format!("accounts-detail-{row}:{other_way}")));
    assert!(setup.has("accounts-continue:Use 2 accounts"));
}
