//! The shared parts behave the same on every page that uses them.

use gpui::{Entity, Render, TestAppContext};

use super::super::test_support::Harness;
use super::*;
use crate::session::SettingsPage;

/// One page body made of the parts under test, inside the real session.
struct Page(Entity<DesktopSession>);

fn anchor() -> SettingsAnchor {
    SettingsAnchor::Section("advanced")
}

impl Render for Page {
    fn render(&mut self, _: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.0.update(cx, |session, cx| {
            open_at_anchor(session, &anchor(), "parts-advanced", cx);
            let menu = select(
                session,
                "parts-select",
                session.backend_label.clone(),
                ["One", "Two"].map(|label| (label.into(), label)),
                |s, picked, _| s.backend_label = picked.to_owned(),
                0.0,
                cx,
            );
            let more = disclosure_row("parts-advanced", "Advanced", None, "Off", 0.0, cx, |_| {
                div()
                    .debug_selector(|| "parts-advanced-body".to_owned())
                    .h(px(20.0))
            });
            col().child(menu).child(more)
        })
    }
}

fn open(cx: &mut TestAppContext) -> Harness {
    let mut h = Harness::open(cx, true);
    let session = h.session.clone();
    let (_, vcx) = cx.add_window_view(|_, cx| {
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        Page(session)
    });
    h.vcx = vcx.clone();
    h.vcx.run_until_parked();
    h
}

#[gpui::test]
fn a_menu_opens_picks_and_closes_on_an_outside_press(cx: &mut TestAppContext) {
    let mut h = open(cx);
    assert!(!h.shows("parts-select-menu"));
    h.click("parts-select");
    assert!(h.shows("parts-select-menu"));
    h.click("parts-select-option-1");
    assert!(!h.shows("parts-select-menu"));
    h.session
        .read_with(&h.vcx, |s, _| assert_eq!(s.backend_label, "Two"));

    h.click("parts-select");
    assert!(h.shows("parts-select-menu"));
    h.click("parts-select");
    assert!(!h.shows("parts-select-menu"), "its own button closes it");

    h.click("parts-select");
    h.vcx.simulate_click(
        gpui::point(px(600.0), px(600.0)),
        gpui::Modifiers::default(),
    );
    h.vcx.run_until_parked();
    assert!(!h.shows("parts-select-menu"));
}

#[gpui::test]
fn a_deep_link_opens_a_section_once_and_lets_the_owner_close_it(cx: &mut TestAppContext) {
    let mut h = open(cx);
    assert!(!h.shows("parts-advanced-body"));
    let visit = |h: &mut Harness| {
        h.session.update(&mut h.vcx, |s, cx| {
            s.open_settings_at(SettingsPage::App, anchor(), cx);
        });
        h.vcx.run_until_parked();
    };
    visit(&mut h);
    assert!(h.shows("parts-advanced-body"));
    h.click("parts-advanced");
    assert!(!h.shows("parts-advanced-body"), "it stays closed");
    visit(&mut h);
    assert!(h.shows("parts-advanced-body"), "the next link opens it");
}
