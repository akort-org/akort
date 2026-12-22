//! An answer leaves its form only when the backend accepts it, and is sent once.

#[path = "chat_ux_trio/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "composer_receipts/refusing_client.rs"]
#[allow(dead_code)]
mod refusing_client;

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{REQUEST_REFRESH, REQUEST_SNAPSHOTS};
use akort_gpui::session::{DesktopSession, ManagementView, PanelTab};
use akort_gpui::text_input::{self, TextInputConfig};
use akort_gpui::v1::{self, ApprovalDecision};
use gpui::{Modifiers, TestAppContext};
use tokio::sync::oneshot;

use harness::*;
use refusing_client::{Fault, Faults, RefusingClient};

struct Form {
    h: Harness,
    faults: Arc<Faults>,
    request: &'static str,
}

fn open(s: &DesktopSession) -> bool {
    s.snapshot.requests[REQUEST_REFRESH].resolution.is_none()
}

impl Form {
    fn open(cx: &mut TestAppContext) -> Self {
        Self::open_for(cx, REQUEST_REFRESH)
    }

    fn open_for(cx: &mut TestAppContext, request: &'static str) -> Self {
        let faults = Arc::new(Faults::default());
        let shared = faults.clone();
        let mut h = open_harness_with(cx, |inner| {
            Arc::new(RefusingClient {
                inner,
                faults: shared,
            })
        });
        h.session
            .update(&mut h.vcx, |s, cx| s.set_tab(PanelTab::NeedsYou, cx));
        h.vcx.run_until_parked();
        Self { h, faults, request }
    }

    fn plan(&self, fault: Fault) {
        self.faults.next_answer.lock().unwrap().push_back(fault);
    }

    fn selector(&self, kind: &str) -> &'static str {
        Box::leak(format!("{kind}-{}", self.request).into_boxed_str())
    }

    fn shows(&mut self, kind: &str) -> bool {
        self.h.vcx.debug_bounds(self.selector(kind)).is_some()
    }

    fn click(&mut self, kind: &str) {
        let selector = self.selector(kind);
        let bounds = self.h.vcx.debug_bounds(selector).expect(kind);
        self.h
            .vcx
            .simulate_click(bounds.center(), Modifiers::none());
        self.h.vcx.run_until_parked();
    }

    fn type_answer(&mut self, text: &str) {
        self.click("decision-custom");
        self.h.vcx.simulate_input(text);
    }

    fn text(&mut self) -> String {
        let key = self.selector("needs-you-answer");
        self.h.vcx.update(|_, cx| {
            let config = TextInputConfig::single_line("Type a custom answer…");
            text_input::input_for(key, config, cx)
                .read(cx)
                .text()
                .to_owned()
        })
    }

    fn sent(&self) -> u64 {
        self.h.session.read_with(&self.h.vcx, |s, _| {
            let shadow = s.shadow.as_ref().expect("shadow controls");
            shadow.dispatch_count("answer_request")
        })
    }

    fn answering(&self) -> bool {
        self.h
            .session
            .read_with(&self.h.vcx, |s, _| s.is_answering(self.request))
    }

    fn error_toasts(&self) -> usize {
        self.h.session.read_with(&self.h.vcx, |s, _| {
            let refused = |title: &str| title.starts_with("answer:");
            s.toasts.iter().filter(|t| refused(&t.title)).count()
        })
    }

    fn settle(&mut self) {
        let request = self.request;
        pump_until(&mut self.h, |s| !s.is_answering(request));
        self.pump();
    }

    /// Lets everything already on its way arrive, the original receipt included.
    fn pump(&mut self) {
        for _ in 0..5 {
            pump_once(&self.h);
            self.h.vcx.run_until_parked();
        }
    }

    fn wait_past_the_deadline(&mut self) {
        self.pump();
        self.h.vcx.executor().advance_clock(Duration::from_secs(61));
        self.h.vcx.run_until_parked();
    }

    fn answer(&mut self, decision: ApprovalDecision) {
        let request = self.request;
        self.h.session.update(&mut self.h.vcx, |s, cx| {
            let answer = v1::request_answer::Answer::Approval(decision as i32);
            let answer = v1::RequestAnswer {
                answer: Some(answer),
            };
            s.answer_request(request, answer, cx);
        });
        self.h.vcx.run_until_parked();
    }

    fn told(&self, title: &str) -> bool {
        self.h.session.read_with(&self.h.vcx, |s, _| {
            s.toasts.iter().any(|t| t.title == title)
        })
    }
}

#[gpui::test]
fn a_refused_custom_answer_keeps_its_text_and_says_why(cx: &mut TestAppContext) {
    let mut form = Form::open(cx);
    form.type_answer("Every minute");
    form.plan(Fault::Reject);
    form.h.vcx.simulate_keystrokes("enter");
    assert!(form.answering());
    assert_eq!(form.text(), "Every minute", "kept while waiting");
    assert!(form.shows("request-sending"));
    form.settle();
    assert_eq!(form.text(), "Every minute");
    assert!(form.shows("inbox-card") && form.shows("request-error"));
    assert_eq!(form.error_toasts(), 1);
    assert_eq!(form.sent(), 0);

    form.h.vcx.simulate_keystrokes("enter");
    assert!(!form.shows("request-error"), "a retry clears the error");
    form.settle();
    assert_eq!(form.sent(), 1);
    assert_eq!(form.text(), "", "an accepted answer leaves the form");
    assert!(!form.h.session.read_with(&form.h.vcx, |s, _| open(s)));
}

