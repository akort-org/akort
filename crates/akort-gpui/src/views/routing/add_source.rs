//! The "Add account" form; secrets are keychain or vault references, never raw tokens.

use super::*;
use crate::components::Tone;
use crate::views::settings::needs_subscription;
use crate::views::settings::widgets::field;
use account_setup::ProviderBinding;

/// One window's account draft; its provider changes only through [`AddSourceForm::bind`].
#[derive(Debug, Clone)]
pub(super) struct AddSourceForm {
    /// The visit of Add account the binding was made in.
    visit: u64,
    binding: Option<ProviderBinding>,
    pub(super) kind: v1::AccountSourceKind,
    pub(super) id: String,
    pub(super) label: String,
    pub(super) upstream: String,
    pub(super) endpoint: String,
    pub(super) secret_ref: String,
    secret_scheme: Option<String>,
}

impl Default for AddSourceForm {
    fn default() -> Self {
        Self {
            visit: 0,
            binding: None,
            kind: v1::AccountSourceKind::Local,
            id: String::new(),
            label: String::new(),
            upstream: String::new(),
            endpoint: String::new(),
            secret_ref: String::new(),
            secret_scheme: None,
        }
    }
}

impl AddSourceForm {
    #[cfg(test)]
    pub(super) fn binding(&self) -> Option<ProviderBinding> {
        self.binding
    }

    /// Endpoint, identity and secret belong to one provider and never follow the draft to another.
    fn bind(&mut self, binding: ProviderBinding) {
        if self
            .binding
            .is_some_and(|old| old.provider != binding.provider)
        {
            self.upstream.clear();
            self.endpoint.clear();
            self.secret_ref.clear();
            self.secret_scheme = None;
        }
        self.binding = Some(binding);
    }

    fn clear_text(&mut self) {
        self.id.clear();
        self.label.clear();
        self.upstream.clear();
        self.endpoint.clear();
        self.secret_ref.clear();
    }

    fn draft(&self, provider: &str) -> AddSourceDraft {
        let endpoint = self.endpoint.trim().to_owned();
        let (base_url, home_path) = if self.kind == v1::AccountSourceKind::Local {
            (String::new(), endpoint)
        } else {
            (endpoint, String::new())
        };
        AddSourceDraft {
            source_id: self.id.clone(),
            harness_key: provider.to_owned(),
            kind: self.kind,
            label: self.label.clone(),
            upstream_identity: self.upstream.clone(),
            base_url,
            secret_scheme: self.secret_scheme.clone(),
            secret_ref_override: self.secret_ref.clone(),
            home_path,
        }
    }
}

type FormText = fn(&mut AddSourceForm) -> &mut String;

const TEXT_FIELDS: [(&str, &str, FormText); 5] = [
    ("routing-add-source-id", "team", |f| &mut f.id),
    ("routing-add-source-label", "Team", |f| &mut f.label),
    ("routing-add-source-upstream", "team@example.com", |f| {
        &mut f.upstream
    }),
    (
        "routing-add-source-endpoint",
        "https://proxy.example",
        |f| &mut f.endpoint,
    ),
    (
        "routing-add-source-secret",
        "keychain: or vault: reference (never a raw token)",
        |f| &mut f.secret_ref,
    ),
];

const ENDPOINT: usize = 3;

pub(super) fn with_form<R>(session_id: EntityId, edit: impl FnOnce(&mut AddSourceForm) -> R) -> R {
    edit(
        ui_state()
            .lock()
            .add_source_forms
            .entry(session_id)
            .or_default(),
    )
}

pub(super) fn text_input(index: usize, cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let (key, mut placeholder, text) = TEXT_FIELDS[index];
    let session_id = cx.entity_id();
    if index == ENDPOINT && with_form(session_id, |form| form.kind) == v1::AccountSourceKind::Local
    {
        placeholder = "<state_dir>/accounts/<provider>/<short id>";
    }
    let mut cfg = TextInputConfig::single_line(placeholder);
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = text_input::input_for(&format!("{key}-{session_id}"), cfg, cx);
    if needs_subscription(&input, cx) {
        let initial = with_form(session_id, |form| text(form).clone());
        input.update(cx, |input, cx| input.sync_external(&initial, cx));
        cx.subscribe(&input, move |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                with_form(session_id, |form| *text(form) = next.clone());
                cx.notify();
            }
        })
        .detach();
    }
    input
}

/// Puts the draft's text back into the fields after it was changed by something other than typing.
fn sync_inputs(cx: &mut Context<DesktopSession>) {
    for (index, (_, _, text)) in TEXT_FIELDS.into_iter().enumerate() {
        let value = with_form(cx.entity_id(), |form| text(form).clone());
        text_input(index, cx).update(cx, |input, cx| input.sync_external(&value, cx));
    }
}

