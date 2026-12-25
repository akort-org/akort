//! The page inside Step 01 that signs in to another account.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Div, Entity, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::form::input_frame;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme;
use akort_ui_session::providers::held_providers;
use akort_ui_session::session::{DesktopSession, NamedSignInPhase, RefusedAt};
use akort_ui_settings::routing::add_account::{name_taken_text, provider_refusal, step};
use akort_ui_settings::routing::add_account_card::{held_provider_card, provider_card};
use akort_ui_settings::routing::id_taken;

use super::super::chrome::{BG_SIDEBAR, STATE_ROSE, TEXT_MUTED, footer_bar};
use super::super::shell::{StepContent, step_head};
use super::actions::{focus_form_name, show_list};
use super::copy::StepView;
use super::found::{AccountName, FoundLogin};
use super::model::{AccountRow, RowSource, RowState, SignIn};
use super::parts::{ButtonLook, small_button};
use super::provider::{ProviderView, sign_in_providers};
use super::state::{sign_ins, step as accounts_step};

const NAME_INPUT: &str = "accounts-name-new";
const CARD_MIN_W: f32 = 148.0;

#[derive(Default)]
pub(super) struct AddForm {
    /// Until one is picked, the first that can be signed in to.
    pub(super) provider: Option<Arc<str>>,
    pub(super) name: String,
    /// The refused sign-in this one is another try for.
    pub(super) replaces: Option<(Arc<str>, String)>,
}

impl AddForm {
    /// The provider on screen. Only the default can change by itself; a picked one stays, even when nothing can be signed in to with it any more.
    pub(super) fn chosen(
        &self,
        sign_ins: &[Arc<ProviderView>],
        snapshot: &StoreSnapshot,
    ) -> Option<Arc<ProviderView>> {
        if let Some(key) = &self.provider {
            return Some(ProviderView::of(snapshot, key));
        }
        let mut open = sign_ins.iter().filter(|provider| provider.can_sign_in());
        open.next().or(sign_ins.first()).cloned()
    }
}

fn chosen(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> Option<Arc<ProviderView>> {
    let snapshot = &session.snapshot;
    let sign_ins = sign_in_providers(snapshot);
    accounts_step(cx).form.chosen(&sign_ins, snapshot)
}

/// Why no sign-in can start for `provider`, besides what its own card says.
fn refusal_of(provider: &ProviderView, snapshot: &StoreSnapshot) -> Option<String> {
    if !provider.hooks.browser_login {
        return Some(format!(
            "This host does not offer a sign-in to {}. Pick another provider.",
            provider.label
        ));
    }
    provider_refusal(snapshot, &provider.key)
}

/// What stands against `name` for a new sign-in.
fn name_problem(
    name: &AccountName,
    provider: &str,
    found: &[FoundLogin],
    sign_ins: &[SignIn],
    snapshot: &StoreSnapshot,
) -> Option<String> {
    let id = match &name.named {
        Ok(named) => named.account_id.as_str(),
        Err(reason) => return Some((*reason).to_owned()),
    };
    let same = |other: Option<&str>| other.is_some_and(|other| other.eq_ignore_ascii_case(id));
    let earlier = sign_ins.iter().find(|s| same(Some(&s.account_id)));
    let taken = match earlier.map(|s| &s.phase) {
        Some(NamedSignInPhase::Refused {
            at: RefusedAt::Name,
            message,
        }) => return Some(message.clone()),
        Some(
            NamedSignInPhase::Starting
            | NamedSignInPhase::Open
            | NamedSignInPhase::Preparing
            | NamedSignInPhase::AwaitingCode
            | NamedSignInPhase::Finishing
            | NamedSignInPhase::Added,
        ) => true,
        _ => id_taken(snapshot, id),
    };
    let taken = taken || found.iter().any(|f| f.ticked && same(f.name.account_id()));
    taken.then(|| name_taken_text(snapshot, provider))
}

fn check(
    session: &DesktopSession,
    provider: &str,
    cx: &mut Context<DesktopSession>,
) -> Option<String> {
    let sign_ins = sign_ins(session);
    let step = accounts_step(cx);
    let name = AccountName::new(provider, step.form.name.as_str());
    name_problem(&name, provider, &step.found, &sign_ins, &session.snapshot)
}

/// Starts the sign-in and goes back to the list, where it is a row like the others.
fn start(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let Some(provider) = chosen(session, cx) else {
        return;
    };
    let refused = !provider.can_sign_in() || refusal_of(&provider, &session.snapshot).is_some();
    if refused || check(session, &provider.key, cx).is_some() {
        return;
    }
    let form = std::mem::take(&mut accounts_step(cx).form);
    let replaced = form
        .replaces
        .filter(|(replaced, _)| *replaced == provider.key);
    if let Some((replaced, account_id)) = replaced {
        session.dismiss_named_sign_in(&replaced, &account_id, cx);
    }
    session.start_named_sign_in(&provider.key, &form.name, cx);
    show_list(cx);
}

/// The name field, holding what the form holds.
pub(super) fn name_input(bump: f32, cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut config = TextInputConfig::single_line("Work");
    config.font_size = theme::size::NODE_TITLE + bump;
    let input = input_for(NAME_INPUT, config, cx);
    if accounts_step(cx).subscribed.insert(input.entity_id()) {
        cx.subscribe(&input, |session, _, event, cx| match event {
            TextInputEvent::Change(text) => {
                accounts_step(cx).form.name.clone_from(text);
                cx.notify();
            }
            TextInputEvent::Submit => start(session, cx),
            _ => {}
        })
        .detach();
    }
    let name = accounts_step(cx).form.name.clone();
    input.update(cx, |input, cx| input.sync_external(&name, cx));
    input
}

fn render_providers(
    view: &StepView,
    snapshot: &StoreSnapshot,
    chosen: &ProviderView,
    refusal: Option<String>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let counted =
        |row: &&AccountRow| row.source != RowSource::SignIn || row.state == RowState::Added;
    let cards: Vec<_> = view
        .sign_ins
        .iter()
        .map(|provider| {
            let own = view
                .rows
                .iter()
                .filter(|row| row.provider.key == provider.key);
            let id = format!("accounts-add-provider-{}", provider.key);
            let accounts = own.filter(counted).count();
            let active = provider.key == chosen.key;
            let key = provider.key.clone();
            provider_card(id, provider.label.clone(), accounts, active, bump)
                .flex_1()
                .min_w(px(CARD_MIN_W))
                .children(blocker_line(provider, bump))
                .when(!active, |el| {
                    el.bg(BG_SIDEBAR)
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            accounts_step(cx).form.provider = Some(key.clone());
                            focus_form_name(cx);
                            cx.notify();
                        }))
                })
        })
        .collect();
    let held = held_providers(snapshot).map(|provider| {
        let id = format!("accounts-add-provider-{}", provider.provider_key);
        held_provider_card(id, provider, bump)
            .w_full()
            .bg(BG_SIDEBAR)
    });
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(10.0))
                .children(cards)
                .children(held),
        )
        .children(refusal.map(|text| wrong_line("accounts-add-refusal", text, bump)))
}

