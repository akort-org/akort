//! New sign-ins to an account that is there already.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_client::v1::{AccountLoginState as State, IssueCode, ReceiptPhase};
use gpui::TestAppContext;

use super::host::{OPENED, Page, refused};
use super::{BLOCKER, FAILED, Phase, RefusedAt, failure, refusal};
use crate::session::named_sign_in::paste_code::ASK_EVERY;
use crate::v1;

const PROVIDER: &str = "antigravity";
const ACCOUNT: &str = "antigravity-old";
const LINK: &str = "https://accounts.google.com/o/oauth2/auth?state=l1nk-secret";
const CODE: &str = "4/c0de-secret";
const NOT_FINISHED: &str = "The sign-in to Antigravity did not finish. Start again to get a new page. The account Old is still here.";

fn source_ref(id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "account_sources".into(),
        id: id.into(),
        ..Default::default()
    })
}

fn add_source(snapshot: &mut StoreSnapshot, id: &str, label: &str) {
    let source = v1::AccountSource {
        r#ref: source_ref(id),
        label: label.to_owned(),
        harness_key: PROVIDER.to_owned(),
        ..Default::default()
    };
    Arc::make_mut(&mut snapshot.account_sources).insert(id.to_owned(), source);
}

impl Page {
    fn renewal(&self, cx: &TestAppContext) -> Phase {
        self.session.read_with(cx, |s, _| {
            assert!(s.named_sign_ins().is_empty(), "it is for no new account");
            let [renewal] = s.renewals() else {
                panic!("one renewal, not {:?}", s.renewals());
            };
            assert!(renewal.is_for(PROVIDER, ACCOUNT));
            s.named_sign_in_phase(renewal)
        })
    }

    /// Renews the account "Old", which exists, and brings it to its code.
    fn renew(&self, cx: &mut TestAppContext, answer: super::host::Ended) {
        self.host.answers.lock().push_back(answer);
        self.session.update(cx, |s, cx| {
            let mut snapshot = (*s.snapshot).clone();
            let account = snapshot.accounts.values().next().expect("one").clone();
            Arc::make_mut(&mut snapshot.accounts).insert(ACCOUNT.to_owned(), account);
            add_source(&mut snapshot, ACCOUNT, "Old");
            s.snapshot = Arc::new(snapshot);
            assert!(s.start_renewal(PROVIDER, ACCOUNT, cx));
        });
        self.settle(cx);
    }

    fn dismiss(&self, cx: &mut TestAppContext) {
        self.session.update(cx, |s, cx| {
            s.dismiss_named_sign_in(PROVIDER, ACCOUNT, cx);
            assert!(s.renewals().is_empty());
        });
    }

    fn renew_to_code(&self, cx: &mut TestAppContext) {
        self.renew(cx, OPENED);
        assert_eq!(
            self.renewal(cx),
            Phase::Preparing,
            "the account proves nothing"
        );
        let told = Ok((State::AwaitingCode, LINK.to_owned()));
        self.host.told.lock().push_back(told);
        cx.executor().advance_clock(ASK_EVERY);
        self.settle(cx);
        assert_eq!(self.renewal(cx), Phase::AwaitingCode);
    }

    fn send_code(&self, cx: &mut TestAppContext) {
        let told = Ok((State::Finishing, String::new()));
        self.host.told.lock().push_back(told);
        self.session.update(cx, |s, cx| {
            let taken = s.finish_named_sign_in(PROVIDER, ACCOUNT, CODE.to_owned(), cx);
            assert_eq!(taken, Ok(()));
        });
        self.settle(cx);
        assert_eq!(self.renewal(cx), Phase::Finishing);
    }

