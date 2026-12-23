//! Add account, step 3: starting a provider's own sign-in for a named account and what is known of it since.

use akort_proto::account_name::{NamedAccount, named_account};

use super::add_source::with_form;
use super::*;
use crate::components::Tone;
use account_setup::ProviderBinding;
use gpui::Stateful;

/// The step a refusal is shown at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefusedAt {
    Name,
    SignIn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    pub(super) at: RefusedAt,
    pub(super) message: String,
}

/// The last sign-in sent to the host. How it ended is only seen by its account appearing.
#[derive(Debug, Clone)]
pub(super) struct SignIn {
    provider: &'static str,
    account: NamedAccount,
    starting: bool,
    /// The host opened it at least once.
    started: bool,
    refusal: Option<Refusal>,
}

impl SignIn {
    fn is_for(&self, provider: &str, account_id: &str) -> bool {
        self.provider == provider && self.account.account_id == account_id
    }

    pub(super) fn connected(&self, snapshot: &StoreSnapshot) -> bool {
        self.started && snapshot.accounts.contains_key(&self.account.account_id)
    }

    /// An account with this id is this sign-in's own, not another one that took the name.
    pub(super) fn owns(&self, provider: &str, account_id: &str) -> bool {
        (self.starting || self.started) && self.is_for(provider, account_id)
    }

    pub(super) fn refused_name(&self, provider: &str, account_id: &str) -> Option<String> {
        let refusal = self.refusal.as_ref()?;
        (!self.started && refusal.at == RefusedAt::Name && self.is_for(provider, account_id))
            .then(|| refusal.message.clone())
    }
}

/// Shows a capture a sign-in that is open and not finished; the host is not asked for one.
pub(crate) fn capture_open_sign_in(session_id: EntityId, provider: &'static str, name: &str) {
    let account = match named_account(provider, name) {
        Ok(account) => account,
        Err(error) => {
            tracing::warn!(provider, %error, "the capture has no sign-in to show");
            return;
        }
    };
    with_form(session_id, |form| {
        form.name = name.to_owned();
        form.sign_in = Some(SignIn {
            provider,
            account,
            starting: false,
            started: true,
            refusal: None,
        });
    });
}

/// Why the host did not start the sign-in, in words, and the step where it can be fixed.
fn refusal_of(provider: &str, name: &str, receipt: &v1::Receipt) -> Option<Refusal> {
    let detail = match classify_receipt("Sign-in did not start", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => return None,
        ReceiptOutcome::Rejected(detail) | ReceiptOutcome::Failed(detail) => detail,
    };
    let code = receipt.issue.as_ref().and_then(|issue| issue.code);
    let (at, message) = match code.and_then(|raw| v1::IssueCode::try_from(raw).ok()) {
        Some(v1::IssueCode::InvalidArgument) => (
            RefusedAt::Name,
            "This machine does not accept that name. Choose another one.".to_owned(),
        ),
        Some(v1::IssueCode::RevisionConflict) => (
            RefusedAt::Name,
            format!(
                "{provider} already has an account with this name, or had one that was removed. Choose another name."
            ),
        ),
        Some(v1::IssueCode::GateBlocked) => (
            RefusedAt::SignIn,
            format!(
                "A sign-in for {name} is still open. Finish it in its window, or try again after closing it."
            ),
        ),
        Some(v1::IssueCode::Unsupported) => (
            RefusedAt::SignIn,
            format!(
                "This machine cannot open {provider}'s sign-in. Use one of the other ways below."
            ),
        ),
        _ => (RefusedAt::SignIn, format!("{detail}.")),
    };
    Some(Refusal { at, message })
}

/// Starts the sign-in for the provider and name on screen, unless one is already starting.
fn start(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let form = with_form(session_id, |form| form.clone());
    let (Some(binding), Some(account)) = (form.binding(), form.named()) else {
        return;
    };
    let provider = binding.provider;
    let last = form.sign_in.as_ref();
    let own = last.is_some_and(|last| last.owns(provider, &account.account_id));
    if last.is_some_and(|last| last.starting)
        || binding.refusal(&session.snapshot).is_some()
        || add_source::id_taken(&session.snapshot, &account.account_id)
    {
        return;
    }
    with_form(session_id, |form| {
        form.sign_in = Some(SignIn {
            provider,
            account: account.clone(),
            starting: true,
            started: own,
            refusal: None,
        });
    });
    let rpc = session
        .store
        .launch_named_account_login(provider, &account.label);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let refusal = match handle.await {
            Ok(Ok(receipt)) => {
                let title = account_setup::provider_title(provider).unwrap_or(provider);
                refusal_of(title, &account.label, &receipt)
            }
            Ok(Err(error)) if error.is_transport() => {
                tracing::warn!(provider, %error, "no answer to a sign-in");
                Some(Refusal {
                    at: RefusedAt::SignIn,
                    message:
                        "The host did not answer, so the sign-in may not have opened. Try again."
                            .to_owned(),
                })
            }
            Ok(Err(error)) => Some(not_started(&error)),
            Err(error) => Some(not_started(&error)),
        };
        this.update(cx, |session, cx| {
            settle(session, provider, &account.account_id, refusal, cx);
        })
        .ok();
    })
    .detach();
    cx.notify();
}

fn not_started(error: &dyn std::fmt::Display) -> Refusal {
    Refusal {
        at: RefusedAt::SignIn,
        message: format!("Sign-in did not start: {error}."),
    }
}

