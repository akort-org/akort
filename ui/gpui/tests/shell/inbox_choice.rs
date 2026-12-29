//! The keyboard acts only on a card the user chose and can see; a highlight alone sends nothing.

use crate::home_support::*;
use akort_client::shadow::atlas::REQUEST_REFRESH;
use akort_client::v1::request_answer::Answer;
use akort_gpui::session::{DesktopSession, PanelTab};
use akort_gpui::views::needs_you::focused_request_id;
use gpui::{
    Entity, KeyDownEvent, Keystroke, Modifiers, ScrollDelta, ScrollEvent, TestAppContext,
    VisualTestContext, point, px, size,
};

const WINDOW_H: f32 = 520.0;

struct Inbox {
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

impl Inbox {
    /// The seeded inbox in a short window, focused by a click that touches no card.
    fn open(cx: &mut TestAppContext) -> Self {
        let (session, vcx) = open_home(cx, true, |_| {});
        vcx.simulate_resize(size(px(1440.0), px(WINDOW_H)));
        let mut inbox = Self { session, vcx };
        inbox.show(PanelTab::NeedsYou);
        inbox.refilter();
        inbox
    }

    fn show(&mut self, tab: PanelTab) {
        self.session
            .update(&mut self.vcx, |s, cx| s.set_tab(tab, cx));
        self.vcx.run_until_parked();
    }

    fn refilter(&mut self) {
        click(&mut self.vcx, "inbox-filter-All");
    }