    /// The session sees the renewal's receipt settled like this.
    fn settled_as(
        &self,
        cx: &mut TestAppContext,
        phase: ReceiptPhase,
        code: Option<IssueCode>,
        other: Option<&str>,
    ) -> Phase {
        let request = self.session.read_with(cx, |s, _| {
            let super::super::Attempt::Open(opened) = &s.renewals()[0].attempt else {
                panic!("it is open");
            };
            opened.request_id.clone()
        });
        self.edit(cx, |snapshot| {
            add_source(snapshot, "antigravity-other", "Other");
            let receipt = v1::Receipt {
                client_request_id: request.clone(),
                phase: Some(phase as i32),
                result: source_ref(ACCOUNT).filter(|_| code.is_none()),
                issue: code.map(|code| v1::Issue {
                    code: Some(code as i32),
                    blockers: other.and_then(source_ref),
                    ..Default::default()
                }),
                ..Default::default()
            };
            Arc::make_mut(&mut snapshot.receipts).insert(request, receipt);
        });
        self.renewal(cx)
    }
}

#[gpui::test]
fn a_renewal_ends_with_its_receipt(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.renew_to_code(cx);
    let shown = page
        .session
        .read_with(cx, |s, _| format!("{:?}", s.renewals()));
    assert!(!shown.contains("l1nk"), "{shown}");
    page.send_code(cx);
    let shown = page
        .session
        .read_with(cx, |s, _| format!("{:?}", s.renewals()));
    assert!(!shown.contains("c0de"), "{shown}");
    let ended = page.settled_as(cx, ReceiptPhase::Completed, None, None);
    assert_eq!(ended, Phase::Added);
}

#[gpui::test]
fn a_failed_renewal_says_that_the_account_is_still_there(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.renew_to_code(cx);
    page.send_code(cx);
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.renewal(cx), failure(NOT_FINISHED));

    *page.host.blocker.lock() = BLOCKER;
    page.renew(cx, refused(IssueCode::Unsupported));
    let text = format!("{BLOCKER} The account Old is still here.");
    assert_eq!(page.renewal(cx), refusal(RefusedAt::Machine, &text));
}

#[gpui::test]
fn a_renewal_with_the_wrong_login_says_that_the_account_was_turned_off(cx: &mut TestAppContext) {
    for (code, other, expected) in [
        (
            IssueCode::GateBlocked,
            Some("antigravity-other"),
            Phase::AlreadyConnected {
                label: "Other".to_owned(),
            },
        ),
        (
            IssueCode::InvalidArgument,
            None,
            failure(
                "The sign-in saved the logins of two different people. The account Old was turned off. Sign in again with the right person, then turn it on.",
            ),
        ),
    ] {
        let page = Page::open(cx);
        page.renew_to_code(cx);
        page.send_code(cx);
        let ended = page.settled_as(cx, ReceiptPhase::Rejected, Some(code), other);
        assert_eq!(ended, expected);
    }
}

#[gpui::test]
fn only_a_provider_with_a_pasted_code_is_renewed_here(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.session.update(cx, |s, cx| {
        assert!(!s.start_renewal("codex", "codex-work", cx));
        assert!(s.renewals().is_empty());
    });
}

/// The host turned the account off, which only a new listing shows.
#[gpui::test]
fn a_refused_renewal_is_read_again_even_after_its_dismissal(cx: &mut TestAppContext) {
    let refusals = [
        (IssueCode::GateBlocked, source_ref("antigravity-other")),
        (IssueCode::InvalidArgument, None),
    ];
    for (code, blockers) in refusals {
        for dismissed_at in ["never", "start", "code"] {
            let page = Page::open(cx);
            if dismissed_at == "start" {
                let (release, held) = tokio::sync::oneshot::channel();
                page.hold_answer(held);
                page.renew(cx, OPENED);
                page.dismiss(cx);
                release.send(()).expect("still asked");
                page.settle(cx);
            } else {
                page.renew_to_code(cx);
                page.send_code(cx);
            }
            if dismissed_at == "code" {
                page.dismiss(cx);
            }
            let before = page.listings();
            let refused = v1::Receipt {
                client_request_id: page.request_id(0),
                phase: Some(ReceiptPhase::Rejected as i32),
                issue: Some(v1::Issue {
                    code: Some(code as i32),
                    blockers: blockers.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            page.deliver(cx, refused);
            page.settle(cx);
            assert_eq!(page.listings(), before + 1, "{code:?}, {dismissed_at}");
        }
    }
}
