//! The form in a window, over a sign-in whose answers a test scripts.

use std::cell::Cell;
use std::rc::Rc;

use akort_client::v1::AccountLoginState as State;
use gpui::{
    ClipboardItem, Entity, IntoElement, KeyUpEvent, Keystroke, Modifiers, Render, TestAppContext,
    VisualTestContext, WeakEntity, size,
};

use super::*;
use host::{OPENED, Page};

#[path = "../session/named_sign_in/tests/host.rs"]
#[allow(dead_code, clippy::duplicate_mod)]
mod host;

const PROVIDER: &str = "antigravity";
const WORK: &str = "antigravity-work";
const LINK: &str = "https://accounts.google.com/o/oauth2/auth?state=l1nk";
const CODE: &str = "https://example.test/done?code=4/c0de&scope=a%20b";
const BAD: &str = "cödé";

/// The presses of Enter and Space that reach the page are counted.
struct Host(Entity<DesktopSession>, Rc<Cell<usize>>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let forms = self.0.update(cx, |session, cx| {
            let sign_ins = session.named_sign_ins().iter();
            let waiting =
                sign_ins.filter(|one| awaits_code(session, &one.provider, &one.account.account_id));
            waiting
                .map(|one| {
                    let account = &one.account.account_id;
                    render_paste_code_form(session, &one.provider, account, 0.0, cx)
                })
                .collect::<Vec<_>>()
        });
        let leaked = self.1.clone();
        col()
            .size_full()
            .gap(px(20.0))
            .on_key_down(move |event, _, _| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    leaked.set(leaked.get() + 1);
                }
            })
            .children(forms)
    }
}

struct Shown {
    page: Page,
    vcx: VisualTestContext,
    leaked: Rc<Cell<usize>>,
}

impl Shown {
    fn open(cx: &mut TestAppContext) -> Self {
        let page = Page::open(cx);
        let session = page.session.clone();
        let leaked = Rc::new(Cell::new(0));
        let seen = leaked.clone();
        let (_, vcx) = cx.add_window_view(|_, cx| {
            cx.observe(&session, |_, _, cx| cx.notify()).detach();
            cx.subscribe(&session, |_, _, SessionEvent::StoreChanged, cx| cx.notify())
                .detach();
            Host(session, seen)
        });
        let vcx = vcx.clone();
        let mut shown = Self { page, vcx, leaked };
        shown.wait_for_code("Work");
        shown
    }

    fn wait_for_code(&mut self, name: &str) {
        self.page.host.answers.lock().push_back(OPENED);
        self.page.session.update(&mut self.vcx, |s, cx| {
            s.start_named_sign_in(PROVIDER, name, cx);
        });
        self.page.settle(&mut self.vcx);
        let told = Ok((State::AwaitingCode, LINK.to_owned()));
        self.page.host.told.lock().push_back(told);
        let second = std::time::Duration::from_secs(1);
        self.vcx.executor().advance_clock(second);
        self.page.settle(&mut self.vcx);
    }

    fn has(&mut self, id: &str) -> bool {
        self.vcx.debug_bounds(id.to_owned().leak()).is_some()
    }

    fn click(&mut self, id: &str) {
        let bounds = self.vcx.debug_bounds(id.to_owned().leak()).expect("shown");
        // The input is the lowest part of its field.
        let at = gpui::point(bounds.center().x, bounds.bottom() - px(14.0));
        self.vcx.simulate_click(at, Modifiers::none());
        self.vcx.run_until_parked();
    }

    fn paste(&mut self, text: &str) {
        self.click("paste-code-field-antigravity-work");
        self.vcx
            .write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        self.keys("ctrl-v");
    }

    fn keys(&mut self, keys: &str) {
        let keys = match cfg!(target_os = "macos") {
            true => keys.replace("ctrl-", "cmd-"),
            false => keys.to_owned(),
        };
        self.vcx.simulate_keystrokes(&keys);
        self.vcx.run_until_parked();
    }

    /// Presses and releases a key, as a keyboard does; `keys` only presses.
    fn press(&mut self, key: &'static str) {
        let keystroke = Keystroke::parse(key).expect("a key");
        self.vcx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        self.vcx.simulate_event(KeyUpEvent { keystroke });
        self.vcx.run_until_parked();
    }

    fn input(&mut self, account_id: &str) -> Option<Entity<TextInput>> {
        self.vcx.update(|_, cx| {
            let forms = &cx.default_global::<Forms>().0;
            let form = forms.iter().find(|form| form.account_id == account_id);
            form.map(|form| form.input.clone())
        })
    }

