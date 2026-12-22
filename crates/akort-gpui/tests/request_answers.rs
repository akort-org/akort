//! An answer leaves its form only when the backend accepts it, and is sent once.

#[path = "chat_ux_trio/harness.rs"]
#[allow(dead_code)]
mod harness;
#[path = "composer_receipts/refusing_client.rs"]
#[allow(dead_code)]
mod refusing_client;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::shadow::atlas::REQUEST_REFRESH;
use akort_gpui::session::{DesktopSession, ManagementView, PanelTab};
use akort_gpui::text_input::{self, TextInputConfig};
use gpui::{Modifiers, TestAppContext};

use harness::*;

struct Form {
    h: Harness,
    faults: Arc<refusing_client::Faults>,
}

fn selector(kind: &str) -> &'static str {
    Box::leak(format!("{kind}-{REQUEST_REFRESH}").into_boxed_str())
}

fn open(s: &DesktopSession) -> bool {
    s.snapshot.requests[REQUEST_REFRESH].resolution.is_none()
}

impl Form {
    fn open(cx: &mut TestAppContext) -> Self {
        let faults = Arc::new(refusing_client::Faults::default());
        let shared = faults.clone();
        let mut h = open_harness_with(cx, |inner| {
            Arc::new(refusing_client::RefusingClient {
                inner,
                faults: shared,
            })
        });
        h.session
            .update(&mut h.vcx, |s, cx| s.set_tab(PanelTab::NeedsYou, cx));
        h.vcx.run_until_parked();
        Self { h, faults }
    }

    fn shows(&mut self, kind: &str) -> bool {
        self.h.vcx.debug_bounds(selector(kind)).is_some()
    }

    fn click(&mut self, kind: &str) {
        let bounds = self.h.vcx.debug_bounds(selector(kind)).expect(kind);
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
        self.h.vcx.update(|_, cx| {
            let config = TextInputConfig::single_line("Type a custom answer…");
            text_input::input_for(selector("needs-you-answer"), config, cx)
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
            .read_with(&self.h.vcx, |s, _| s.is_answering(REQUEST_REFRESH))
    }

    fn error_toasts(&self) -> usize {
        self.h.session.read_with(&self.h.vcx, |s, _| {
            let refused = |title: &str| title.starts_with("answer:");
            s.toasts.iter().filter(|t| refused(&t.title)).count()
        })
    }

    fn settle(&mut self) {
        pump_until(&mut self.h, |s| !s.is_answering(REQUEST_REFRESH));
    }
}

#[gpui::test]
fn a_refused_custom_answer_keeps_its_text_and_says_why(cx: &mut TestAppContext) {
    let mut form = Form::open(cx);
    form.type_answer("Every minute");
    form.faults.refuse_next_answer.store(true, Ordering::SeqCst);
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
    form.faults
        .refuse_next_answer
        .store(refused, Ordering::SeqCst);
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
    form.faults.refuse_next_answer.store(true, Ordering::SeqCst);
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