/// Forgets the last outcome; a request still running keeps its slot so its result is handled.
fn drop_settled_outcome(session_id: EntityId) {
    let pending = matches!(
        add_source_submission_state(session_id),
        AddSourceSubmissionState::Pending { .. }
    );
    if !pending {
        reset_add_source_submission_state(session_id);
    }
}

/// The binding of the form on screen. Opening the page binds it anew; the registry changing under it does not.
pub(super) fn bind_for_visit(
    session: &DesktopSession,
    provider_key: &str,
    cx: &mut Context<DesktopSession>,
) -> Option<ProviderBinding> {
    let (session_id, visit) = (cx.entity_id(), session.settings_visit_seq());
    let provider = account_setup::supported_provider(provider_key)?;
    let kept = with_form(session_id, |form| {
        form.binding
            .filter(|bound| form.visit == visit && bound.provider == provider)
    });
    if kept.is_some() {
        return kept;
    }
    let binding = ProviderBinding::new(&session.snapshot, provider)?;
    with_form(session_id, |form| {
        form.bind(binding);
        form.visit = visit;
    });
    drop_settled_outcome(session_id);
    sync_inputs(cx);
    Some(binding)
}

/// Opens Add account for a provider the host takes accounts for.
pub fn open_add_source_form(
    session: &mut DesktopSession,
    provider_key: &str,
    cx: &mut Context<DesktopSession>,
) {
    if account_setup::supported_provider(provider_key).is_none() {
        tracing::warn!(provider_key, "no account form for this provider");
        return;
    }
    accounts::open_add_account(session, Some(provider_key), cx);
}

/// Leaves the form with its draft kept.
fn close_form(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    drop_settled_outcome(cx.entity_id());
    session.open_settings(SettingsPage::Accounts, cx);
}

/// Empties the form after `sent` was stored, unless the user changed anything since sending it.
pub(super) fn clear_sent_draft(sent: &AddSourceDraft, cx: &mut Context<DesktopSession>) {
    let unchanged = with_form(cx.entity_id(), |form| {
        let unchanged = form
            .binding
            .is_some_and(|bound| form.draft(bound.provider) == *sent);
        if unchanged {
            form.clear_text();
        }
        unchanged
    });
    if unchanged {
        sync_inputs(cx);
    }
}

/// Sends the draft for the provider it is bound to, if that provider still takes accounts.
fn submit_form(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let form = with_form(cx.entity_id(), |form| form.clone());
    let Some(binding) = form.binding else {
        return;
    };
    if let Some(reason) = binding.refusal(&session.snapshot) {
        fail_add_source(reason, cx);
        return;
    }
    let next_priority = account_setup::next_source_priority(&session.snapshot, binding.provider);
    submit_add_account_source(session, form.draft(binding.provider), next_priority, cx);
}

fn form_row(label: &'static str, control: Div, bump: f32) -> Div {
    row()
        .flex_wrap()
        .gap(px(12.0))
        .child(
            components::metadata(theme::size::CHROME_SMALL + bump, label)
                .flex_none()
                .w(px(80.0)),
        )
        .child(control)
}