    fn weak_input(&mut self) -> WeakEntity<TextInput> {
        self.input(WORK).expect("a form").downgrade()
    }

    fn text(&mut self) -> String {
        let input = self.input(WORK).expect("a form");
        input.read_with(&self.vcx, |input, _| input.text().to_owned())
    }

    fn sent(&self) -> Vec<String> {
        self.page
            .host
            .codes
            .lock()
            .iter()
            .flatten()
            .cloned()
            .collect()
    }

    /// The form is gone, and with it the input and what it held.
    fn assert_gone(&mut self, input: &WeakEntity<TextInput>) {
        self.vcx.run_until_parked();
        assert!(!self.has("paste-code-form-antigravity-work"));
        assert!(self.input(WORK).is_none());
        assert!(input.upgrade().is_none(), "nothing keeps the input");
        let fresh = self
            .vcx
            .update(|_, cx| input_for(&input_key(PROVIDER, WORK), TextInputConfig::default(), cx));
        fresh.update(&mut self.vcx, |input, cx| {
            assert!(input.is_empty() && !input.undo(cx) && !input.redo(cx));
        });
    }
}

#[gpui::test]
fn enter_and_finish_send_the_code_once_and_drop_it(cx: &mut TestAppContext) {
    for by_enter in [true, false] {
        let mut shown = Shown::open(cx);
        shown.click("paste-code-finish-antigravity-work");
        shown.click("paste-code-field-antigravity-work");
        shown.keys("enter");
        shown.paste("  ");
        shown.keys("enter");
        shown.click("paste-code-finish-antigravity-work");
        assert!(shown.sent().is_empty(), "nothing to send");

        shown.keys("ctrl-a");
        shown.paste(CODE);
        assert_eq!(shown.text().trim(), CODE);
        let input = shown.weak_input();
        let held = input.upgrade().expect("shown");
        match by_enter {
            true => shown.keys("enter"),
            false => shown.click("paste-code-finish-antigravity-work"),
        }
        let undone = held.update(&mut shown.vcx, |input, cx| input.undo(cx));
        assert!(!undone && held.read_with(&shown.vcx, |input, _| input.is_empty()));
        drop(held);
        shown.assert_gone(&input);
        shown.keys("enter ctrl-z enter");
        shown.page.settle(&mut shown.vcx);
        assert_eq!(shown.sent(), [CODE]);
    }
}

#[gpui::test]
fn a_refused_code_stays_with_its_reason_until_the_next_edit(cx: &mut TestAppContext) {
    const REFUSAL: &str = "paste-code-refusal-antigravity-work:That is not a usable code. Copy the code, or the page's whole address, as one line.";
    let mut shown = Shown::open(cx);
    shown.paste(BAD);
    assert!(!shown.has(REFUSAL));
    shown.keys("enter");
    assert!(shown.has(REFUSAL));
    assert_eq!(shown.text(), BAD, "it was not sent");
    shown.keys("backspace");
    assert!(!shown.has(REFUSAL));
    shown.page.settle(&mut shown.vcx);
    assert!(shown.sent().is_empty());
}

#[gpui::test]
fn the_code_goes_when_the_sign_in_stops_waiting_or_the_page_is_left(cx: &mut TestAppContext) {
    type Leave = fn(&mut DesktopSession, &mut Context<DesktopSession>);
    let ways: [Leave; 3] = [
        |s, cx| s.dismiss_named_sign_in(PROVIDER, WORK, cx),
        |s, cx| s.start_named_sign_in(PROVIDER, "Work", cx),
        |s, cx| {
            s.finish_named_sign_in(PROVIDER, WORK, "4/other".to_owned(), cx)
                .unwrap()
        },
    ];
    for leave in ways {
        let mut shown = Shown::open(cx);
        shown.paste(CODE);
        let input = shown.weak_input();
        shown.page.session.update(&mut shown.vcx, leave);
        shown.assert_gone(&input);
    }

    let mut shown = Shown::open(cx);
    shown.paste(CODE);
    let input = shown.weak_input();
    shown.page.session.update(&mut shown.vcx, |s, cx| {
        s.open_settings(SettingsPage::Accounts, cx);
    });
    shown.vcx.run_until_parked();
    assert!(input.upgrade().is_none());
    assert_eq!(
        shown.text(),
        "",
        "this host still draws it, with a new input"
    );
}

