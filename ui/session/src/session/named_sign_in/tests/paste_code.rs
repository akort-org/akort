//! Sign-ins that end with a code the user pastes.

use std::fmt::{self, Write as _};
use std::sync::Arc;

use akort_client::ClientError;
use akort_client::v1::{AccountLoginState as State, IssueCode};
use gpui::TestAppContext;
use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::span;

use super::host::{OPENED, Page, refused};
use super::{BLOCKER, FAILED, Phase, RefusedAt, failure, refusal};
use crate::session::named_sign_in::paste_code::{
    ASK_EVERY, LOGIN_LIMIT, RECEIPT_GRACE, SignInLink,
};

const PROVIDER: &str = "antigravity";
const ACCOUNT: &str = "antigravity-work";
const LINK: &str = "https://accounts.google.com/o/oauth2/auth?state=l1nk-secret";
const CODE: &str = "4/c0de-secret";
const NOT_FINISHED: &str = "The sign-in to Antigravity did not finish, so no account was added. Start again to get a new page.";

const TOO_OLD: &str =
    "This machine cannot finish a sign-in with a pasted code yet. Update Akort on it.";
const BAD_PAGE: &str = "This machine sent an unusable sign-in page.";

impl Page {
    fn tell(&self, state: State, link: &str) {
        let told = Ok((state, link.to_owned()));
        self.host.told.lock().push_back(told);
    }

    fn tell_error(&self, error: ClientError) {
        self.host.told.lock().push_back(Err(error));
    }

    fn launch(&self, cx: &mut TestAppContext) {
        self.start(cx, PROVIDER, OPENED);
        self.settle(cx);
    }

    fn tick(&self, cx: &mut TestAppContext) {
        cx.executor().advance_clock(ASK_EVERY);
        self.settle(cx);
    }

    /// A sign-in whose page is there.
    fn launch_to_code(&self, cx: &mut TestAppContext) {
        self.launch(cx);
        self.tell(State::AwaitingCode, LINK);
        self.tick(cx);
        assert_eq!(self.phase(cx), Phase::AwaitingCode);
    }

    fn finish(&self, cx: &mut TestAppContext, code: &str) -> Result<(), &'static str> {
        self.session.update(cx, |s, cx| {
            s.finish_named_sign_in(PROVIDER, ACCOUNT, code.to_owned(), cx)
        })
    }

    fn open_page(&self, cx: &mut TestAppContext) {
        self.session.update(cx, |s, cx| {
            s.open_sign_in_page(PROVIDER, ACCOUNT, cx);
        });
    }

    fn calls(&self) -> usize {
        self.host.codes.lock().len()
    }

    fn sent(&self) -> Vec<String> {
        self.host.codes.lock().iter().flatten().cloned().collect()
    }
}

#[gpui::test]
fn sign_in_with_a_pasted_code_adds_the_account(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch(cx);
    assert_eq!(page.phase(cx), Phase::Preparing);
    page.tick(cx);
    page.tell(State::AwaitingCode, "");
    page.tick(cx);
    assert_eq!(page.phase(cx), Phase::Preparing);
    page.tell(State::AwaitingCode, LINK);
    page.tick(cx);
    assert_eq!(page.phase(cx), Phase::AwaitingCode);
    assert_eq!(cx.opened_url(), None);
    page.open_page(cx);
    assert_eq!(cx.opened_url().as_deref(), Some(LINK));

    let asked = page.calls();
    page.tick(cx);
    assert_eq!(page.calls(), asked);
    page.tell(State::Finishing, "");
    assert_eq!(page.finish(cx, CODE), Ok(()));
    page.settle(cx);
    assert_eq!(page.phase(cx), Phase::Finishing);
    page.edit(cx, |snapshot| {
        let account = snapshot.accounts.values().next().expect("one").clone();
        Arc::make_mut(&mut snapshot.accounts).insert(ACCOUNT.to_owned(), account);
    });
    assert_eq!(page.phase(cx), Phase::Added);
}

