//! Add account: pick a provider, name the account, then sign in or connect it another way.

use akort_proto::account_name::{account_home_path, account_slug};

use super::accounts_model::{ProviderRows, now_unix_secs, table_rows};
use super::add_account_sign_in::{render_blocker, render_sign_in};
use super::add_source::{Field, Way, text_input, with_form};
use super::*;
use crate::settings::page::{content_width, first_time};
use crate::settings::parts::page_title;
use account_setup::ProviderBinding;
use akort_ui_kit::components::Tone;
use akort_ui_kit::form::input_frame;
use akort_ui_session::providers::{descriptor, listing_notice, provider_title, takes_accounts};
use akort_ui_session::session::{CaptureSettings, NamedSignIn, NamedSignInPhase, RefusedAt};

const STEP_INSET: f32 = 40.0;
const CARD_MIN_W: f32 = 148.0;
const CARD_GAP: f32 = 10.0;
const MAX_COLUMNS: usize = 5;

pub(crate) fn render_add_account(
    session: &DesktopSession,
    provider: Option<&str>,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    if let Some(CaptureSettings::AccountName(name)) = session.capture_settings_state
        && first_time(
            session.entity_id,
            session.settings_visit_seq(),
            "account-capture",
            cx,
        )
    {
        add_source::prefill_account_name(session.entity_id, name);
    }
    account_setup::ensure_listing(session, cx);
    let binding = add_source::bind_for_visit(session, provider, cx);
    let bound = binding.as_ref();
    let missing = listing_notice(&snapshot.provider_listing);
    let rows = table_rows(snapshot, now_unix_secs(session, cx));
    let refusal = match (bound, provider) {
        (Some(bound), _) => bound.refusal(snapshot),
        (None, Some(key)) if missing.is_none() => Some(format!(
            "{}.",
            pools::unsupported_reason(&providers::provider_label(snapshot, key))
        )),
        (None, _) => None,
    };
    let name = NameCheck::of(session, bound, cx);
    let blocked = match bound {
        None => Some(
            missing
                .map_or("Pick a provider first.", |notice| notice.text())
                .to_owned(),
        ),
        Some(_) => refusal.clone().or_else(|| name.problem.clone()),
    };

    let cards = render_cards(
        snapshot,
        &rows,
        bound,
        content_width(layout) - STEP_INSET,
        bump,
        cx,
    );
    let provider_step = col()
        .gap(px(12.0))
        .children(missing.is_none().then_some(cards))
        .children(account_setup::render_listing_notice(snapshot, bump))
        .children(refusal.map(|reason| notice(Tone::Warn, reason, bump)));
    let chosen = bound.and_then(|bound| descriptor(snapshot, &bound.provider));
    let fitting = chosen.and_then(|chosen| Some((chosen, Way::fitting(chosen)?)));
    let last_step = match fitting {
        None => step(
            "3",
            "Sign in",
            render_sign_in(session, bound, blocked, bump, cx),
            bump,
        ),
        Some((chosen, way)) => step(
            "3",
            "Connect",
            render_no_sign_in(chosen, way, bump, cx),
            bump,
        ),
    };
    col()
        .gap(px(24.0))
        .child(page_title(
            "Add account",
            Some(
                "Each account signs in separately, so you can use several from one provider."
                    .into(),
            ),
            None,
            bump,
        ))
        .children(sources::render_login_state(bump, cx))
        .child(step("1", "Provider", provider_step, bump))
        .child(step(
            "2",
            "Name",
            render_name(session, bound, &name, bump, cx),
            bump,
        ))
        .child(last_step)
        .children(add_account_ways::render_ways(session, bound, bump, cx))
        .children(render_footer(snapshot, bump, cx))
}

/// One numbered step of adding an account.
#[doc(hidden)]
pub fn step(number: &'static str, title: &'static str, body: Div, bump: f32) -> Div {
    let badge = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded_full()
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            number,
        ));
    row().items_start().gap(px(16.0)).child(badge).child(
        col()
            .flex_1()
            .gap(px(12.0))
            .child(
                row()
                    .min_h(px(24.0))
                    .child(components::title(theme::size::CONVERSATION + bump, title)),
            )
            .child(body),
    )
}

/// The card that picks the provider called `title`; its width and what a click does are the caller's.
#[doc(hidden)]
pub fn provider_card(
    id: String,
    title: impl Into<SharedString>,
    accounts: usize,
    active: bool,
    bump: f32,
) -> gpui::Stateful<Div> {
    let selector = id.clone();
    let card = col()
        .id(SharedString::from(id))
        .debug_selector(move || selector)
        .justify_center()
        .min_h(px(64.0))
        .gap(px(4.0))
        .px(px(12.0))
        .py(px(9.0))
        .rounded(px(theme::radius::INPUT))
        .border_1()
        .child(
            row()
                .gap(px(6.0))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, title)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .children(
                    active.then(|| components::icon("circle-check", 14.0, theme::WAITING_DOT)),
                ),
        )
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            count_text(accounts),
        ));
    if active {
        return card.bg(theme::TINT).border_color(theme::BORDER_PRIMARY);
    }
    card.bg(theme::PANEL)
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
}

