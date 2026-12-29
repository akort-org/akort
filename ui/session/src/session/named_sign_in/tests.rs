//! What a sign-in says after the host refused it or it failed.

use akort_accounts::account_name::named_account;
use akort_client::ProviderListing;
use akort_client::shadow::atlas::HARNESS_ANTIGRAVITY;
use akort_client::v1::{IssueCode, ReceiptPhase};
use gpui::TestAppContext;

use super::{NamedSignInPhase as Phase, RefusedAt};
use crate::test_support::shadow_session;

mod host;
mod paste_code;
mod renewal;
use host::{Ended, OPENED, Page, refused};

const BLOCKER: &str = "bubblewrap is missing on this machine.";
const FAILED: Ended = (ReceiptPhase::Failed, Some(IssueCode::ProviderFailure));

fn refusal(at: RefusedAt, message: &str) -> Phase {
    Phase::Refused {
        at,
        message: message.to_owned(),
    }
}

fn unsupported(message: &str) -> Phase {
    refusal(RefusedAt::Machine, message)
}

fn failure(message: &str) -> Phase {
    Phase::Failed {
        message: message.to_owned(),
    }
}

const CANNOT_OPEN: &str = "This machine cannot open Codex's sign-in.";
const NOT_FINISHED: &str = "The sign-in to Codex did not finish, so no account was added.";

#[gpui::test]
fn a_refused_sign_in_shows_what_blocks_it(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    *page.host.blocker.lock() = BLOCKER;
    page.start(cx, "codex", refused(IssueCode::Unsupported));
    page.settle(cx);
    assert_eq!(page.phase(cx), unsupported(BLOCKER));
}

#[gpui::test]
fn a_failed_sign_in_shows_what_blocks_it(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.start(cx, "codex", OPENED);
    page.settle(cx);
    assert_eq!(page.phase(cx), Phase::Open);
    *page.host.blocker.lock() = BLOCKER;
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(BLOCKER));
}

#[gpui::test]
fn a_sign_in_nothing_blocks_keeps_its_text(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    let before = page.listings();
    page.start(cx, "codex", refused(IssueCode::Unsupported));
    page.settle(cx);
    assert_eq!(page.phase(cx), unsupported(CANNOT_OPEN));
    assert_eq!(page.listings(), before + 1);

    page.start(cx, "codex", OPENED);
    page.settle(cx);
    page.end(cx, 1, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
    assert_eq!(page.listings(), before + 2);
}

#[gpui::test]
fn a_sign_in_keeps_its_text_when_the_blocker_cannot_be_read(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    *page.host.blocker.lock() = BLOCKER;
    *page.host.listing_fails.lock() = true;
    let before = page.listings();
    page.start(cx, "codex", refused(IssueCode::Unsupported));
    page.settle(cx);
    assert!(page.listings() > before);
    assert_eq!(page.phase(cx), unsupported(CANNOT_OPEN));
}

#[gpui::test]
fn a_specific_sign_in_refusal_is_not_replaced_by_a_blocker(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    *page.host.blocker.lock() = BLOCKER;
    let name_taken = "Codex already has an account with this name, or had one that was removed. Choose another name.";
    let still_open =
        "A sign-in for Work is still open. Finish it in its window, or try again after closing it.";
    let before = page.listings();
    for (code, at, message) in [
        (IssueCode::RevisionConflict, RefusedAt::Name, name_taken),
        (
            IssueCode::InvalidArgument,
            RefusedAt::Name,
            "This machine does not accept that name. Choose another one.",
        ),
        (IssueCode::GateBlocked, RefusedAt::SignIn, still_open),
        (
            IssueCode::NotFound,
            RefusedAt::SignIn,
            "Sign-in did not start: target not found.",
        ),
    ] {
        page.start(cx, "codex", refused(code));
        page.settle(cx);
        assert_eq!(page.phase(cx), refusal(at, message));
    }
    assert_eq!(page.listings(), before);
}

#[gpui::test]
fn a_late_blocker_does_not_change_a_replaced_or_dismissed_sign_in(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    *page.host.blocker.lock() = BLOCKER;

    let release = page.hold_listing();
    page.start(cx, "codex", refused(IssueCode::Unsupported));
    page.settle(cx);
    assert_eq!(page.phase(cx), unsupported(CANNOT_OPEN));
    page.start(cx, "codex", refused(IssueCode::RevisionConflict));
    page.settle(cx);
    let taken = page.phase(cx);
    release.send(()).expect("still asked");
    page.settle(cx);
    assert_eq!(page.phase(cx), taken);

    let release = page.hold_listing();
    page.start(cx, "codex", refused(IssueCode::Unsupported));
    page.settle(cx);
    page.session.update(cx, |s, cx| {
        s.dismiss_named_sign_in("codex", "codex-work", cx);
    });
    release.send(()).expect("still asked");
    page.settle(cx);
    let left = page.session.read_with(cx, |s, _| s.named_sign_ins().len());
    assert_eq!(left, 0);
}

#[gpui::test]
fn a_replaced_sign_ins_failure_does_not_change_the_newer_one(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    *page.host.blocker.lock() = BLOCKER;
    page.start(cx, "codex", OPENED);
    page.settle(cx);
    page.start(cx, "codex", OPENED);
    page.settle(cx);
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), Phase::Open);
    *page.host.blocker.lock() = "";
    page.end(cx, 1, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
}

