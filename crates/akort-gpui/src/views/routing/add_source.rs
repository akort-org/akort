//! The "Add account" form; secrets are keychain or vault references, never raw tokens.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::field;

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
    provider: &'static str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let session_id = cx.entity_id();
    let submission = add_source_submission_state(session_id);
    let (kind, scheme) = {
        let st = ui_state().lock();
        (st.add_source_kind, st.add_source_secret_scheme.clone())
    };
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
                ui_state().lock().add_source_kind = target;
                cx.notify();
            }))
        }),
    );
    let choices = account_setup::setup_choices(&session.snapshot);
    let harnesses = components::segmented(choices.into_iter().map(|choice| {
        let selector = format!("add-source-harness-{}", choice.provider);
        components::segment(
            SharedString::from(selector.clone()),
            choice.label,
            choice.provider == provider,
        )
        .debug_selector(move || selector)
        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
            account_setup::select_provider(&choice.harness, cx);
        }))
    }));

    let id_input = add_source_input(
        ADD_SOURCE_ID_KEY,
        "claude-team",
        |st| &mut st.add_source_id,
        cx,
    );
    let label_input = add_source_input(
        ADD_SOURCE_LABEL_KEY,
        "Claude Team",
        |st| &mut st.add_source_label,
        cx,
    );
    let upstream_input = add_source_input(
        ADD_SOURCE_UPSTREAM_KEY,
        "team@example.com",
        |st| &mut st.add_source_upstream,
        cx,
    );
    let endpoint_input = add_source_input(
        ADD_SOURCE_ENDPOINT_KEY,
        if local {
            "<state_dir>/accounts/<provider>/<source_id>"
        } else {
            "https://proxy.example"
        },
        |st| &mut st.add_source_endpoint,
        cx,
    );
    let next_priority = account_setup::next_source_priority(&session.snapshot, provider);

    let mut panel = components::card()
        .gap(px(14.0))
        .p(px(16.0))
        .child(title_block(
            "Add an account",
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
        let secret_input = add_source_input(
            ADD_SOURCE_SECRET_KEY,
            "keychain: or vault: reference (never a raw token)",
            |st| &mut st.add_source_secret_ref,
            cx,
        );
        let schemes = components::segmented([("keychain", "Keychain"), ("vault", "Vault")].map(
            |(key, label)| {
                let active = scheme.as_deref() == Some(key);
                components::segment(
                    SharedString::from(format!("add-source-scheme-{key}")),
                    label,
                    active,
                )
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().add_source_secret_scheme = (!active).then(|| key.to_owned());
                    cx.notify();
                }))
            },
        ));
        panel = panel
            .child(form_row("Secret in", schemes, bump))
            .child(field("Secret reference", secret_input, bump));
    }
    panel
        .children(render_submission(&submission, provider, bump, cx))
        .child(render_actions(
            provider,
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
    provider: &'static str,
    local: bool,
    submitting: bool,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let submit = if submitting {
        components::disabled_cta("add-source-submit", "Adding…", "Waiting for confirmation")
            .into_any_element()
    } else {
        components::primary_button("add-source-submit", "Add account")
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let next_priority = account_setup::next_source_priority(&s.snapshot, provider);
                submit_add_account_source(s, draft_from_form(provider), next_priority, cx);
            }))
            .debug_selector(|| "add-source-submit".to_owned())
            .into_any_element()
    };
    let mut actions = row().flex_wrap().gap(px(8.0)).child(submit);
    if local {
        actions = actions.child(
            components::secondary_button("add-source-cli-login", "Sign in via CLI")
                .debug_selector(|| "add-source-cli-login".to_owned())
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let entered = ui_state().lock().add_source_id.trim().to_owned();
                    if !entered.is_empty() && s.snapshot.account_sources.contains_key(&entered) {
                        trigger_local_account_login(s, &entered, provider, None, None, cx);
                    } else {
                        let profile = (!entered.is_empty()).then_some(entered);
                        trigger_local_account_login(s, "", provider, profile, None, cx);
                    }
                })),
        );
    }
    actions
        .child(
            components::ghost_button("add-source-clear", "Clear").on_click(cx.listener(
                |_s, _: &ClickEvent, _, cx| {
                    reset_add_source_submission_state(cx.entity_id());
                    clear_add_source_inputs(cx);
                    cx.notify();
                },
            )),
        )
        .child(
            components::ghost_button("add-source-cancel", "Cancel").on_click(cx.listener(
                |_s, _: &ClickEvent, _, cx| {
                    let session_id = cx.entity_id();
                    let mut st = ui_state().lock();
                    st.add_source_panel_open = false;
                    let entry = st.add_source_submissions.entry(session_id).or_default();
                    entry.req_seq = entry.req_seq.wrapping_add(1);
                    entry.state = AddSourceSubmissionState::Idle;
                    cx.notify();
                },
            )),
        )
}

fn draft_from_form(provider: &str) -> AddSourceDraft {
    let st = ui_state().lock();
    let endpoint = st.add_source_endpoint.trim().to_owned();
    let (base_url, home_path) = if st.add_source_kind == v1::AccountSourceKind::Local {
        (String::new(), endpoint)
    } else {
        (endpoint, String::new())
    };
    AddSourceDraft {
        source_id: st.add_source_id.clone(),
        harness_key: provider.to_owned(),
        kind: st.add_source_kind,
        label: st.add_source_label.clone(),
        upstream_identity: st.add_source_upstream.clone(),
        base_url,
        secret_scheme: st.add_source_secret_scheme.clone(),
        secret_ref_override: st.add_source_secret_ref.clone(),
        home_path,
    }
}