/// Why the provider's sign-in cannot run, on its card.
pub(super) fn blocker_line(provider: &ProviderView, bump: f32) -> Option<Div> {
    let blocker = provider.login_blocker.clone()?;
    let selector = format!("accounts-blocker-{}:{blocker}", provider.key);
    let line = components::text(theme::size::CHROME_SMALL + bump, TEXT_MUTED, blocker);
    Some(
        line.debug_selector(move || selector)
            .line_height(px(18.0 + bump)),
    )
}

fn wrong_line(id: &'static str, text: String, bump: f32) -> Div {
    let selector = format!("{id}:{text}");
    components::text(theme::size::CHROME_SMALL + bump, STATE_ROSE, text)
        .debug_selector(move || selector)
        .line_height(px(18.0 + bump))
}

fn render_name(problem: Option<String>, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let input = name_input(bump, cx);
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .debug_selector(|| "accounts-add-name".to_owned())
                .child(input_frame(input)),
        )
        .children(problem.map(|text| wrong_line("accounts-add-problem", text, bump)))
}

fn render_sign_in(
    provider: &ProviderView,
    ready: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let title = &provider.label;
    let text = format!(
        "Opens {title}'s own sign-in in your browser. The account is added once you finish."
    );
    let look = match ready {
        true => ButtonLook::Primary,
        false => ButtonLook::Off,
    };
    let sign_in = small_button(
        "accounts-add-sign-in".to_owned(),
        format!("Sign in to {title}"),
        look,
        bump,
    )
    .when(ready, |el| {
        el.on_click(cx.listener(|s, _: &ClickEvent, _, cx| start(s, cx)))
    });
    let cancel = small_button(
        "accounts-add-cancel".to_owned(),
        "Cancel".to_owned(),
        ButtonLook::Ghost,
        bump,
    )
    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| show_list(cx)));
    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            components::text(theme::size::NODE_TITLE + bump, TEXT_MUTED, text)
                .line_height(px(20.0 + bump)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(sign_in)
                .child(cancel),
        )
}

fn footer_text(ticked: usize) -> String {
    match ticked {
        0 => "Change this any time in Settings, Accounts.".to_owned(),
        1 => "Your found account is still selected.".to_owned(),
        n => format!("Your {n} found accounts are still selected."),
    }
}