#[gpui::test]
fn a_sign_in_that_is_not_shown_any_more_asks_for_no_blocker(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    *page.host.blocker.lock() = BLOCKER;
    page.start(cx, "codex", OPENED);
    page.settle(cx);
    page.start(cx, "codex", OPENED);
    page.settle(cx);
    let before = page.listings();
    page.end(cx, 0, FAILED);
    page.settle(cx);
    page.session.update(cx, |s, cx| {
        s.dismiss_named_sign_in("codex", "codex-work", cx);
    });
    page.end(cx, 1, FAILED);
    page.settle(cx);
    assert_eq!(page.listings(), before);
}

#[gpui::test]
fn a_late_answer_does_not_hide_a_newer_earlier_sign_in(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    let first = page.start_held(cx, "codex", OPENED);
    let second = page.start_held(cx, "codex", OPENED);
    let third = page.start_held(cx, "codex", refused(IssueCode::GateBlocked));
    for release in [second, first, third] {
        release.send(()).expect("still asked");
        page.settle(cx);
    }
    page.end(cx, 1, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
}

#[gpui::test]
fn an_earlier_sign_in_that_fails_shows_what_blocked_it(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.start(cx, "codex", OPENED);
    page.settle(cx);
    page.start(cx, "codex", refused(IssueCode::GateBlocked));
    page.settle(cx);
    *page.host.blocker.lock() = BLOCKER;
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(BLOCKER));
}

#[gpui::test]
fn a_sign_in_of_a_provider_the_host_does_not_list_is_named_by_its_key(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.edit(cx, |snapshot| {
        snapshot.provider_listing = ProviderListing::HostTooOld;
    });
    page.start(cx, "codex", refused(IssueCode::Unsupported));
    page.settle(cx);
    let expected = unsupported("This machine cannot open codex's sign-in.");
    assert_eq!(page.phase(cx), expected);
}

#[gpui::test]
fn a_demo_sign_in_with_antigravity_is_shown_and_can_be_made(cx: &mut TestAppContext) {
    let (rt, _store, session) = shadow_session(cx);
    crate::test_support::wait_until(cx, &rt, &session, |s| {
        !s.snapshot.provider_listing.providers().is_empty()
    });
    session.update(cx, |s, _| {
        let provider = s.demo_provider(HARNESS_ANTIGRAVITY);
        let account = named_account(&provider, "Client work").expect("a name");
        s.capture_named_sign_in(provider, account, Phase::Open);
        let [shown] = s.named_sign_ins() else {
            panic!("one sign-in");
        };
        assert!(shown.is_for("antigravity", "antigravity-client-work"));
        assert_eq!(s.named_sign_in_phase(shown), Phase::Open);
        s.drop_captured_sign_ins();
    });
    session.update(cx, |s, cx| {
        s.start_named_sign_in("antigravity", "Client work", cx);
    });
    let phase = |s: &crate::session::DesktopSession| {
        s.named_sign_ins()
            .first()
            .map(|one| s.named_sign_in_phase(one))
    };
    crate::test_support::wait_until(cx, &rt, &session, |s| phase(s) == Some(Phase::Preparing));
    cx.executor().advance_clock(super::paste_code::ASK_EVERY);
    crate::test_support::wait_until(cx, &rt, &session, |s| phase(s) == Some(Phase::AwaitingCode));
    session.update(cx, |s, cx| {
        let code = "4/any-code".to_owned();
        s.finish_named_sign_in("antigravity", "antigravity-client-work", code, cx)
            .expect("the demo waits for a code");
    });
    crate::test_support::wait_until(cx, &rt, &session, |s| phase(s) == Some(Phase::Added));
}