fn settle(
    session: &mut DesktopSession,
    provider: &'static str,
    account_id: &str,
    refusal: Option<Refusal>,
    cx: &mut Context<DesktopSession>,
) {
    let opened = refusal.is_none();
    if let Some(refusal) = &refusal {
        tracing::warn!(provider, account_id, reason = %refusal.message, "sign-in did not start");
    }
    with_form(cx.entity_id(), |form| {
        let sign_in = form.sign_in.as_mut();
        if let Some(sign_in) = sign_in.filter(|s| s.is_for(provider, account_id)) {
            sign_in.starting = false;
            sign_in.started |= opened;
            sign_in.refusal = refusal;
        }
    });
    if opened {
        refresh_when_verified(session, account_id.to_owned(), cx);
    }
    cx.notify();
}

/// Its sign-in source is not streamed, so it is read once the account is there.
fn refresh_when_verified(
    session: &DesktopSession,
    account_id: String,
    cx: &mut Context<DesktopSession>,
) {
    let appeared = session
        .store
        .wait_for(move |snapshot| snapshot.accounts.contains_key(&account_id));
    let handle = session.rt.spawn(appeared);
    cx.spawn(async move |this, cx| match handle.await {
        Ok(Ok(_)) => {
            this.update(cx, |session, cx| session.refresh_account_sources(cx))
                .ok();
        }
        Ok(Err(error)) => tracing::debug!(%error, "stopped waiting for a signed-in account"),
        Err(error) => tracing::warn!(%error, "waiting for a signed-in account failed"),
    })
    .detach();
}

/// The machine whose host opens the sign-in.
fn machine(session: &DesktopSession) -> String {
    let id = &session.snapshot.environment_id;
    let named = |env: &v1::Environment| !env.name.trim().is_empty();
    if session.snapshot.environments.get(id).is_some_and(named) {
        crate::views::environments::machine_name(session, id)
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

/// `blocked` says what is still missing before a sign-in can start.
pub(super) fn render_sign_in(
    session: &DesktopSession,
    binding: Option<ProviderBinding>,
    blocked: Option<String>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let form = with_form(cx.entity_id(), |form| form.clone());
    let starting = form.sign_in.as_ref().is_some_and(|last| last.starting);
    let current = binding.zip(form.named()).and_then(|(bound, named)| {
        form.sign_in
            .filter(|sign_in| sign_in.is_for(bound.provider, &named.account_id))
    });
    let title = binding.and_then(|bound| account_setup::provider_title(bound.provider));
    if let Some((sign_in, title)) = current.as_ref().zip(title)
        && sign_in.started
    {
        return if sign_in.connected(&session.snapshot) {
            render_connected(sign_in, title, bump, cx)
        } else {
            render_started(sign_in, title, bump, cx)
        };
    }
    let (text, label) = match title {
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
    let button = if starting {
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
    let refused = current
        .and_then(|sign_in| sign_in.refusal)
        .filter(|refusal| refusal.at == RefusedAt::SignIn);
    col()
        .gap(px(12.0))
        .child(line(text, bump))
        .children(refused.map(|refusal| refusal_notice(refusal.message, bump)))
        .child(
            row()
                .flex_wrap()
                .gap(px(8.0))
                .child(button.debug_selector(|| "add-account-sign-in".to_owned()))
                .child(accounts_button("add-account-cancel", "Cancel", cx)),
        )
}

fn render_started(
    sign_in: &SignIn,
    title: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let again = if sign_in.starting {
        components::disabled_cta(
            "add-account-again",
            "Opening sign-in…",
            "Waiting for this machine to open it",
        )
    } else {
        start_button(
            components::secondary_button("add-account-again", "Start again"),
            cx,
        )
    };
    let refusal = sign_in.refusal.clone();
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
        .children(refusal.map(|refusal| refusal_notice(refusal.message, bump)))
        .child(
            row()
                .flex_wrap()
                .gap(px(8.0))
                .child(again.debug_selector(|| "add-account-again".to_owned()))
                .child(accounts_button("add-account-back", "Back to Accounts", cx)),
        )
}

fn render_connected(
    sign_in: &SignIn,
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
                .child(open_provider_button(sign_in.provider, title, cx))
                .child(accounts_button("add-account-back", "Back to Accounts", cx)),
        )
}

/// Opens the provider under the key its page and accounts use.
pub(super) fn open_provider_button(
    provider: &'static str,
    title: &str,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    components::secondary_button("add-account-open-provider", format!("Open {title}"))
        .debug_selector(|| "add-account-open-provider".to_owned())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let mut keys = s.snapshot.harnesses.keys();
            let key = keys
                .find(|key| providers::same_provider(key, provider))
                .cloned();
            let key = key.unwrap_or_else(|| provider.to_owned());
            s.open_settings(SettingsPage::Provider(key), cx);
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(code: Option<v1::IssueCode>) -> v1::Receipt {
        v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: code.map(|code| v1::Issue {
                code: Some(code as i32),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn an_unforeseen_refusal_still_says_something() {
        let of = |code| refusal_of("Codex", "Work", &receipt(code)).expect("refused");
        assert_eq!(of(None).message, "Sign-in did not start: rejected.");
        let denied = of(Some(v1::IssueCode::PermissionDenied));
        assert_eq!(denied.at, RefusedAt::SignIn);
        assert!(denied.message.contains("permission denied"));
    }
}