#[gpui::test]
fn paste_code_is_trimmed_and_sent_once(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch_to_code(cx);
    page.tell(State::Finishing, "");
    assert_eq!(page.finish(cx, &format!("  {CODE}\n")), Ok(()));
    assert_eq!(page.phase(cx), Phase::Finishing);
    assert_eq!(page.finish(cx, CODE), Ok(()));
    page.settle(cx);
    assert_eq!(page.finish(cx, CODE), Ok(()));
    page.settle(cx);
    assert_eq!(page.sent(), [CODE]);
}

#[gpui::test]
fn paste_code_refused_here_keeps_the_sign_in(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch(cx);
    assert!(page.finish(cx, CODE).is_err());
    page.tell(State::AwaitingCode, LINK);
    page.tick(cx);
    let long = "a".repeat(2_049);
    for bad in ["", " \n", "one\ntwo", "a\tb", "cödé", long.as_str()] {
        assert!(page.finish(cx, bad).is_err(), "{bad:?}");
        assert_eq!(page.phase(cx), Phase::AwaitingCode);
    }
    page.settle(cx);
    assert!(page.sent().is_empty());
    let landing = format!("https://example.test/done?code={CODE}&scope=a%20b");
    assert_eq!(page.finish(cx, &landing), Ok(()));
    page.settle(cx);
    assert_eq!(page.sent(), [landing]);
}

#[gpui::test]
fn paste_code_refused_by_the_host_ends_the_sign_in(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    for (error, text) in [
        (ClientError::InvalidArgument(CODE.into()), NOT_FINISHED),
        (ClientError::IncompatibleProtocol(CODE.into()), TOO_OLD),
    ] {
        page.launch_to_code(cx);
        page.tell_error(error);
        assert_eq!(page.finish(cx, CODE), Ok(()));
        page.settle(cx);
        assert_eq!(page.phase(cx), failure(text));
        assert!(page.finish(cx, CODE).is_err());
    }
    assert_eq!(page.sent().len(), 2);
}

#[gpui::test]
fn paste_code_without_an_answer_waits_for_the_receipt(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch_to_code(cx);
    page.tell_error(ClientError::Transport("gone".into()));
    assert_eq!(page.finish(cx, CODE), Ok(()));
    page.settle(cx);
    page.tick(cx);
    assert_eq!(page.phase(cx), Phase::Finishing);
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
}

#[gpui::test]
fn sign_in_that_ended_without_a_receipt_fails_after_a_while(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch(cx);
    page.tell(State::Ended, "");
    page.tick(cx);
    assert_eq!(page.phase(cx), Phase::Preparing, "no code was sent");
    let asked = page.calls();
    page.tick(cx);
    assert_eq!(page.calls(), asked);
    cx.executor().advance_clock(RECEIPT_GRACE);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
}

#[gpui::test]
fn sign_in_blocker_wins_over_a_failure_without_a_reason(cx: &mut TestAppContext) {
    for receipt_first in [true, false] {
        for refused in [true, false] {
            let page = Page::open(cx);
            *page.host.blocker.lock() = BLOCKER;
            page.launch_to_code(cx);
            match refused {
                true => page.tell_error(ClientError::NotFound("gone".into())),
                false => page.tell(State::Ended, ""),
            }
            assert_eq!(page.finish(cx, CODE), Ok(()));
            if receipt_first {
                page.end(cx, 0, FAILED);
            }
            page.settle(cx);
            cx.executor().advance_clock(RECEIPT_GRACE);
            page.settle(cx);
            if !receipt_first {
                assert_eq!(page.phase(cx), failure(NOT_FINISHED));
                page.end(cx, 0, FAILED);
                page.settle(cx);
            }
            assert_eq!(page.phase(cx), failure(BLOCKER));
        }
    }
}

