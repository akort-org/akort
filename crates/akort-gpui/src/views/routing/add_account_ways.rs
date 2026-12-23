//! Add account, the other ways: a sign-in folder already on the machine, CLIProxy and a custom endpoint.

use super::add_account_sign_in::open_provider_button;
use super::add_source::{Field, Way, clear_way, submit_way, text_input, with_form};
use super::*;
use crate::components::Tone;
use crate::views::settings::parts::disclosure_row;
use crate::views::settings::widgets::{field, section};
use account_setup::ProviderBinding;

const FIELD_MIN_W: f32 = 220.0;

const fn copy(way: Way) -> (&'static str, &'static str) {
    match way {
        Way::Folder => (
            "Use an existing sign-in folder",
            "For a login that is already on this machine.",
        ),
        Way::Proxy => (
            "CLIProxy",
            "A proxy address and a keychain or vault reference.",
        ),
        Way::Custom => (
            "Custom endpoint",
            "Your own base URL and a keychain or vault reference.",
        ),
    }
}

pub(super) fn render_ways(
    session: &DesktopSession,
    binding: Option<ProviderBinding>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let rows = Way::ALL.map(|way| {
        let (title, detail) = copy(way);
        disclosure_row(way.row(), title, Some(detail.into()), "", bump, cx, |cx| {
            render_way(session, binding, way, bump, cx)
        })
        .into_any_element()
    });
    section("OTHER WAYS TO CONNECT", rows_card(rows))
}

fn render_way(
    session: &DesktopSession,
    binding: Option<ProviderBinding>,
    way: Way,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let body = col().gap(px(14.0)).p(px(16.0));
    let hint = |text: String| components::metadata(theme::size::CHROME_SMALL + bump, text);
    let Some(binding) = binding else {
        return body.child(hint("Pick a provider in step 1 first.".to_owned()));
    };
    let named = with_form(cx.entity_id(), |form| form.named());
    let joins = match named {
        Some(named) => format!("Joins your list as {}.", named.label),
        None => "Enter a name in step 2 first. The account joins your list under it.".to_owned(),
    };
    let root = session.snapshot.accounts_root.clone();
    let input = |label: &'static str, which: Field, cx: &mut Context<DesktopSession>| {
        let key = which.key();
        field(label, text_input(which, root.as_deref(), cx), bump)
            .debug_selector(move || key.to_owned())
            .min_w(px(FIELD_MIN_W))
    };
    let fields = row().flex_wrap().items_start().gap(px(12.0));
    let fields = match way {
        Way::Folder => fields
            .child(input("Short id", Field::FolderId, cx))
            .child(input("Signed in as", Field::SignedInAs, cx))
            .child(input("Folder", Field::FolderHome, cx).flex_none().w_full()),
        Way::Proxy | Way::Custom => fields
            .child(
                input("Address", Field::Address(way), cx)
                    .flex_none()
                    .w_full(),
            )
            .child(render_schemes(way, bump, cx))
            .child(input("Secret reference", Field::SecretRef(way), cx)),
    };
    let refusal = binding.refusal(&session.snapshot);
    let fits = Way::fitting(binding.provider) == Some(way);
    let submission = add_source_submission_state(cx.entity_id());
    let pending = matches!(submission, AddSourceSubmissionState::Pending { .. });
    let outcome = with_form(cx.entity_id(), |form| form.sent == Some(way))
        .then(|| render_outcome(submission, bump, cx))
        .flatten();
    body.child(hint(joins))
        .child(fields)
        .children(outcome)
        .child(render_actions(way, fits, refusal, pending, cx))
}

fn render_schemes(way: Way, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let current = with_form(cx.entity_id(), |form| form.scheme(way));
    let schemes = [("keychain", "Keychain"), ("vault", "Vault")].map(|(scheme, label)| {
        let id = format!("add-{}-{scheme}", way.key());
        components::segment(
            SharedString::from(id.clone()),
            label,
            current == Some(scheme),
        )
        .debug_selector(move || id)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            with_form(cx.entity_id(), |form| form.toggle_scheme(way, scheme));
            cx.notify();
        }))
    });
    col()
        .flex_none()
        .gap(px(6.0))
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "Secret kept in",
        ))
        .child(row().h(px(36.0)).child(components::segmented(schemes)))
}

fn render_outcome(
    submission: AddSourceSubmissionState,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    Some(match submission {
        AddSourceSubmissionState::Idle => return None,
        AddSourceSubmissionState::Pending { .. } => notice(Tone::Info, "Adding the account…", bump),
        AddSourceSubmissionState::Failed { message } => {
            let selector = format!("add-way-failed:{message}");
            notice(Tone::Danger, message, bump).debug_selector(move || selector)
        }
        AddSourceSubmissionState::Succeeded {
            source_id,
            harness_key,
            kind,
            message,
        } => {
            let selector = format!("add-way-added:{message}");
            let provider = account_setup::supported_provider(&harness_key)?;
            let title = account_setup::provider_title(provider).unwrap_or(provider);
            let mut actions = row().flex_none().gap(px(8.0));
            if kind == v1::AccountSourceKind::Local && Way::fitting(provider).is_none() {
                actions = actions.child(
                    components::ghost_button("add-source-post-cli-login", "Sign in again")
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            trigger_local_account_login(s, &source_id, provider, None, None, cx);
                        })),
                );
            }
            notice(Tone::Positive, message, bump)
                .debug_selector(move || selector)
                .child(actions.child(open_provider_button(provider, title, cx)))
        }
    })
}

/// `fits` marks the way that stands in for the sign-in step.
fn render_actions(
    way: Way,
    fits: bool,
    refusal: Option<String>,
    pending: bool,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let submit_id = format!("add-source-submit-{}", way.key());
    let clear_id = format!("add-source-clear-{}", way.key());
    let id = SharedString::from(submit_id.clone());
    let submit = match refusal {
        _ if pending => components::disabled_cta(id, "Adding…", "Waiting for confirmation"),
        Some(reason) => components::disabled_cta(id, "Add account", reason),
        None => if fits {
            components::primary_button(id, "Add account")
        } else {
            components::secondary_button(id, "Add account")
        }
        .on_click(cx.listener(move |s, event: &ClickEvent, _, cx| {
            if event.click_count() < 2 {
                submit_way(s, way, cx);
            }
        })),
    };
    row()
        .flex_wrap()
        .gap(px(8.0))
        .child(submit.debug_selector(move || submit_id))
        .child(
            components::ghost_button(SharedString::from(clear_id.clone()), "Clear")
                .debug_selector(move || clear_id)
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| clear_way(way, cx))),
        )
}