#[gpui::test]
fn the_code_goes_when_the_store_ends_the_sign_in(cx: &mut TestAppContext) {
    let mut shown = Shown::open(cx);
    shown.paste(CODE);
    let input = shown.weak_input();
    shown.page.edit(&mut shown.vcx, |snapshot| {
        let account = snapshot.accounts.values().next().expect("one").clone();
        std::sync::Arc::make_mut(&mut snapshot.accounts).insert(WORK.to_owned(), account);
    });
    shown.assert_gone(&input);
}

#[gpui::test]
fn tab_goes_from_open_to_the_field_to_finish(cx: &mut TestAppContext) {
    let mut shown = Shown::open(cx);
    assert_eq!(cx.opened_url(), None);
    let focused = |shown: &mut Shown| {
        shown.vcx.update(|window, cx| {
            let form = &cx.global::<Forms>().0[0];
            let stops = [&form.open, &form.input.focus_handle(cx), &form.finish];
            stops.iter().position(|stop| stop.is_focused(window))
        })
    };
    assert_eq!(focused(&mut shown), None, "it does not take the keyboard");
    shown.click("paste-code-open-antigravity-work");
    assert_eq!(cx.opened_url().as_deref(), Some(LINK));
    assert_eq!(focused(&mut shown), Some(0));
    shown.keys("tab");
    assert_eq!(focused(&mut shown), Some(1));
    shown.keys("tab");
    assert_eq!(focused(&mut shown), Some(0), "Finish is off while empty");
    shown.paste(CODE);
    for (keys, stop) in [("tab", 2), ("shift-tab", 1), ("shift-tab", 0), ("tab", 1)] {
        shown.keys(keys);
        assert_eq!(focused(&mut shown), Some(stop), "{keys}");
    }
}

#[gpui::test]
fn enter_and_space_press_the_focused_button_once(cx: &mut TestAppContext) {
    for (key, modified) in [("enter", "ctrl-enter"), ("space", "ctrl-space")] {
        let mut shown = Shown::open(cx);
        shown.paste(CODE);
        shown.keys("shift-tab");
        cx.update(|cx| cx.open_url("none"));
        shown.press(modified);
        assert_eq!(cx.opened_url().as_deref(), Some("none"));
        shown.press(key);
        assert_eq!(cx.opened_url().as_deref(), Some(LINK), "{key}");
        assert!(shown.sent().is_empty());
        shown.keys("tab tab");
        let input = shown.weak_input();
        shown.press(key);
        shown.press(key);
        shown.assert_gone(&input);
        shown.page.settle(&mut shown.vcx);
        assert_eq!(shown.sent(), [CODE], "{key}");
        assert_eq!(shown.leaked.get(), 1, "only the modified press goes on");
    }
}

#[gpui::test]
fn the_code_goes_with_the_session(cx: &mut TestAppContext) {
    let mut shown = Shown::open(cx);
    shown.paste(CODE);
    let held = shown.input(WORK).expect("a form");
    let Shown { page, mut vcx, .. } = shown;
    let session = page.session.downgrade();
    vcx.update(|window, _| window.remove_window());
    drop(page);
    // Dropped entities are released at the end of the next update.
    cx.update(|_| {});
    assert!(session.upgrade().is_none(), "nothing keeps the session");
    held.update(cx, |input, cx| {
        assert!(input.is_empty() && !input.undo(cx));
    });
    let input = held.downgrade();
    drop(held);
    cx.update(|cx| assert!(cx.global::<Forms>().0.is_empty()));
    assert!(input.upgrade().is_none(), "nothing keeps the input");
}

#[gpui::test]
fn sign_ins_side_by_side_have_their_own_fields_that_fit_a_narrow_window(cx: &mut TestAppContext) {
    let mut shown = Shown::open(cx);
    shown.paste(CODE);
    shown.wait_for_code("Work 2");
    let other = shown.input("antigravity-work-2").expect("its own form");
    assert!(other.read_with(&shown.vcx, |input, _| input.is_empty()));
    assert_eq!(shown.text(), CODE);

    shown.vcx.simulate_resize(size(px(200.0), px(600.0)));
    shown.vcx.run_until_parked();
    for part in ["form", "open", "field", "finish"] {
        let id = format!("paste-code-{part}-{WORK}").leak();
        let bounds = shown.vcx.debug_bounds(id).expect("shown");
        assert!(
            bounds.left() >= px(0.0) && bounds.right() <= px(200.0),
            "{id}"
        );
    }
    shown.page.session.update(&mut shown.vcx, |s, cx| {
        s.dismiss_named_sign_in(PROVIDER, WORK, cx);
    });
    shown.vcx.run_until_parked();
    assert!(shown.has("paste-code-form-antigravity-work-2"));
    assert!(!shown.has("paste-code-form-antigravity-work"));
}