fn count_text(accounts: usize) -> String {
    match accounts {
        0 => "No accounts".to_owned(),
        1 => "1 account".to_owned(),
        n => format!("{n} accounts"),
    }
}

/// Cards of one width, as many beside each other as fit.
fn render_cards(
    snapshot: &StoreSnapshot,
    rows: &[ProviderRows],
    binding: Option<&ProviderBinding>,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut choices = account_setup::setup_choices(snapshot);
    if let Some(bound) = binding
        && !choices.iter().any(|c| c.provider == bound.provider)
    {
        choices.push(bound.clone());
        let listed = snapshot.provider_listing.providers();
        choices.sort_by_key(|c| listed.iter().position(|p| *p.provider_key == *c.provider));
    }
    let fit = ((width + CARD_GAP) / (CARD_MIN_W + CARD_GAP)).floor() as usize;
    let columns = fit.clamp(1, MAX_COLUMNS);
    // Whole pixels, or snapping makes a full row a pixel too wide and it wraps early.
    let card_w = ((width - CARD_GAP * (columns - 1) as f32) / columns as f32).floor();
    let cards = choices.into_iter().map(|choice| {
        let accounts = rows
            .iter()
            .filter(|row| providers::same_provider(&row.key, &choice.provider))
            .map(|row| row.accounts.len())
            .sum();
        let active = binding.is_some_and(|bound| bound.provider == choice.provider);
        let id = format!("add-account-provider-{}", choice.provider);
        let title = provider_title(snapshot, &choice.provider);
        let card = provider_card(id, title, accounts, active, bump)
            .flex_none()
            .w(px(card_w));
        if active {
            return card;
        }
        card.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            accounts::open_add_account(s, Some(&choice.provider), cx);
        }))
    });
    row().flex_wrap().gap(px(CARD_GAP)).children(cards)
}

#[doc(hidden)]
pub fn name_taken_text(snapshot: &StoreSnapshot, provider: &str) -> String {
    let title = provider_title(snapshot, provider);
    format!("{title} already has an account with this name. Choose another one.")
}

/// Why no account can be added for `provider` right now.
#[doc(hidden)]
pub fn provider_refusal(snapshot: &StoreSnapshot, provider: &str) -> Option<String> {
    ProviderBinding::new(snapshot, provider)?.refusal(snapshot)
}

/// What stands against the typed name, and the id it gives when nothing does.
struct NameCheck {
    problem: Option<String>,
    /// The problem is worth showing: something was typed.
    typed: bool,
    account_id: Option<String>,
}

impl NameCheck {
    fn of(
        session: &DesktopSession,
        binding: Option<&ProviderBinding>,
        cx: &Context<DesktopSession>,
    ) -> Self {
        let form = with_form(cx.entity_id(), |form| form.clone());
        let account_id = form.named().map(|named| named.account_id);
        let taken = binding.zip(account_id.as_deref()).and_then(|(bound, id)| {
            let sign_in = form.sign_in(session);
            let refused = match sign_in.map(|sign_in| session.named_sign_in_phase(sign_in)) {
                Some(
                    NamedSignInPhase::Starting
                    | NamedSignInPhase::Open
                    | NamedSignInPhase::Preparing
                    | NamedSignInPhase::AwaitingCode
                    | NamedSignInPhase::Finishing
                    | NamedSignInPhase::Added,
                ) => return None,
                Some(NamedSignInPhase::Refused { .. })
                    if sign_in.is_some_and(NamedSignIn::has_earlier_window) =>
                {
                    return None;
                }
                Some(NamedSignInPhase::Refused {
                    at: RefusedAt::Name,
                    message,
                }) => Some(message),
                _ => None,
            };
            if id_taken(&session.snapshot, id) {
                return Some(name_taken_text(&session.snapshot, &bound.provider));
            }
            refused
        });
        let problem = account_slug(&form.name).err().map(str::to_owned).or(taken);
        Self {
            typed: !form.name.is_empty(),
            account_id: account_id.filter(|_| problem.is_none()),
            problem,
        }
    }
}

/// The host's path with its user's home as `~`; the host may be another machine than this one.
#[doc(hidden)]
pub fn shorten_host_home(path: &str) -> String {
    let short = akort_ui_kit::format::shorten_home_path(path);
    if short != path {
        return short;
    }
    let users = ["/Users/", "/home/"];
    let below = users.iter().find_map(|root| path.strip_prefix(root));
    let below = below.or_else(|| path.split_once(":\\Users\\").map(|(_, rest)| rest));
    let rest = match path.strip_prefix("/root/") {
        Some(_) => Some(&path["/root".len()..]),
        None => below.and_then(|rest| rest.find(['/', '\\']).map(|at| &rest[at..])),
    };
    rest.map_or_else(|| path.to_owned(), |rest| format!("~{rest}"))
}

