//! Add account, step 3: the provider's own sign-in for the name on screen, and how it stands.

use std::sync::Arc;

use super::add_source::with_form;
use super::*;
use account_setup::ProviderBinding;
use akort_ui_kit::components::Tone;
use akort_ui_session::paste_code_form::{PasteCodeStep, keep_code_fields, render_paste_code_form};
use akort_ui_session::providers::{descriptor, hooks, provider_title};
use akort_ui_session::session::{NamedSignIn, NamedSignInPhase, RefusedAt};
use gpui::Stateful;

/// Starts the sign-in for the provider and name on screen, unless it is already starting.
fn start(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let form = with_form(cx.entity_id(), |form| form.clone());
    let (Some(binding), Some(account)) = (form.binding(), form.named()) else {
        return;
    };
    let last = form.sign_in(session);
    let starting =
        last.is_some_and(|last| session.named_sign_in_phase(last) == NamedSignInPhase::Starting);
    if starting
        || binding.refusal(&session.snapshot).is_some()
        || blocker(&session.snapshot, &binding).is_some()
        || add_source::id_taken(&session.snapshot, &account.account_id)
    {
        return;
    }
    session.start_named_sign_in(&binding.provider, &account.label, cx);
}

/// Why the sign-in cannot run on the host, in its words.
fn blocker(snapshot: &StoreSnapshot, binding: &ProviderBinding) -> Option<String> {
    let provider = descriptor(snapshot, &binding.provider)?;
    (!provider.login_blocker.is_empty()).then(|| provider.login_blocker.clone())
}

pub(super) fn render_blocker(provider: &v1::ProviderDescriptor, bump: f32) -> Option<Div> {
    let text = provider.login_blocker.clone();
    let selector = format!("add-account-blocker:{text}");
    (!text.is_empty()).then(|| notice(Tone::Warn, text, bump).debug_selector(move || selector))
}

/// The machine whose host opens the sign-in.
fn machine(session: &DesktopSession) -> String {
    let id = &session.snapshot.environment_id;
    let named = |env: &v1::Environment| !env.name.trim().is_empty();
    if session.snapshot.environments.get(id).is_some_and(named) {
        crate::environments::machine_name(session, id)
    } else {
        "this machine".to_owned()
    }
}

fn line(text: String, bump: f32) -> Div {
    components::metadata(theme::size::NODE_TITLE + bump, text).line_height(px(20.0))
}

fn start_button(button: Stateful<Div>, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    // The second click of a double click can land after the button turned into another one.
    button.on_click(cx.listener(|s, event: &ClickEvent, _, cx| {
        if event.click_count() < 2 {
            start(s, cx);
        }
    }))
}

fn accounts_button(
    id: &'static str,
    label: &'static str,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    components::ghost_button(id, label)
        .debug_selector(move || id.to_owned())
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| add_source::close_form(s, cx)))
}

fn refusal_notice(message: String, bump: f32) -> Div {
    let selector = format!("add-account-refusal:{message}");
    notice(Tone::Danger, message, bump).debug_selector(move || selector)
}

/// The refusal with what this page offers instead.
fn refusal_text(at: RefusedAt, message: &str) -> String {
    match at {
        RefusedAt::Machine => format!("{message} Use one of the other ways below."),
        RefusedAt::Name | RefusedAt::SignIn => message.to_owned(),
    }
}

