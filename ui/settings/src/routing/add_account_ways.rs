//! Add account, the other ways: a sign-in folder already on the machine, CLIProxy and a custom endpoint.

use std::sync::Arc;

use super::add_account_sign_in::open_provider_button;
use super::add_source::{Field, Way, clear_way, submit_way, text_input, with_form};
use super::*;
use crate::settings::parts::disclosure_row;
use account_setup::ProviderBinding;
use akort_ui_kit::components::Tone;
use akort_ui_kit::form::{field, section};
use akort_ui_session::providers::{account_providers, descriptor, hooks, provider_title};

const FIELD_MIN_W: f32 = 220.0;

const fn copy(way: Way, takes_key: bool, two_keys: bool) -> (&'static str, &'static str) {
    match way {
        Way::Keyless => ("Without a sign-in", "Needs no login and no key."),
        Way::Proxy if two_keys => ("CLIProxy", "A proxy address and the proxy's two keys."),
        Way::Folder => (
            "Use an existing sign-in folder",
            "For a login that is already on this machine.",
        ),
        Way::Proxy => (
            "CLIProxy",
            "A proxy address and a keychain or vault reference.",
        ),
        Way::Custom if takes_key => (
            "Custom endpoint",
            "Your own base URL and a keychain or vault reference.",
        ),
        Way::Custom => ("Custom endpoint", "Your own base URL."),
    }
}

pub(super) fn render_ways(
    session: &DesktopSession,
    binding: Option<&ProviderBinding>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let snapshot = &session.snapshot;
    let ways = Way::offered(snapshot, binding);
    if ways.is_empty() {
        return None;
    }
    let rows = ways.into_iter().map(|way| {
        let takes_key = match binding {
            Some(bound) => takes_key(snapshot, way, bound),
            None => account_providers(snapshot).any(|p| way.connects(p) && way.takes_key(p)),
        };
        let two_keys = binding.is_some_and(|bound| way.takes_two_keys(&bound.provider));
        let (title, detail) = copy(way, takes_key, two_keys);
        let title = match keyless_label(snapshot, binding).filter(|_| way == Way::Keyless) {
            Some(label) => label.to_owned(),
            None => title.to_owned(),
        };
        disclosure_row(way.row(), title, Some(detail.into()), "", bump, cx, |cx| {
            render_way(session, binding, way, bump, cx)
        })
        .into_any_element()
    });
    Some(section("OTHER WAYS TO CONNECT", rows_card(rows)))
}

/// The host's name for the account the chosen provider offers without a login.
fn keyless_label<'a>(
    snapshot: &'a StoreSnapshot,
    binding: Option<&ProviderBinding>,
) -> Option<&'a str> {
    let provider = descriptor(snapshot, &binding?.provider)?;
    Some(provider.keyless_label.as_str()).filter(|label| !label.is_empty())
}

fn takes_key(snapshot: &StoreSnapshot, way: Way, binding: &ProviderBinding) -> bool {
    descriptor(snapshot, &binding.provider).is_some_and(|provider| way.takes_key(provider))
}

fn render_way(
    session: &DesktopSession,
    binding: Option<&ProviderBinding>,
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
        _ if way == Way::Keyless => {
            let label = keyless_label(&session.snapshot, Some(binding)).unwrap_or_default();
            format!("Joins your list as {label}. The name in step 2 is not used.")
        }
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
        Way::Keyless => fields,
        Way::Folder => fields
            .child(input("Short id", Field::FolderId, cx))
            .child(input("Signed in as", Field::SignedInAs, cx))
            .child(input("Folder", Field::FolderHome, cx).flex_none().w_full()),
        Way::Proxy | Way::Custom => {
            let address = input("Address", Field::Address(way), cx);
            let fields = fields.child(address.flex_none().w_full());
            if way.takes_two_keys(&binding.provider) {
                fields.child(proxy_keys::render_fields(&binding.provider, bump, cx))
            } else if takes_key(&session.snapshot, way, binding) {
                fields.child(render_schemes(way, bump, cx)).child(input(
                    "Secret reference",
                    Field::SecretRef(way),
                    cx,
                ))
            } else {
                fields
            }
        }
    };
    let refusal = binding.refusal(&session.snapshot);
    let provider = descriptor(&session.snapshot, &binding.provider);
    let fits = provider.and_then(Way::fitting) == Some(way);
    let submission = add_source_submission_state(cx.entity_id());
    let pending = matches!(submission, AddSourceSubmissionState::Pending { .. });
    let outcome = with_form(cx.entity_id(), |form| form.sent == Some(way))
        .then(|| render_outcome(&session.snapshot, way, submission, bump, cx))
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
    snapshot: &StoreSnapshot,
    way: Way,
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
            let provider: Arc<str> = harness_key.into();
            let title = provider_title(snapshot, &provider);
            let can_sign_in = descriptor(snapshot, &provider)
                .is_some_and(|d| hooks(d).browser_login && d.login_blocker.is_empty());
            let mut actions = row().flex_none().gap(px(8.0));
            let has_login = kind == v1::AccountSourceKind::Local && way != Way::Keyless;
            if has_login && can_sign_in {
                let provider = provider.clone();
                actions = actions.child(
                    components::ghost_button("add-source-post-cli-login", "Sign in again")
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            trigger_local_account_login(s, &source_id, &provider, None, None, cx);
                        })),
                );
            }
            notice(Tone::Positive, message, bump)
                .debug_selector(move || selector)
                .child(actions.child(open_provider_button(provider, &title, cx)))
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
    let clear = (way != Way::Keyless).then(|| {
        components::ghost_button(SharedString::from(clear_id.clone()), "Clear")
            .debug_selector(move || clear_id)
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| clear_way(way, cx)))
    });
    row()
        .flex_wrap()
        .gap(px(8.0))
        .child(submit.debug_selector(move || submit_id))
        .children(clear)
}
