//! The session's named sign-ins: which one an answer or an account belongs to, and how each one ended.

use std::sync::Arc;

use akort_client::v1::{self, IssueCode, ReceiptPhase};
use akort_gpui::session::{NamedSignInPhase as Phase, RefusedAt};
use gpui::TestAppContext;
use tokio::sync::oneshot;

#[allow(dead_code)]
#[path = "settings_add_account/host.rs"]
mod host;

use host::{Answer, Page};

fn start(page: &mut Page, provider: &'static str, name: &str, answer: Option<Answer>) {
    page.host.answers.lock().extend(answer);
    page.session.update(&mut page.vcx, |s, cx| {
        s.start_named_sign_in(provider, name, cx);
    });
}

/// An answer that waits until the test sends on the returned end.
fn held(answer: Answer) -> (oneshot::Sender<()>, Option<Answer>) {
    let (release, released) = oneshot::channel();
    (release, Some(Answer::After(released, Box::new(answer))))
}

fn phases(page: &Page) -> Vec<(String, Phase)> {
    page.session.read_with(&page.vcx, |s, _| {
        let sign_ins = s.named_sign_ins().iter();
        sign_ins
            .map(|one| (one.account.account_id.clone(), s.named_sign_in_phase(one)))
            .collect()
    })
}

fn only(page: &Page) -> Phase {
    let mut phases = phases(page);
    assert_eq!(phases.len(), 1);
    phases.remove(0).1
}

fn add_account(page: &mut Page, id: &str) {
    page.edit(|snapshot| {
        Arc::make_mut(&mut snapshot.accounts).insert(id.to_owned(), v1::Account::default());
    });
}

#[gpui::test]
fn sign_ins_are_open_side_by_side_and_keep_their_place(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    for (provider, name) in [("codex", "Work"), ("claude", "Work"), ("codex", "Home")] {
        start(&mut page, provider, name, Some(Answer::Open));
    }
    assert!(
        phases(&page)
            .iter()
            .all(|(_, phase)| *phase == Phase::Starting)
    );
    page.settle();
    add_account(&mut page, "claude-work");
    let row = |id: &str, phase| (id.to_owned(), phase);
    let expected = [
        row("codex-work", Phase::Open),
        row("claude-work", Phase::Added),
        row("codex-home", Phase::Open),
    ];
    assert_eq!(phases(&page), expected);

    start(&mut page, "codex", " work ", Some(Answer::Open));
    page.settle();
    add_account(&mut page, "claude-work");
    assert_eq!(phases(&page), expected, "started again in its place");
    assert_eq!(page.host.sign_ins.lock().len(), 4);

    page.session.update(&mut page.vcx, |s, cx| {
        s.dismiss_named_sign_in("codex", "codex-work", cx);
    });
    assert_eq!(phases(&page), expected[1..]);
}

#[gpui::test]
fn a_late_answer_does_not_change_the_attempt_that_replaced_it(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let (release, refusal) = held(Answer::Refuse(IssueCode::Unsupported));
    start(&mut page, "codex", "Work", refusal);
    page.settle();
    start(&mut page, "codex", "Work", Some(Answer::Open));
    page.settle();
    assert_eq!(only(&page), Phase::Open);
    release.send(()).expect("still asked");
    page.settle();
    assert_eq!(only(&page), Phase::Open);
}

#[gpui::test]
fn a_late_opening_still_owns_the_account_it_adds(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let (release, opening) = held(Answer::Open);
    start(&mut page, "codex", "Work", opening);
    page.settle();
    let blocked = Answer::Refuse(IssueCode::GateBlocked);
    start(&mut page, "codex", "Work", Some(blocked));
    page.settle();
    let refused = only(&page);
    assert!(matches!(
        refused,
        Phase::Refused {
            at: RefusedAt::SignIn,
            ..
        }
    ));
    release.send(()).expect("still asked");
    page.settle();
    assert_eq!(only(&page), refused);
    add_account(&mut page, "codex-work");
    assert_eq!(only(&page), Phase::Added);
}

#[gpui::test]
fn a_dismissed_sign_in_does_not_come_back(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let (release, opening) = held(Answer::Open);
    start(&mut page, "codex", "Work", opening);
    page.settle();
    page.session.update(&mut page.vcx, |s, cx| {
        s.dismiss_named_sign_in("codex", "codex-work", cx);
    });
    release.send(()).expect("still asked");
    page.settle();
    assert_eq!(phases(&page), []);
}

#[gpui::test]
fn an_account_from_elsewhere_is_not_a_refused_sign_ins_success(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let taken = Answer::Refuse(IssueCode::RevisionConflict);
    start(&mut page, "codex", "Work", Some(taken));
    page.settle();
    add_account(&mut page, "codex-work");
    assert!(matches!(
        only(&page),
        Phase::Refused {
            at: RefusedAt::Name,
            ..
        }
    ));
}

#[gpui::test]
fn the_receipt_says_how_an_open_sign_in_ended(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let failed = || Phase::Failed {
        message: "The sign-in to Codex did not finish, so no account was added.".to_owned(),
    };
    let connected = |label: &str| Phase::AlreadyConnected {
        label: label.to_owned(),
    };
    for (phase, code, existing, expected) in [
        (
            ReceiptPhase::Rejected,
            IssueCode::GateBlocked,
            Some(("codex-personal", "Personal")),
            connected("Personal"),
        ),
        (
            ReceiptPhase::Rejected,
            IssueCode::GateBlocked,
            Some(("codex-unnamed", "")),
            connected("codex-unnamed"),
        ),
        (
            ReceiptPhase::Failed,
            IssueCode::ProviderFailure,
            None,
            failed(),
        ),
        (
            ReceiptPhase::Rejected,
            IssueCode::RevisionConflict,
            None,
            failed(),
        ),
    ] {
        start(&mut page, "codex", "Work", Some(Answer::Open));
        assert_eq!(only(&page), Phase::Starting);
        page.settle();
        assert_eq!(only(&page), Phase::Open);
        page.end_last(phase, code, existing);
        assert_eq!(only(&page), expected);
    }
}

#[gpui::test]
fn a_finished_sign_in_is_added_and_its_source_is_read(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    start(&mut page, "codex", "Work", None);
    page.until("the account source", |s| {
        s.account_sources.contains_key("codex-work")
    });
    assert_eq!(only(&page), Phase::Added);
}

#[gpui::test]
fn a_name_that_cannot_be_used_starts_nothing(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    start(&mut page, "codex", "a/b", None);
    page.settle();
    assert_eq!(phases(&page), []);
    assert!(page.host.sign_ins.lock().is_empty());
    let error = page
        .session
        .read_with(&page.vcx, |s, _| s.last_error.clone());
    assert_eq!(error.as_deref(), Some("The name can't contain / or \\."));
}
