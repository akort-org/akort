//! "Sign in again" for a provider whose sign-in takes a pasted code: how each one stands, on the page it was started from.

use super::add_account_sign_in::render_code_step;
use super::local_login::note_dismissed_renewal;
use super::provider::named;
use super::*;
use akort_ui_kit::components::Tone;
use akort_ui_session::paste_code_form::PasteCodeStep;
use akort_ui_session::session::{NamedSignIn, NamedSignInPhase, turned_off};
use gpui::Stateful;

pub(super) fn render_renewals(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<Div> {
    let renewals = session.renewals().iter();
    renewals
        .map(|renewal| render_renewal(session, renewal, bump, cx))
        .collect()
}

fn render_renewal(
    session: &DesktopSession,
    renewal: &NamedSignIn,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let label = &renewal.account.label;
    let phase = session.named_sign_in_phase(renewal);
    if let Some(step) = PasteCodeStep::of(&phase) {
        let title = format!("Sign in to {label} again");
        let leave = dismiss_button(renewal, true, cx).ml(px(-10.0));
        return components::card()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(components::title(theme::size::NODE_TITLE + bump, title))
            .child(render_code_step(session, renewal, step, leave, bump, cx));
    }
    let (tone, text, runs) = match phase {
        NamedSignInPhase::Added => (
            Tone::Positive,
            format!("{label} is signed in again."),
            false,
        ),
        NamedSignInPhase::AlreadyConnected { label: other } => (
            Tone::Danger,
            turned_off(&format!("Already connected as {other}."), label),
            false,
        ),
        NamedSignInPhase::Failed { message } | NamedSignInPhase::Refused { message, .. } => {
            (Tone::Danger, message, false)
        }
        NamedSignInPhase::Starting
        | NamedSignInPhase::Open
        | NamedSignInPhase::Preparing
        | NamedSignInPhase::AwaitingCode
        | NamedSignInPhase::Finishing => {
            (Tone::Info, format!("Opening sign-in for {label}…"), true)
        }
    };
    let selector = format!("renewal-{}:{text}", renewal.account.account_id);
    notice(tone, text, bump)
        .debug_selector(move || selector)
        .flex_wrap()
        .children((tone == Tone::Danger).then(|| again_button(renewal, cx)))
        .child(dismiss_button(renewal, runs, cx))
}

fn again_button(renewal: &NamedSignIn, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    let (provider, id) = (renewal.provider.clone(), renewal.account.account_id.clone());
    named(format!("renewal-again-{id}"), |button| {
        components::secondary_button(button, "Start again")
    })
    .on_click(cx.listener(move |s, event: &ClickEvent, _, cx| {
        if event.click_count() < 2 {
            trigger_local_account_login(s, &id, &provider, None, None, cx);
        }
    }))
}

/// `runs` for a sign-in that has not ended, which leaves a note about the account.
fn dismiss_button(
    renewal: &NamedSignIn,
    runs: bool,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let (provider, account) = (renewal.provider.clone(), renewal.account.clone());
    named(format!("renewal-dismiss-{}", account.account_id), |id| {
        components::ghost_button(id, "Dismiss")
    })
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        if runs {
            note_dismissed_renewal(account.label.clone(), cx.entity_id());
        }
        s.dismiss_named_sign_in(&provider, &account.account_id, cx);
    }))
}