#[gpui::test]
fn sign_in_blocker_does_not_replace_a_specific_failure(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    *page.host.blocker.lock() = BLOCKER;
    page.launch(cx);
    page.tell(State::AwaitingCode, "http://a.test/");
    page.tick(cx);
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(BAD_PAGE));

    page.launch(cx);
    page.tell_error(ClientError::IncompatibleProtocol("old".into()));
    page.tick(cx);
    page.end(cx, 1, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(TOO_OLD));
}

#[gpui::test]
fn sign_in_that_ends_on_its_page_shows_no_check_of_a_code(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch_to_code(cx);
    // The session keeps its older snapshot, so only the store knows of the end.
    page.edit(cx, |_| {});
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
    assert!(page.finish(cx, CODE).is_err());
    assert!(page.sent().is_empty());
}

#[gpui::test]
fn sign_in_page_is_asked_for_only_while_it_can_come(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch(cx);
    page.tell_error(ClientError::Transport("gone".into()));
    page.tick(cx);
    page.tick(cx);
    assert_eq!((page.phase(cx), page.calls()), (Phase::Preparing, 2));
    page.session.update(cx, |s, cx| {
        s.dismiss_named_sign_in(PROVIDER, ACCOUNT, cx);
    });
    page.tick(cx);
    page.tick(cx);
    assert_eq!(page.calls(), 2);

    page.launch(cx);
    page.end(cx, 1, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
    page.tick(cx);
    assert_eq!(page.calls(), 2);

    page.launch(cx);
    cx.executor().advance_clock(LOGIN_LIMIT);
    page.settle(cx);
    assert_eq!(page.phase(cx), failure(NOT_FINISHED));
    let asked = page.calls();
    page.tick(cx);
    assert_eq!(page.calls(), asked);
}

#[gpui::test]
fn sign_in_started_again_ignores_the_older_one(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch_to_code(cx);
    page.tell_error(ClientError::NotFound("gone".into()));
    assert_eq!(page.finish(cx, CODE), Ok(()));
    page.launch(cx);
    assert_eq!(page.phase(cx), Phase::Preparing);
    page.end(cx, 0, FAILED);
    page.settle(cx);
    assert_eq!(page.phase(cx), Phase::Preparing);

    page.start(cx, PROVIDER, refused(IssueCode::GateBlocked));
    page.settle(cx);
    page.end(cx, 1, FAILED);
    page.settle(cx);
    let running = "A sign-in for Work is still running on this machine. It ends by itself within 10 minutes; then try again.";
    assert_eq!(page.phase(cx), refusal(RefusedAt::SignIn, running));
    page.session.read_with(cx, |s, _| {
        assert!(!s.named_sign_ins()[0].has_earlier_window());
    });
}

#[gpui::test]
fn sign_in_page_with_an_unusable_link_is_not_opened(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.launch(cx);
    page.tell(State::AwaitingCode, "http://accounts.google.com/");
    page.tick(cx);
    assert_eq!(page.phase(cx), failure(BAD_PAGE));
    page.open_page(cx);
    assert_eq!(cx.opened_url(), None);
}

#[test]
fn sign_in_links_are_https_with_a_plain_host() {
    let usable = |link: &str| SignInLink::parse(link.to_owned()).is_some();
    let of_length = |bytes: usize| format!("https://a.test/{}", "a".repeat(bytes - 15));
    for good in [LINK, "https://a.test", "https://a.test:8443?x=me@b.test"] {
        assert!(usable(good), "{good}");
    }
    assert!(usable(&of_length(4_096)) && !usable(&of_length(4_097)));
    for bad in [
        "",
        "https://",
        "https:///path",
        "https://./",
        "https://-/",
        "https://-a.test/",
        "https://a-.test/",
        "https://a..test/",
        "https://a.test:+443/",
        "https://a.test:0/",
        "https://a.test:/",
        "https://a.test:65536/",
        "https://:443/",
        "https://a.test:port/",
        "https://me@a.test/",
        "https://me:pw@a.test/",
        "https://a.test\\@b.test/",
        "https://a.test/a b",
        "https://a.test/\n",
        "file:///etc/passwd",
        "javascript:alert(1)",
    ] {
        assert!(!usable(bad), "{bad:?}");
    }
}

/// Writes every event and span with its fields to one text.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<String>>);

impl Visit for Log {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        writeln!(self.0.lock(), "{field}={value:?}").expect("a string");
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &span::Attributes<'_>) -> span::Id {
        span.record(&mut self.clone());
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, values: &span::Record<'_>) {
        values.record(&mut self.clone());
    }

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

#[gpui::test]
fn paste_code_and_link_are_never_logged_or_kept(cx: &mut TestAppContext) {
    let log = Log::default();
    // With only one subscriber, a test on another thread can switch a log line off for all of them.
    let _second = tracing::Dispatch::new(Log::default());
    let _logged = tracing::subscriber::set_default(log.clone());
    let page = Page::open(cx);
    let look = |cx: &TestAppContext| {
        let shown = page.session.read_with(cx, |s, _| {
            format!(
                "{:?} {:?} {:?} {:?} {:?} {:?} {:?}",
                s.named_sign_ins(),
                s.last_error,
                s.status_notice,
                s.toasts,
                s.composer_draft,
                s.snapshot.drafts,
                s.snapshot.receipts,
            )
        });
        for text in [shown, log.0.lock().clone()] {
            assert!(!text.contains("secret"), "{text}");
        }
    };
    let echo = || format!("{CODE} {LINK}");
    for answer in [
        ClientError::Transport(echo()),
        ClientError::InvalidArgument(echo()),
        ClientError::IncompatibleProtocol(echo()),
    ] {
        page.launch(cx);
        page.tell_error(ClientError::Transport(echo()));
        page.tick(cx);
        page.tell(State::AwaitingCode, LINK);
        page.tick(cx);
        assert_eq!(page.phase(cx), Phase::AwaitingCode);
        look(cx);
        let refused = page.finish(cx, &format!("{CODE}\n{CODE}"));
        assert!(!refused.expect_err("two lines").contains("secret"));
        page.tell_error(answer);
        assert_eq!(page.finish(cx, CODE), Ok(()));
        page.settle(cx);
        look(cx);
    }
    page.launch(cx);
    page.tell(State::AwaitingCode, "http://a.test/l1nk-secret");
    page.tick(cx);
    look(cx);
    let log = log.0.lock();
    for line in [
        "no sign-in page yet",
        "no answer to a pasted code",
        "its page is unusable",
    ] {
        assert!(log.contains(line), "{line} is missing in {log}");
    }
}

#[gpui::test]
fn paste_code_boards_wait_on_the_demo_host(cx: &mut TestAppContext) {
    let (rt, _store, session) = crate::test_support::shadow_session(cx);
    session.update(cx, |s, cx| {
        for view in [
            "w2-onboarding-connect-paste-code",
            "settings-add-account-paste-code",
        ] {
            s.apply_initial_view(view).expect("a known view");
            let [shown] = s.named_sign_ins() else {
                panic!("one sign-in on {view}");
            };
            assert!(shown.is_for(PROVIDER, ACCOUNT));
            assert_eq!(s.named_sign_in_phase(shown), Phase::AwaitingCode);
        }
        for (view, left) in [
            ("w2-onboarding-connect-paste-code", 1),
            ("w2-onboarding-connect", 0),
            ("w2-onboarding-connect-paste-code", 1),
        ] {
            s.apply_initial_view(view).expect("a known view");
            assert_eq!(s.named_sign_ins().len(), left, "it goes with its board");
        }
        let taken = s.finish_named_sign_in(PROVIDER, ACCOUNT, CODE.to_owned(), cx);
        assert_eq!(taken, Ok(()), "the host waits for it");
    });
    crate::test_support::wait_until(cx, &rt, &session, |s| {
        s.named_sign_in_phase(&s.named_sign_ins()[0]) == Phase::Added
    });
}