pub(super) fn render_add_source_panel(
    session: &DesktopSession,
    binding: ProviderBinding,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let provider = binding.provider;
    let refusal = binding.refusal(&session.snapshot);
    let session_id = cx.entity_id();
    let submission = add_source_submission_state(session_id);
    let (kind, scheme) = with_form(session_id, |form| (form.kind, form.secret_scheme.clone()));
    let local = kind == v1::AccountSourceKind::Local;

    let kinds = components::segmented(
        [
            (v1::AccountSourceKind::Local, "On this machine"),
            (v1::AccountSourceKind::Cliproxy, "CLIProxy"),
            (v1::AccountSourceKind::Custom, "Custom endpoint"),
        ]
        .into_iter()
        .map(|(target, label)| {
            components::segment(
                SharedString::from(format!("add-source-kind-{label}")),
                label,
                kind == target,
            )
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                with_form(cx.entity_id(), |form| form.kind = target);
                cx.notify();
            }))
        }),
    );
    let mut choices = account_setup::setup_choices(&session.snapshot);
    if !choices.iter().any(|choice| choice.provider == provider) {
        choices.push(binding);
    }
    let harnesses = components::segmented(choices.into_iter().map(|choice| {
        let selector = format!("add-source-harness-{}", choice.provider);
        let active = choice.provider == provider;
        let segment = components::segment(
            SharedString::from(selector.clone()),
            account_setup::provider_title(choice.provider).unwrap_or(choice.provider),
            active,
        )
        .debug_selector(move || selector);
        if active {
            return segment;
        }
        segment.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            accounts::open_add_account(s, Some(choice.provider), cx);
        }))
    }));

    let [id_input, label_input, upstream_input, endpoint_input] =
        std::array::from_fn(|index| text_input(index, cx));
    let next_priority = account_setup::next_source_priority(&session.snapshot, provider);

    let mut panel = components::card()
        .gap(px(14.0))
        .p(px(16.0))
        .child(title_block(
            format!(
                "Add an account for {}",
                providers::provider_label(&session.snapshot, provider)
            ),
            Some(format!("It joins the list as number {}.", next_priority + 1).into()),
            bump,
        ))
        .child(form_row("Where", kinds, bump))
        .child(form_row("Provider", harnesses, bump))
        .child(
            row()
                .gap(px(12.0))
                .child(field("Name", label_input, bump))
                .child(field("Short id", id_input, bump)),
        )
        .child(
            row()
                .gap(px(12.0))
                .child(field("Signed in as", upstream_input, bump))
                .child(field(
                    if local { "Account folder" } else { "Address" },
                    endpoint_input,
                    bump,
                )),
        );
    if !local {
        let secret_input = text_input(4, cx);
        let schemes = components::segmented([("keychain", "Keychain"), ("vault", "Vault")].map(
            |(key, label)| {
                let active = scheme.as_deref() == Some(key);
                components::segment(
                    SharedString::from(format!("add-source-scheme-{key}")),
                    label,
                    active,
                )
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    with_form(cx.entity_id(), |form| {
                        form.secret_scheme = (!active).then(|| key.to_owned());
                    });
                    cx.notify();
                }))
            },
        ));
        panel = panel
            .child(form_row("Secret in", schemes, bump))
            .child(field("Secret reference", secret_input, bump));
    }
    panel
        .children(
            refusal
                .clone()
                .map(|reason| notice(Tone::Warn, format!("{reason} Your draft is kept."), bump)),
        )
        .children(render_submission(&submission, provider, bump, cx))
        .child(render_actions(
            binding,
            refusal,
            local,
            matches!(submission, AddSourceSubmissionState::Pending { .. }),
            cx,
        ))
}

fn render_submission(
    submission: &AddSourceSubmissionState,
    provider: &'static str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    Some(match submission {
        AddSourceSubmissionState::Idle => return None,
        AddSourceSubmissionState::Pending { source_id, .. } => {
            notice(Tone::Info, format!("Adding {source_id}…"), bump)
        }
        AddSourceSubmissionState::Failed { message } => notice(Tone::Danger, message.clone(), bump),
        AddSourceSubmissionState::Succeeded {
            source_id,
            harness_key,
            kind,
            message,
        } => {
            let strip = notice(Tone::Positive, message.clone(), bump);
            if *kind != v1::AccountSourceKind::Local || harness_key != provider {
                return Some(strip);
            }
            let (source_id, harness_key) = (source_id.clone(), harness_key.clone());
            strip.child(
                components::secondary_button("add-source-post-cli-login", "Sign in via CLI")
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        trigger_local_account_login(s, &source_id, &harness_key, None, None, cx);
                    })),
            )
        }
    })
}

fn render_actions(
    binding: ProviderBinding,
    refusal: Option<String>,
    local: bool,
    submitting: bool,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let submit = match &refusal {
        _ if submitting => {
            components::disabled_cta("add-source-submit", "Adding…", "Waiting for confirmation")
        }
        Some(reason) => {
            components::disabled_cta("add-source-submit", "Add account", reason.clone())
        }
        None => components::primary_button("add-source-submit", "Add account")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| submit_form(s, cx))),
    }
    .debug_selector(|| "add-source-submit".to_owned());
    let mut actions = row().flex_wrap().gap(px(8.0)).child(submit);
    if local {
        let sign_in = match refusal {
            Some(reason) => {
                components::disabled_cta("add-source-cli-login", "Sign in via CLI", reason)
            }
            None => components::secondary_button("add-source-cli-login", "Sign in via CLI")
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let entered = with_form(cx.entity_id(), |form| form.id.trim().to_owned());
                    if !entered.is_empty() && s.snapshot.account_sources.contains_key(&entered) {
                        account_setup::sign_in(s, binding, &entered, None, cx);
                    } else {
                        let profile = (!entered.is_empty()).then_some(entered);
                        account_setup::sign_in(s, binding, "", profile, cx);
                    }
                })),
        };
        actions = actions.child(sign_in.debug_selector(|| "add-source-cli-login".to_owned()));
    }
    actions
        .child(
            components::ghost_button("add-source-clear", "Clear").on_click(cx.listener(
                |_s, _: &ClickEvent, _, cx| {
                    drop_settled_outcome(cx.entity_id());
                    with_form(cx.entity_id(), AddSourceForm::clear_text);
                    sync_inputs(cx);
                    cx.notify();
                },
            )),
        )
        .child(
            components::ghost_button("add-source-cancel", "Cancel")
                .debug_selector(|| "add-source-cancel".to_owned())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| close_form(s, cx))),
        )
}
