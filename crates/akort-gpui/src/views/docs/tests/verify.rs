//! "Mark as checked" without a proven commit: the user supplies it.

use std::sync::Arc;

use gpui::{Entity, IntoElement, Modifiers, Render, TestAppContext, VisualTestContext, Window};

use super::super::*;
use super::actions::{drain, open};

const PREVIOUS: &str = "1122334";
const TYPED: &str = "0a1B2c3d4e5f60718293a4b5c6d7e8f901234567";

struct CheckHost(Entity<DesktopSession>);

impl Render for CheckHost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entry = DocSubsystemEntry::from(&v1::DocMeta {
            id: "doc-core".to_owned(),
            stale: true,
            last_verified_commit: PREVIOUS.to_owned(),
            ..Default::default()
        });
        self.0.update(cx, |s, cx| {
            let action = verify::render_action(s, &entry, "proj-check", 0.0, cx);
            let form = verify::render_form(s, &entry, "proj-check", 0.0, cx);
            col(0.0).size_full().child(action).children(form)
        })
    }
}

fn redraw(host: &Entity<CheckHost>, vcx: &mut VisualTestContext) {
    host.update(vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
}

fn click(host: &Entity<CheckHost>, vcx: &mut VisualTestContext, selector: &'static str) {
    redraw(host, vcx);
    let bounds = vcx.debug_bounds(selector).expect(selector);
    vcx.simulate_click(bounds.center(), Modifiers::default());
    redraw(host, vcx);
}

#[gpui::test]
fn an_unproven_commit_is_asked_for_and_sent_as_typed(cx: &mut TestAppContext) {
    let (rt, state, session) = open(cx);
    let (host, vcx) = cx.add_window_view(|_, _| CheckHost(session.clone()));
    let mut vcx = vcx.clone();
    let input = session.update(&mut vcx, |_, cx| verify::commit_input(cx));
    let text = |vcx: &VisualTestContext| input.read_with(vcx, |i, _| i.text().to_owned());
    let type_commit = |vcx: &mut VisualTestContext, commit: &str| {
        input.update(vcx, |i, cx| i.sync_external("", cx));
        vcx.update(|window, cx| input.update(cx, |i, cx| i.focus(window, cx)));
        vcx.simulate_input(commit);
        redraw(&host, vcx);
    };

    click(&host, &mut vcx, "docs-verify");
    assert_eq!(text(&vcx), "", "never prefilled");
    assert!(vcx.debug_bounds("docs-verify").is_none());
    assert!(vcx.debug_bounds("docs-check-error").is_none());

    for invalid in ["", "abc", "HEAD~1", "main", &"a".repeat(65)] {
        type_commit(&mut vcx, invalid);
        click(&host, &mut vcx, "docs-check-blocked");
        session.update(&mut vcx, verify::submit);
        assert!(vcx.debug_bounds("docs-check-confirm").is_none());
    }
    drain(&rt, &vcx);
    assert!(
        state.lock().verified.is_empty(),
        "invalid input sends nothing"
    );

    let gate = Arc::new(tokio::sync::Notify::new());
    state.lock().verify_gate = Some(gate.clone());
    state.lock().verify_failure = Some("unknown commit".to_owned());
    type_commit(&mut vcx, TYPED);
    click(&host, &mut vcx, "docs-check-confirm");
    session.update(&mut vcx, verify::submit);
    drain(&rt, &vcx);
    let sent = ("doc-core".to_owned(), TYPED.to_owned());
    assert_eq!(
        state.lock().verified,
        std::slice::from_ref(&sent),
        "one submit in flight"
    );

    gate.notify_one();
    drain(&rt, &vcx);
    redraw(&host, &mut vcx);
    assert_eq!(text(&vcx), TYPED, "a refusal keeps the text");
    assert!(vcx.debug_bounds("docs-check-error").is_some());

    state.lock().verify_gate = None;
    state.lock().verify_failure = None;
    click(&host, &mut vcx, "docs-check-confirm");
    drain(&rt, &vcx);
    redraw(&host, &mut vcx);
    assert_eq!(state.lock().verified, [sent.clone(), sent]);
    assert!(vcx.debug_bounds("docs-check-confirm").is_none(), "closed");

    click(&host, &mut vcx, "docs-verify");
    assert_eq!(text(&vcx), "", "reopens empty");
    click(&host, &mut vcx, "docs-check-cancel");
    assert!(vcx.debug_bounds("docs-verify").is_some());
}
