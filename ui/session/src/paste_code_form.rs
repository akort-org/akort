//! The form that takes the code of a sign-in. The code lives only in its input, which goes with the form.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, ClickEvent, Context, Div, Entity, EntityId, FocusHandle, Focusable as _, Global,
    InteractiveElement, KeyDownEvent, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::form::{col, field, row};
use akort_ui_kit::text_input::{
    TextInput, TextInputConfig, TextInputEvent, input_for, prune_text_inputs,
};
use akort_ui_kit::theme;
use zeroize::Zeroizing;

use crate::session::{
    DesktopSession, ManagementView, NamedSignInPhase, SessionEvent, SettingsPage,
};

#[cfg(test)]
mod tests;

/// How far a sign-in that ends with a pasted code is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteCodeStep {
    Preparing,
    AwaitingCode,
    Finishing,
}

impl PasteCodeStep {
    pub fn of(phase: &NamedSignInPhase) -> Option<Self> {
        match phase {
            NamedSignInPhase::Preparing => Some(Self::Preparing),
            NamedSignInPhase::AwaitingCode => Some(Self::AwaitingCode),
            NamedSignInPhase::Finishing => Some(Self::Finishing),
            _ => None,
        }
    }

    pub const fn text(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing the sign-in page…",
            Self::AwaitingCode => {
                "Sign in on the page, then paste the code it shows. Each code works once."
            }
            Self::Finishing => "Checking the code…",
        }
    }
}

/// The page a form is on; it goes when the user leaves that page.
type Place = (Option<SettingsPage>, Option<ManagementView>);

fn place(session: &DesktopSession) -> Place {
    let settings = session.settings_open.then(|| session.settings_page.clone());
    (settings, session.active_management)
}

struct Form {
    session: EntityId,
    provider: String,
    account_id: String,
    place: Place,
    input: Entity<TextInput>,
    open: FocusHandle,
    finish: FocusHandle,
    refusal: Option<&'static str>,
    _events: [Subscription; 4],
}

/// In the order they were last drawn.
#[derive(Default)]
struct Forms(Vec<Form>);

impl Global for Forms {}

/// The end mark keeps an account's key from being the start of another's.
fn input_key(provider: &str, account_id: &str) -> String {
    format!("paste-code:{provider}/{account_id}/")
}

/// Drops the forms `gone` picks, together with what was typed in them.
fn drop_forms(gone: impl Fn(&Form) -> bool, cx: &mut App) {
    let forms = &mut cx.default_global::<Forms>().0;
    let dropped: Vec<Form> = forms.extract_if(.., |form| gone(form)).collect();
    for form in dropped {
        form.input.update(cx, |input, cx| input.reset(cx));
        prune_text_inputs(&input_key(&form.provider, &form.account_id), None, cx);
    }
}

/// Drops the forms of sign-ins the page does not show; for a page that can hide one without being left.
pub fn keep_code_fields(shown: impl Fn(&str, &str) -> bool, cx: &mut Context<DesktopSession>) {
    let own = cx.entity_id();
    drop_forms(
        |form| form.session == own && !shown(&form.provider, &form.account_id),
        cx,
    );
}

fn awaits_code(session: &DesktopSession, provider: &str, account_id: &str) -> bool {
    let sign_in = session
        .sign_ins()
        .find(|sign_in| sign_in.is_for(provider, account_id));
    sign_in.is_some_and(|one| session.named_sign_in_phase(one) == NamedSignInPhase::AwaitingCode)
}

fn drop_ended(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let (own, here) = (cx.entity_id(), place(session));
    drop_forms(
        |form| {
            let waits = awaits_code(session, &form.provider, &form.account_id);
            form.session == own && (form.place != here || !waits)
        },
        cx,
    );
}

fn new_form(
    session: &DesktopSession,
    provider: &str,
    account_id: &str,
    input: Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) -> Form {
    let own = cx.entity_id();
    let (to, id) = (provider.to_owned(), account_id.to_owned());
    let typed = cx.subscribe(&input, move |session, _, event, cx| match event {
        TextInputEvent::Change(_) => {
            set_refusal(own, &to, &id, None, cx);
            cx.notify();
        }
        TextInputEvent::Submit => finish(session, &to, &id, cx),
        _ => {}
    });
    Form {
        session: own,
        provider: provider.to_owned(),
        account_id: account_id.to_owned(),
        place: place(session),
        input,
        open: cx.focus_handle(),
        finish: cx.focus_handle(),
        refusal: None,
        _events: [
            typed,
            cx.observe_self(|session, cx| drop_ended(session, cx)),
            cx.subscribe_self(|session, SessionEvent::StoreChanged, cx| drop_ended(session, cx)),
            cx.on_release(move |_, cx| drop_forms(|form| form.session == own, cx)),
        ],
    }
}

fn set_refusal(
    session: EntityId,
    provider: &str,
    account_id: &str,
    refusal: Option<&'static str>,
    cx: &mut App,
) {
    let mut forms = cx.default_global::<Forms>().0.iter_mut();
    if let Some(form) = forms.find(|form| is_for(form, session, provider, account_id)) {
        form.refusal = refusal;
    }
}

fn is_for(form: &Form, session: EntityId, provider: &str, account_id: &str) -> bool {
    form.session == session && form.provider == provider && form.account_id == account_id
}

fn is_blank(input: &Entity<TextInput>, cx: &App) -> bool {
    input.read(cx).text().trim().is_empty()
}

