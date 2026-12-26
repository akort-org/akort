//! What the daemon refuses comes back to where it was typed, with the daemon's own words.

use std::sync::Arc;

use akort_client::shadow::atlas::AGENT_PR_WATCH;
use akort_gpui::session::ToastKind;
use akort_gpui::v1;
use akort_gpui::views::home::{composer_error, composer_input};
use gpui::{Modifiers, TestAppContext};

use crate::harness::*;
use crate::refusing_client::{Fault, Faults, RefusingClient};

const TEXT: &str = "Fix the login page";
const REASON: &str = "No connected account can run this thread. Connect an account in Settings or pick a model, then send again.";

fn no_route() -> Fault {
    Fault::Reject(Box::new(v1::Issue {
        code: Some(v1::IssueCode::GateBlocked as i32),
        provider: Some(v1::ProviderError {
            reason_code: REASON.to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    }))
}

fn open(cx: &mut TestAppContext) -> (Harness, Arc<Faults>) {
    let faults = Arc::new(Faults::default());
    let shared = faults.clone();
    let h = open_harness_with(cx, |inner| {
        Arc::new(RefusingClient {
            inner,
            faults: shared,
        })
    });
    (h, faults)
}

/// The last toast is an error that says only what the daemon wrote.
fn assert_reason_shown(h: &Harness) {
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error.as_deref(), Some(REASON));
        let toast = s.toasts.last().expect("a toast");
        assert_eq!(
            (toast.kind, toast.title.as_ref()),
            (ToastKind::Error, REASON)
        );
    });
}

#[gpui::test]
fn a_refused_new_thread_keeps_its_prompt_and_shows_the_reason(cx: &mut TestAppContext) {
    let (mut h, faults) = open(cx);
    let missions = h
        .session
        .read_with(&h.vcx, |s, _| s.snapshot.missions.len());
    h.session.update(&mut h.vcx, |s, cx| s.open_home(cx));
    h.vcx.run_until_parked();
    let field = h.vcx.debug_bounds("home-composer-field");
    h.vcx
        .simulate_click(field.expect("home").center(), Modifiers::none());
    h.vcx.simulate_input(TEXT);
    faults.next_create.lock().unwrap().push_back(no_route());
    h.vcx.simulate_keystrokes("enter");
    pump_until(&mut h, |s| {
        !s.new_thread_submitting && s.last_error.is_some()
    });

    assert!(faults.next_create.lock().unwrap().is_empty());
    let typed = h
        .vcx
        .update(|_, cx| composer_input(cx).read(cx).text().to_owned());
    assert_eq!(typed, TEXT);
    assert_reason_shown(&h);
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(composer_error(cx).as_deref(), Some(REASON));
        assert_eq!(s.snapshot.missions.len(), missions);
    });
}

#[gpui::test]
fn a_refused_send_returns_to_the_composer_and_shows_the_reason(cx: &mut TestAppContext) {
    let (mut h, faults) = open(cx);
    let tid = open_inline(&mut h, AGENT_PR_WATCH).thread_id;
    pump_until(&mut h, |s| s.is_active_transcript_ready());
    focus_inline(&mut h, &tid);
    faults.next.lock().unwrap().push_back(no_route());
    h.vcx.simulate_input(TEXT);
    h.vcx.simulate_keystrokes("enter");
    assert_eq!(draft(&h, &tid), "");
    pump_until(&mut h, |s| s.last_error.is_some());

    assert_eq!(draft(&h, &tid), TEXT);
    assert_reason_shown(&h);
    let outgoing = h
        .session
        .read_with(&h.vcx, |s, _| s.outgoing_in(&tid).count());
    assert_eq!(outgoing, 0);
}
