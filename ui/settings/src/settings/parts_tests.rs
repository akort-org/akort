//! The shared parts behave the same on every page that uses them.

use gpui::{Entity, Render, TestAppContext};

use super::super::test_support::Harness;
use super::*;
use akort_ui_kit::form::field;
use akort_ui_kit::text_input::{TextInputConfig, input_for};
use akort_ui_session::session::SettingsPage;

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
            let blocked = session.backend_label == "Two";
            let bar = save_bar(
                "parts-bar",
                SaveState {
                    dirty: true,
                    blocked: blocked.then(|| "Enter a name first.".into()),
                    ..Default::default()
                },
                |s, _| s.backend_label = "Discarded".to_owned(),
                |s, _| s.backend_label = "Saved".to_owned(),
                0.0,
                cx,
            );
            let input = input_for("parts-field", TextInputConfig::single_line("Name"), cx);
            let field = field("Name", input, 0.0)
                .flex_none()
                .debug_selector(|| "parts-field".to_owned());
            col().child(menu).child(more).child(field).children(bar)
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

#[gpui::test]
fn a_blocked_save_does_nothing_and_discard_still_works(cx: &mut TestAppContext) {
    let mut h = open(cx);
    let label = |h: &Harness| h.session.read_with(&h.vcx, |s, _| s.backend_label.clone());
    let block = |h: &mut Harness| {
        h.session.update(&mut h.vcx, |s, cx| {
            s.backend_label = "Two".to_owned();
            cx.notify();
        });
        h.vcx.run_until_parked();
    };
    block(&mut h);
    h.click("parts-bar-save");
    assert_eq!(label(&h), "Two", "nothing was saved");
    assert!(!h.shows("tooltip:Enter a name first."));
    let save = h.vcx.debug_bounds("parts-bar-save").expect("Save");
    h.vcx
        .simulate_mouse_move(save.center(), None, gpui::Modifiers::default());
    h.vcx
        .executor()
        .advance_clock(std::time::Duration::from_secs(1));
    h.vcx.run_until_parked();
    assert!(h.shows("tooltip:Enter a name first."));
    h.click("parts-bar-discard");
    assert_eq!(label(&h), "Discarded");
    h.click("parts-bar-save");
    assert_eq!(label(&h), "Saved", "it saves once nothing blocks it");
}

#[gpui::test]
fn a_press_on_the_padding_of_a_field_focuses_it(cx: &mut TestAppContext) {
    let mut h = open(cx);
    let field = h.vcx.debug_bounds("parts-field").expect("the field");
    let padding = field.bottom_left() + gpui::point(px(4.0), px(-4.0));
    h.vcx.simulate_click(padding, gpui::Modifiers::default());
    h.vcx.simulate_input("Work");
    h.vcx.run_until_parked();
    let text = h.vcx.update(|_, cx| {
        let input = input_for("parts-field", TextInputConfig::single_line("Name"), cx);
        input.read(cx).text().to_owned()
    });
    assert_eq!(text, "Work");
}

#[test]
fn a_hovered_row_is_rounded_only_where_it_meets_the_card() {
    let at =
        |y: f32, h: f32| Bounds::new(gpui::point(px(10.0), px(y)), gpui::size(px(300.0), px(h)));
    let card = at(100.0, 144.0);
    let round = px(radius::CARD - 1.0);
    let corners = |top: Pixels, bottom: Pixels| Corners {
        top_left: top,
        top_right: top,
        bottom_right: bottom,
        bottom_left: bottom,
    };
    let none = px(0.0);
    assert_eq!(card_corners(at(100.0, 48.0), card), corners(round, none));
    assert_eq!(card_corners(at(148.0, 48.0), card), corners(none, none));
    assert_eq!(card_corners(at(196.0, 48.0), card), corners(none, round));
    assert_eq!(card_corners(card, card), corners(round, round));
    let inset = Bounds::new(
        gpui::point(px(20.0), px(100.0)),
        gpui::size(px(280.0), px(48.0)),
    );
    assert_eq!(card_corners(inset, card), corners(none, none));
}