/// Sends the code once. One that is refused here was not sent, so it stays for the user to correct.
fn finish(
    session: &mut DesktopSession,
    provider: &str,
    account_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let own = cx.entity_id();
    let forms = &cx.default_global::<Forms>().0;
    let form = forms
        .iter()
        .find(|form| is_for(form, own, provider, account_id));
    let Some(input) = form.map(|form| form.input.clone()) else {
        return;
    };
    if is_blank(&input, cx) {
        return;
    }
    let code = Zeroizing::new(input.read(cx).text().to_owned());
    match session.finish_named_sign_in(provider, account_id, code, cx) {
        Ok(()) => drop_forms(|form| is_for(form, own, provider, account_id), cx),
        Err(refusal) => set_refusal(own, provider, account_id, Some(refusal), cx),
    }
    cx.notify();
}

/// Inputs keep Tab for themselves, so the form moves the keyboard before they see it.
fn move_focus(session: EntityId, event: &KeyDownEvent, window: &mut Window, cx: &mut App) {
    let keys = &event.keystroke.modifiers;
    if event.keystroke.key != "tab" || keys.control || keys.alt || keys.platform {
        return;
    }
    let mut stops = Vec::new();
    for form in &cx.global::<Forms>().0 {
        if form.session == session {
            stops.extend([form.open.clone(), form.input.focus_handle(cx)]);
            stops.extend((!is_blank(&form.input, cx)).then(|| form.finish.clone()));
        }
    }
    let Some(at) = stops.iter().position(|stop| stop.is_focused(window)) else {
        return;
    };
    let step = if keys.shift { stops.len() - 1 } else { 1 };
    window.focus(&stops[(at + step) % stops.len()], cx);
    cx.stop_propagation();
}

/// The focused button clicks when Enter or Space is released, so the page must not act on the press.
fn keep_press(session: EntityId, event: &KeyDownEvent, window: &Window, cx: &mut App) {
    let stroke = &event.keystroke;
    if stroke.modifiers.modified() || !matches!(stroke.key.as_str(), "enter" | "space") {
        return;
    }
    let mut forms = cx.global::<Forms>().0.iter();
    if forms.any(|form| {
        form.session == session && (form.open.is_focused(window) || form.finish.is_focused(window))
    }) {
        cx.stop_propagation();
    }
}

/// Opens the sign-in page and takes its code; only for a sign-in that waits for one.
pub fn render_paste_code_form(
    session: &DesktopSession,
    provider: &str,
    account_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let own = cx.entity_id();
    let mut config = TextInputConfig::single_line("Code or page address");
    config.font_size = theme::size::NODE_TITLE + bump;
    let key = input_key(provider, account_id);
    let forms = &mut cx.default_global::<Forms>().0;
    let known = forms
        .iter()
        .position(|form| is_for(form, own, provider, account_id));
    let form = match known.map(|at| forms.remove(at)) {
        Some(form) => {
            form.input
                .update(cx, |input, cx| input.set_config(config, cx));
            form
        }
        None => {
            // Another session's form for the same account must not hand its text over.
            drop_forms(
                |form| input_key(&form.provider, &form.account_id) == key,
                cx,
            );
            let input = input_for(&key, config, cx);
            new_form(session, provider, account_id, input, cx)
        }
    };
    let blank = is_blank(&form.input, cx);
    let refusal = form.refusal;
    let input = form.input.clone();
    let (open_focus, finish_focus) = (form.open.clone(), form.finish.clone());
    cx.default_global::<Forms>().0.push(form);

    let id = |part: &str| format!("paste-code-{part}-{account_id}");
    let named = |part: &str| {
        let selector = id(part);
        move || selector
    };
    let (to, account) = (provider.to_owned(), account_id.to_owned());
    let open =
        components::secondary_button(SharedString::from(id("open")), "Open the sign-in page")
            .debug_selector(named("open"))
            .track_focus(&open_focus)
            .on_click(cx.listener(move |session, event: &ClickEvent, _, cx| {
                if event.click_count() < 2 {
                    session.open_sign_in_page(&to, &account, cx);
                }
            }));
    let finish_id = SharedString::from(id("finish"));
    let (to, account) = (provider.to_owned(), account_id.to_owned());
    let finish_button = match blank {
        true => components::disabled_cta(finish_id, "Finish", "Paste the code first."),
        false => components::primary_button(finish_id, "Finish")
            .track_focus(&finish_focus)
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
                finish(session, &to, &account, cx);
            })),
    };
    let small = |color, text: &'static str| {
        components::text(theme::size::CHROME_SMALL + bump, color, text).line_height(px(18.0 + bump))
    };
    col()
        .debug_selector(named("form"))
        .capture_key_down(move |event, window, cx| move_focus(own, event, window, cx))
        .on_key_down(move |event, window, cx| keep_press(own, event, window, cx))
        .w_full()
        .gap(px(12.0))
        .child(row().child(open))
        .child(
            col()
                .gap(px(6.0))
                .child(div().debug_selector(named("field")).min_w_0().child(field(
                    "Paste the code from the page",
                    input,
                    bump,
                )))
                .child(small(theme::MUTED, "The page's whole address works too."))
                .when_some(refusal, |el, text| {
                    let selector = format!("{}:{text}", id("refusal"));
                    el.child(small(theme::DANGER, text).debug_selector(move || selector))
                }),
        )
        .child(row().child(finish_button.debug_selector(named("finish"))))
}