#[gpui::test]
fn a_second_submit_waits_for_the_first(cx: &mut TestAppContext) {
    let mut form = Form::open(cx);
    form.type_answer("Every minute");
    form.h.vcx.simulate_keystrokes("enter enter ctrl-enter");
    form.settle();
    assert_eq!(form.sent(), 1);
    assert_eq!(form.error_toasts(), 0);
}

#[gpui::test]
fn an_edit_made_while_waiting_survives_a_refusal(cx: &mut TestAppContext) {
    edit_while_waiting(cx, true);
}

#[gpui::test]
fn an_edit_made_while_waiting_survives_an_acceptance(cx: &mut TestAppContext) {
    edit_while_waiting(cx, false);
}

fn edit_while_waiting(cx: &mut TestAppContext, refused: bool) {
    let mut form = Form::open(cx);
    form.type_answer("Every minute");
    if refused {
        form.plan(Fault::Reject);
    }
    form.h.vcx.simulate_keystrokes("enter");
    form.h.vcx.simulate_input(" or so");
    form.settle();
    assert_eq!(
        form.h.session.read_with(&form.h.vcx, |s, _| open(s)),
        refused
    );
    assert_eq!(form.text(), "Every minute or so");
}

#[gpui::test]
fn the_recommended_answer_on_home_is_sent_once_and_shows_a_refusal(cx: &mut TestAppContext) {
    let mut form = Form::open(cx);
    form.h.session.update(&mut form.h.vcx, |s, cx| {
        s.open_management(Some(ManagementView::Home), cx);
    });
    form.h.vcx.run_until_parked();
    form.plan(Fault::Reject);
    form.click("home-answer");
    assert!(form.shows("home-sending") && !form.shows("home-answer"));
    form.settle();
    assert!(form.shows("request-error") && form.shows("home-answer"));
    assert_eq!(form.error_toasts(), 1);

    form.click("home-answer");
    form.click("home-sending");
    form.settle();
    assert_eq!(form.sent(), 1);
    assert!(!form.h.session.read_with(&form.h.vcx, |s, _| open(s)));
}

#[gpui::test]
fn a_late_allow_stands_and_no_deny_can_follow_it(cx: &mut TestAppContext) {
    let mut form = Form::open_for(cx, REQUEST_SNAPSHOTS);
    let (release, held) = oneshot::channel();
    form.plan(Fault::HoldRequest(held));
    form.click("inbox-card");
    form.h.vcx.simulate_keystrokes("ctrl-enter");
    assert!(form.answering() && !form.shows("request-no-reply"));
    form.wait_past_the_deadline();
    assert!(form.shows("request-no-reply") && form.shows("request-sending"));
    assert!(!form.shows("request-error"), "a deadline is not a refusal");
    assert_eq!(form.error_toasts(), 0);

    form.answer(ApprovalDecision::Deny);
    form.h.vcx.simulate_keystrokes("ctrl-enter");
    release.send(()).expect("the answer is still in flight");
    form.settle();
    assert_eq!(form.sent(), 1);
    assert!(form.shows("request-outcome") && !form.shows("inbox-card"));
    assert!(form.told("Allowed"));
}

#[gpui::test]
fn a_resolved_request_settles_an_answer_without_a_receipt(cx: &mut TestAppContext) {
    let mut form = Form::open_for(cx, REQUEST_SNAPSHOTS);
    let (_never, held) = oneshot::channel();
    form.plan(Fault::HoldReply(held));
    form.answer(ApprovalDecision::Deny);
    form.settle();
    assert!(!form.shows("inbox-card"));
    assert_eq!((form.sent(), form.error_toasts()), (1, 0));
}

#[gpui::test]
fn a_lost_answer_can_be_sent_again_once_the_request_is_seen_open(cx: &mut TestAppContext) {
    let mut form = Form::open_for(cx, REQUEST_SNAPSHOTS);
    form.plan(Fault::LoseRequest);
    form.answer(ApprovalDecision::Deny);
    form.settle();
    assert_eq!(form.sent(), 0);
    assert!(form.shows("request-still-open") && !form.shows("request-error"));
    assert_eq!(form.error_toasts(), 0);

    form.click("request-send-again");
    form.settle();
    assert_eq!(form.sent(), 1);
    assert!(!form.shows("inbox-card"));
    let recorded = form.h.session.read_with(&form.h.vcx, |s, _| {
        let resolution = s.snapshot.requests[REQUEST_SNAPSHOTS].resolution.clone();
        resolution.and_then(|r| r.answer).and_then(|a| a.answer)
    });
    let denied = v1::request_answer::Answer::Approval(ApprovalDecision::Deny as i32);
    assert_eq!(recorded, Some(denied));
}

#[gpui::test]
fn another_answer_recorded_first_is_reported_as_it_is(cx: &mut TestAppContext) {
    let mut form = Form::open_for(cx, REQUEST_SNAPSHOTS);
    let (_never, held) = oneshot::channel();
    form.plan(Fault::HoldRequest(held));
    form.answer(ApprovalDecision::AllowOnce);
    form.pump();
    let elsewhere = form.h.session.read_with(&form.h.vcx, |s, _| {
        let answer = v1::request_answer::Answer::Approval(ApprovalDecision::Deny as i32);
        let answer = v1::RequestAnswer {
            answer: Some(answer),
        };
        s.store.answer_request(REQUEST_SNAPSHOTS, answer)
    });
    form.h.rt.block_on(elsewhere).expect("denied elsewhere");
    form.settle();
    assert!(form.told("Denied") && form.shows("request-outcome"));
}