fn render_name(
    session: &DesktopSession,
    binding: Option<&ProviderBinding>,
    check: &NameCheck,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let input = text_input(Field::Name, None, cx);
    let frame = div()
        .debug_selector(|| Field::Name.key().to_owned())
        .child(input_frame(input));
    let note = if let Some(problem) = check.problem.clone().filter(|_| check.typed) {
        let selector = format!("add-account-name-problem:{problem}");
        Some(
            components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, problem)
                .debug_selector(move || selector),
        )
    } else {
        let signs_in = binding.filter(|bound| {
            let provider = descriptor(&session.snapshot, &bound.provider);
            provider.is_some_and(|provider| Way::fitting(provider).is_none())
        });
        let root = session.snapshot.accounts_root.as_deref();
        signs_in
            .zip(root)
            .zip(check.account_id.as_deref())
            .map(|((bound, root), id)| {
                render_folder(
                    shorten_host_home(&account_home_path(root, &bound.provider, id)),
                    bump,
                )
            })
    };
    col().gap(px(12.0)).child(frame).children(note)
}

fn render_folder(path: String, bump: f32) -> Div {
    let selector = format!("add-account-path:{path}");
    row()
        .debug_selector(move || selector)
        .flex_wrap()
        .gap(px(6.0))
        .child(components::icon("folder", 12.0, theme::TERTIARY))
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "Kept apart in",
        ))
        .child(components::mono(theme::size::MONO_COUNTER + bump, theme::BODY, path).min_w_0())
}

/// Says how a provider without a sign-in of its own is connected; its form is open below.
fn render_no_sign_in(
    provider: &v1::ProviderDescriptor,
    way: Way,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let title = &provider.label;
    let how = match way {
        Way::Folder => "with a sign-in folder that is already on this machine",
        Way::Proxy => "through a proxy",
        Way::Custom => "by the address of your own server",
    };
    col()
        .debug_selector(|| "add-account-no-sign-in".to_owned())
        .gap(px(12.0))
        .child(
            components::metadata(
                theme::size::NODE_TITLE + bump,
                format!("{title} connects {how}. Fill in its form below."),
            )
            .line_height(px(20.0)),
        )
        .children(render_blocker(provider, bump))
        .child(
            row().child(
                components::ghost_button("add-account-cancel", "Cancel")
                    .debug_selector(|| "add-account-cancel".to_owned())
                    .ml(px(-10.0))
                    .on_click(
                        cx.listener(|s, _: &ClickEvent, _, cx| add_source::close_form(s, cx)),
                    ),
            ),
        )
}

/// Providers Akort knows but the host takes no accounts for; none while it does not say.
fn unconnectable(snapshot: &StoreSnapshot) -> Vec<String> {
    if listing_notice(&snapshot.provider_listing).is_some() {
        return Vec::new();
    }
    build_matrix_rows(snapshot, &HashMap::new())
        .into_iter()
        .filter(|row| row.group == MatrixFilter::Available)
        .filter(|row| !descriptor(snapshot, &row.harness_key).is_some_and(takes_accounts))
        .map(|row| row.label)
        .collect()
}

fn footer_text(names: &[String]) -> Option<String> {
    const NAMED: usize = 3;
    let asked = match names {
        [] => return None,
        [only] => {
            return Some(format!(
                "Looking for {only}? Akort can see it but cannot connect it yet."
            ));
        }
        names if names.len() > NAMED => format!("{} or another one", names[..NAMED].join(", ")),
        [first @ .., last] => format!("{} or {last}", first.join(", ")),
    };
    Some(format!(
        "Looking for {asked}? Akort can see them but cannot connect them yet."
    ))
}

fn render_footer(
    snapshot: &StoreSnapshot,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let text = footer_text(&unconnectable(snapshot))?;
    let selector = format!("add-account-footer:{text}");
    Some(
        row()
            .debug_selector(move || selector)
            .gap(px(12.0))
            .child(
                components::metadata(theme::size::CHROME_SMALL + bump, text)
                    .flex_1()
                    .min_w_0(),
            )
            .child(
                components::ghost_button("add-account-other-providers", "See other providers")
                    .debug_selector(|| "add-account-other-providers".to_owned())
                    .text_color(theme::BODY)
                    .font_weight(FontWeight::NORMAL)
                    .px(px(0.0))
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                        s.open_settings(SettingsPage::OtherProviders, cx);
                    })),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_home_is_shortened_whatever_machine_it_is_on() {
        for (path, short) in [
            ("/Users/me/.akort/accounts", "~/.akort/accounts"),
            ("/home/me/x", "~/x"),
            ("/root/x", "~/x"),
            (r"C:\Users\me\akort", r"~\akort"),
            ("/srv/akort/accounts", "/srv/akort/accounts"),
            ("/homes/me/x", "/homes/me/x"),
        ] {
            assert_eq!(shorten_host_home(path), short);
        }
    }

    #[test]
    fn the_footer_names_what_cannot_be_connected() {
        let text = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
            footer_text(&names).unwrap_or_default()
        };
        assert_eq!(text(&[]), "");
        assert!(text(&["Kiro"]).starts_with("Looking for Kiro? Akort can see it"));
        assert!(text(&["Cursor", "Grok", "Kiro"]).starts_with("Looking for Cursor, Grok or Kiro?"));
        assert!(text(&["A", "B", "C", "D"]).starts_with("Looking for A, B, C or another one?"));
    }
}