    fn ids(&self) -> Vec<String> {
        self.session.read_with(&self.vcx, |s, _| {
            s.owner_requests()
                .iter()
                .map(|r| r.r#ref.as_ref().expect("a ref").id.clone())
                .collect()
        })
    }

    fn chosen(&mut self) -> Option<String> {
        self.vcx.update(|window, cx| focused_request_id(window, cx))
    }

    fn on_screen(&mut self, id: &str) -> bool {
        let card = self.card(id);
        card.top() > px(0.0) && card.top() < px(WINDOW_H - 100.0)
    }

    fn card(&mut self, id: &str) -> gpui::Bounds<gpui::Pixels> {
        self.vcx
            .debug_bounds(leak(format!("inbox-card-{id}")))
            .expect("card laid out")
    }

    fn click_card(&mut self, id: &str) {
        let corner = self.card(id).origin + point(px(6.0), px(6.0));
        self.vcx.simulate_click(corner, Modifiers::default());
        self.vcx.run_until_parked();
    }

    /// Focuses the inbox through the gap above a card, which chooses nothing.
    fn click_above(&mut self, id: &str) {
        let gap = self.card(id).origin + point(px(6.0), px(-6.0));
        self.vcx.simulate_click(gap, Modifiers::default());
        self.vcx.run_until_parked();
    }

    fn scroll_out_of_sight(&mut self, id: &str) {
        self.scroll(-5000.0);
        if self.on_screen(id) {
            self.scroll(5000.0);
        }
        assert!(!self.on_screen(id), "the seed fills more than one screen");
    }

    fn scroll(&mut self, by: f32) {
        self.vcx.simulate_event(ScrollEvent {
            position: point(px(1000.0), px(WINDOW_H / 2.0)),
            delta: ScrollDelta::Pixels(point(px(0.0), px(by))),
            ..Default::default()
        });
        self.vcx.run_until_parked();
    }

    /// Runs `act` and returns how many decisions reached the client because of it.
    fn sent(&mut self, act: impl FnOnce(&mut Self)) -> u64 {
        let before = self.decisions();
        act(self);
        let rt = self.session.read_with(&self.vcx, |s, _| s.rt.clone());
        for _ in 0..20 {
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            self.vcx.run_until_parked();
        }
        self.decisions() - before
    }

    fn press(&mut self, keys: &str) -> u64 {
        self.sent(|inbox| inbox.vcx.simulate_keystrokes(keys))
    }

    fn decisions(&self) -> u64 {
        self.session.read_with(&self.vcx, |s, _| {
            let shadow = s.shadow.as_ref().expect("shadow controls");
            ["answer_request", "approve_model", "deny_model", "failback"]
                .iter()
                .map(|method| shadow.dispatch_count(method))
                .sum()
        })
    }
}

#[gpui::test]
fn after_a_refilter_the_chord_first_chooses_and_reveals(cx: &mut TestAppContext) {
    let mut inbox = Inbox::open(cx);
    let first = inbox.ids()[0].clone();
    inbox.click_card(&first);
    assert_eq!(inbox.chosen(), Some(first.clone()));
    inbox.scroll_out_of_sight(&first);
    inbox.refilter();
    assert!(!inbox.on_screen(&first), "the list is still scrolled");
    assert_eq!(inbox.chosen(), None);

    assert_eq!(inbox.press("ctrl-enter"), 0, "nothing was chosen yet");
    assert_eq!(inbox.chosen(), Some(first.clone()));
    assert!(inbox.on_screen(&first));
    assert_eq!(inbox.press("ctrl-enter"), 1);
    assert!(!inbox.ids().contains(&first));
}

#[gpui::test]
fn the_first_look_and_a_resolution_only_highlight(cx: &mut TestAppContext) {
    let mut inbox = Inbox::open(cx);
    let ids = inbox.ids();
    assert_eq!(inbox.chosen(), None);
    assert_eq!(inbox.press("ctrl-enter"), 0);
    assert_eq!(inbox.press("ctrl-enter"), 1);
    assert_eq!(inbox.ids(), ids[1..]);
    assert_eq!(inbox.chosen(), None, "the next card is not chosen");
    assert_eq!(inbox.press("ctrl-enter"), 0);
    assert_eq!(inbox.chosen().as_ref(), Some(&ids[1]));
}

#[gpui::test]
fn a_choice_ends_when_its_card_or_the_inbox_leaves_the_screen(cx: &mut TestAppContext) {
    let mut inbox = Inbox::open(cx);
    let first = inbox.ids()[0].clone();
    inbox.click_card(&first);
    inbox.scroll_out_of_sight(&first);
    assert_eq!(inbox.chosen(), None);
    inbox.scroll(5000.0);
    assert_eq!(inbox.chosen(), None, "scrolling back is not a choice");
    assert_eq!(inbox.press("ctrl-enter"), 0);

    assert_eq!(inbox.chosen().as_ref(), Some(&first));
    inbox.show(PanelTab::Plan);
    inbox.show(PanelTab::NeedsYou);
    inbox.click_above(&first);
    assert_eq!(inbox.chosen(), None);
    assert_eq!(inbox.press("ctrl-enter"), 0);
}

fn picks_an_option(cx: &mut TestAppContext, keys: &str, expected: &str) {
    let mut inbox = Inbox::open(cx);
    while inbox.ids()[0] != REQUEST_REFRESH {
        let top = inbox.ids()[0].clone();
        inbox.session.update(&mut inbox.vcx, |s, cx| {
            let snapshot = std::sync::Arc::make_mut(&mut s.snapshot);
            std::sync::Arc::make_mut(&mut snapshot.requests).remove(&top);
            cx.notify();
        });
        inbox.vcx.run_until_parked();
    }
    assert_eq!(inbox.press(keys), 0);
    assert_eq!(inbox.chosen().as_deref(), Some(REQUEST_REFRESH));
    assert_eq!(inbox.press("ctrl-enter"), 1);
    let answer = inbox.session.read_with(&inbox.vcx, |s, _| {
        let request = s.store.snapshot().requests[REQUEST_REFRESH].clone();
        request.resolution.expect("answered").answer
    });
    let picked = answer.and_then(|a| a.answer);
    assert_eq!(picked, Some(Answer::OptionKey(expected.to_owned())));
}

#[gpui::test]
fn a_digit_on_a_highlighted_card_picks_nothing(cx: &mut TestAppContext) {
    picks_an_option(cx, "2 j", "every-5s");
}

#[gpui::test]
fn a_digit_picks_an_option_on_a_chosen_card(cx: &mut TestAppContext) {
    picks_an_option(cx, "down 2", "every-15s");
}

fn answers_from_the_field(cx: &mut TestAppContext, key: &str) {
    let mut inbox = Inbox::open(cx);
    let field = leak(format!("decision-custom-{REQUEST_REFRESH}"));
    let mut steps = 0;
    while inbox.chosen().as_deref() != Some(REQUEST_REFRESH) {
        inbox.vcx.simulate_keystrokes("j");
        steps += 1;
        assert!(steps < 20, "the seeded decision is reachable");
    }
    click(&mut inbox.vcx, field);
    inbox.vcx.simulate_input("Every minute");
    inbox.scroll_out_of_sight(REQUEST_REFRESH);
    assert_eq!(inbox.press(key), 0, "{key}: the card was out of sight");
    assert!(inbox.on_screen(REQUEST_REFRESH));
    let refused = |inbox: &Inbox| {
        inbox
            .session
            .read_with(&inbox.vcx, |s, _| s.last_error.clone())
    };
    assert_eq!(refused(&inbox), None);
    let sent = inbox.press(key);
    assert!(sent == 1 || refused(&inbox).is_some(), "{key} submits");
}

#[gpui::test]
fn enter_in_an_answer_field_needs_a_chosen_card(cx: &mut TestAppContext) {
    answers_from_the_field(cx, "enter");
}

#[gpui::test]
fn the_chord_in_an_answer_field_needs_a_chosen_card(cx: &mut TestAppContext) {
    answers_from_the_field(cx, "ctrl-enter");
}

#[gpui::test]
fn holding_the_chord_never_confirms(cx: &mut TestAppContext) {
    let mut inbox = Inbox::open(cx);
    let sent = inbox.sent(|inbox| {
        for is_held in [false, true, true, true] {
            inbox.vcx.simulate_event(KeyDownEvent {
                keystroke: Keystroke::parse("ctrl-enter").expect("a chord"),
                is_held,
                prefer_character_input: false,
            });
        }
    });
    assert_eq!(sent, 0);
    assert!(inbox.chosen().is_some());
}