pub(super) fn render_add_form(
    session: &DesktopSession,
    view: &StepView,
    bump: f32,
    provider: &ProviderView,
    cx: &mut Context<DesktopSession>,
) -> StepContent {
    let typed = !accounts_step(cx).form.name.is_empty();
    let problem = check(session, &provider.key, cx);
    let refusal = refusal_of(provider, &session.snapshot);
    let ready = problem.is_none() && refusal.is_none() && provider.can_sign_in();
    let back = div()
        .id("accounts-add-back")
        .debug_selector(|| "accounts-add-back".to_owned())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .child(components::icon("arrow-left", 14.0, TEXT_MUTED))
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                TEXT_MUTED,
                "Back to your accounts",
            )
            .line_height(px(20.0 + bump)),
        )
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| show_list(cx)));
    let head = step_head(
        "Add another account",
        "Each account signs in separately, so you can use several from one provider.",
        bump,
    );
    let footer = footer_text(view.ticked());
    let selector = format!("accounts-footer:{footer}");
    let footer = components::text(theme::size::CHROME_SMALL + bump, TEXT_MUTED, footer)
        .debug_selector(move || selector)
        .line_height(px(18.0 + bump));
    StepContent {
        head: div()
            .flex()
            .flex_col()
            .gap(px(20.0))
            .child(div().flex().child(back))
            .child(head),
        body: div()
            .flex()
            .flex_col()
            .gap(px(20.0))
            .child(step(
                "1",
                "Provider",
                render_providers(view, &session.snapshot, provider, refusal, bump, cx),
                bump,
            ))
            .child(step(
                "2",
                "Name",
                render_name(problem.filter(|_| typed), bump, cx),
                bump,
            ))
            .child(step(
                "3",
                "Sign in",
                render_sign_in(provider, ready, bump, cx),
                bump,
            )),
        foot: footer_bar(footer.into_any_element(), div().into_any_element()),
        scroll_id: Some("accounts-scroll"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::tests::{accounts, found_two, sign_in};
    use super::super::provider::tests::{descriptor, listing};
    use super::*;

    #[test]
    fn a_new_name_is_checked_against_everything_in_the_list() {
        let mut found = found_two();
        let snapshot = accounts(&[("codex-old", "Old", "codex-acct:1", true)]);
        let refused = NamedSignInPhase::Refused {
            at: RefusedAt::Name,
            message: "No.".to_owned(),
        };
        let failed = NamedSignInPhase::Failed {
            message: "Ended.".to_owned(),
        };
        let sign_ins = [
            sign_in("codex-open", "Open", NamedSignInPhase::Open),
            sign_in("codex-refused", "Refused", refused),
            sign_in("codex-failed", "Failed", failed),
        ];
        let check = |found: &[FoundLogin], name: &str| {
            let name = AccountName::new("codex", name);
            name_problem(&name, "codex", found, &sign_ins, &snapshot).unwrap_or_default()
        };
        let taken = "Codex already has an account with this name. Choose another one.";
        for name in ["OLD", "Personal", "open"] {
            assert_eq!(check(&found, name), taken, "{name}");
        }
        assert_eq!(check(&found, "Refused"), "No.");
        assert_eq!(check(&found, "Failed"), "", "it can be tried again");
        assert_eq!(check(&found, "Client work"), "");
        assert!(!check(&found, "").is_empty());
        found[1].ticked = false;
        assert_eq!(check(&found, "Personal"), "");
    }

    #[test]
    fn a_blocked_or_unlisted_provider_is_never_signed_in_to_by_default() {
        let mut blocked = descriptor("claude", "Claude");
        blocked.login_blocker = "No browser.".to_owned();
        let snapshot = listing(vec![blocked, descriptor("codex", "Codex")]);
        let sign_ins = sign_in_providers(&snapshot);
        let mut form = AddForm::default();
        let first = form.chosen(&sign_ins, &snapshot).expect("a provider");
        assert_eq!(&*first.key, "codex");

        form.provider = Some("claude".into());
        let picked = form.chosen(&sign_ins, &snapshot).expect("a provider");
        assert!(!picked.can_sign_in());
        assert_eq!(picked.login_blocker.as_deref(), Some("No browser."));

        let mut unusable = descriptor("claude", "Claude");
        unusable.login_blocker = "Needs a tool.".to_owned();
        unusable.hooks = None;
        let held = listing(vec![unusable, descriptor("codex", "Codex")]);
        let picked = form.chosen(&sign_in_providers(&held), &held);
        let picked = picked.expect("the choice stays");
        assert_eq!((&*picked.key, picked.can_sign_in()), ("claude", false));
        assert!(refusal_of(&picked, &held).is_some());
        let default = AddForm::default().chosen(&sign_in_providers(&held), &held);
        assert_eq!(default.map(|p| p.key.to_string()).as_deref(), Some("codex"));

        form.provider = Some("gone".into());
        let gone = form.chosen(&sign_ins, &snapshot).expect("it stays");
        assert_eq!((&*gone.key, gone.can_sign_in()), ("gone", false));
        let refusal = refusal_of(&gone, &snapshot).expect("a reason");
        assert!(refusal.contains("a sign-in to gone"), "{refusal}");
    }
}