/// `blocked` says what is still missing before a sign-in can start.
pub(super) fn render_sign_in(
    session: &DesktopSession,
    binding: Option<&ProviderBinding>,
    blocked: Option<String>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let form = with_form(cx.entity_id(), |form| form.clone());
    let sign_in = form.sign_in(session);
    let phase = sign_in.map(|sign_in| session.named_sign_in_phase(sign_in));
    let code_step = phase.as_ref().and_then(PasteCodeStep::of);
    let waits = sign_in.filter(|_| code_step == Some(PasteCodeStep::AwaitingCode));
    keep_code_fields(
        |provider, account| {
            let mut shown = waits.into_iter().chain(session.renewals());
            shown.any(|sign_in| sign_in.is_for(provider, account))
        },
        cx,
    );
    let snapshot = &session.snapshot;
    let title = binding.map(|bound| provider_title(snapshot, &bound.provider));
    let title = title.as_deref();
    let blocker = binding.and_then(|bound| blocker(snapshot, bound));
    let blocked = blocker.clone().or(blocked);
    let provider = binding.and_then(|bound| descriptor(snapshot, &bound.provider));
    let blocker_notice = || provider.and_then(|provider| render_blocker(provider, bump));
    if let Some((sign_in, step)) = sign_in.zip(code_step) {
        let back = accounts_button("add-account-back", "Back to Accounts", cx);
        return render_code_step(session, sign_in, step, back, bump, cx);
    }
    if let Some(((sign_in, phase), title)) = sign_in.zip(phase.as_ref()).zip(title) {
        let started = |refusal: Option<String>, cx: &mut Context<DesktopSession>| {
            let starting = *phase == NamedSignInPhase::Starting;
            let refusal = refusal.map(|message| refusal_notice(message, bump));
            let notices = blocker_notice().into_iter().chain(refusal);
            let again = again_row(starting, blocked.clone(), cx);
            render_started(sign_in, title, notices, again, bump)
        };
        let ended = |message: String, cx: &mut Context<DesktopSession>| {
            col()
                .debug_selector(|| "add-account-ended".to_owned())
                .gap(px(12.0))
                .child(refusal_notice(message, bump))
                .child(again_row(false, blocked.clone(), cx))
        };
        match phase {
            NamedSignInPhase::Added => return render_connected(sign_in, title, bump, cx),
            NamedSignInPhase::Open => {
                return started(None, cx);
            }
            NamedSignInPhase::AlreadyConnected { label } => {
                let message =
                    format!("Already connected as {label}. Sign in with a different account.");
                return ended(message, cx);
            }
            NamedSignInPhase::Failed { message } => return ended(message.clone(), cx),
            NamedSignInPhase::Starting if sign_in.has_earlier_window() => {
                return started(None, cx);
            }
            NamedSignInPhase::Refused { at, message } if sign_in.has_earlier_window() => {
                let is_new = blocker.as_ref() != Some(message);
                return started(is_new.then(|| refusal_text(*at, message)), cx);
            }
            NamedSignInPhase::Starting
            | NamedSignInPhase::Preparing
            | NamedSignInPhase::AwaitingCode
            | NamedSignInPhase::Finishing
            | NamedSignInPhase::Refused { .. } => {}
        }
    }
    let takes_code = provider.is_some_and(|provider| hooks(provider).login_paste_code);
    let (text, label) = match title {
        Some(title) if takes_code => (
            format!(
                "Opens {title}'s own sign-in page in your browser. The account appears in your list once it is verified."
            ),
            format!("Sign in to {title}"),
        ),
        Some(title) => (
            format!(
                "Opens {title}'s own sign-in on {}. The account appears in your list once it is verified.",
                machine(session)
            ),
            format!("Sign in to {title}"),
        ),
        None => (
            format!(
                "Opens the provider's own sign-in on {}. The account appears in your list once it is verified.",
                machine(session)
            ),
            "Sign in".to_owned(),
        ),
    };
    let button = if phase == Some(NamedSignInPhase::Starting) {
        components::disabled_cta(
            "add-account-sign-in",
            "Opening sign-in…",
            "Waiting for this machine to open it",
        )
    } else if let Some(reason) = blocked {
        components::disabled_cta("add-account-sign-in", label, reason)
    } else {
        start_button(components::primary_button("add-account-sign-in", label), cx)
    };
    let refused = match phase {
        Some(NamedSignInPhase::Refused {
            at: at @ (RefusedAt::SignIn | RefusedAt::Machine),
            message,
        }) if blocker.as_ref() != Some(&message) => Some(refusal_text(at, &message)),
        _ => None,
    };
    col()
        .gap(px(12.0))
        .child(line(text, bump))
        .children(blocker_notice())
        .children(refused.map(|message| refusal_notice(message, bump)))
        .child(
            row()
                .flex_wrap()
                .gap(px(8.0))
                .child(button.debug_selector(|| "add-account-sign-in".to_owned()))
                .child(accounts_button("add-account-cancel", "Cancel", cx)),
        )
}

/// `blocked` says why it cannot start again.
fn again_row(starting: bool, blocked: Option<String>, cx: &mut Context<DesktopSession>) -> Div {
    const ID: &str = "add-account-again";
    let again = if starting {
        components::disabled_cta(
            ID,
            "Opening sign-in…",
            "Waiting for this machine to open it",
        )
    } else if let Some(reason) = blocked {
        components::disabled_cta(ID, "Start again", reason)
    } else {
        start_button(components::secondary_button(ID, "Start again"), cx)
    };
    row()
        .flex_wrap()
        .gap(px(8.0))
        .child(again.debug_selector(|| ID.to_owned()))
        .child(accounts_button("add-account-back", "Back to Accounts", cx))
}

/// A sign-in that ends with a pasted code; the host refuses a second one while it runs.
pub(super) fn render_code_step(
    session: &DesktopSession,
    sign_in: &NamedSignIn,
    step: PasteCodeStep,
    leave: Stateful<Div>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let account = &sign_in.account.account_id;
    let form = (step == PasteCodeStep::AwaitingCode)
        .then(|| render_paste_code_form(session, &sign_in.provider, account, bump, cx));
    let selector = format!("add-account-code-step:{}", step.text());
    col()
        .debug_selector(|| "add-account-started".to_owned())
        .gap(px(12.0))
        .child(line(step.text().to_owned(), bump).debug_selector(move || selector))
        .children(form)
        .child(row().child(leave))
}

fn render_started(
    sign_in: &NamedSignIn,
    title: &str,
    notices: impl IntoIterator<Item = Div>,
    again: Div,
    bump: f32,
) -> Div {
    col()
        .debug_selector(|| "add-account-started".to_owned())
        .gap(px(12.0))
        .child(line(
            format!(
                "Finish signing in to {title} in the window that opened. {} appears here once it is verified.",
                sign_in.account.label
            ),
            bump,
        ))
        .children(notices)
        .child(again)
}

fn render_connected(
    sign_in: &NamedSignIn,
    title: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let text = format!("{} is connected", sign_in.account.label);
    let selector = format!("add-account-connected:{text}");
    col()
        .gap(px(12.0))
        .child(notice(Tone::Positive, text, bump).debug_selector(move || selector))
        .child(
            row()
                .flex_wrap()
                .gap(px(8.0))
                .child(open_provider_button(sign_in.provider.clone(), title, cx))
                .child(accounts_button("add-account-back", "Back to Accounts", cx)),
        )
}

/// Opens the provider under the key its page and accounts use.
pub(super) fn open_provider_button(
    provider: Arc<str>,
    title: &str,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    components::secondary_button("add-account-open-provider", format!("Open {title}"))
        .debug_selector(|| "add-account-open-provider".to_owned())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let mut keys = s.snapshot.harnesses.keys();
            let key = keys
                .find(|key| providers::same_provider(key, &provider))
                .cloned();
            let key = key.unwrap_or_else(|| provider.to_string());
            s.open_settings(SettingsPage::Provider(key), cx);
        }))
}
