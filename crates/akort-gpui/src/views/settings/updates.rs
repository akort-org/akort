//! Update status, policy and apply actions.

use super::widgets::{
    code_row, disclosure, row, rows_card, setting_row, switch, switch_locked, switch_unavailable,
    title_block,
};
use super::*;
use crate::components::Tone;

const POLICY_UNLOADED: &str = "Refresh the update status before changing this";

const POLICY_SAVING: &str = "Saving your last change";

fn version_of(candidate: Option<&v1::UpdateCandidate>) -> Option<String> {
    candidate
        .map(|c| c.version.clone())
        .filter(|v| !v.is_empty())
}

/// Why the policy controls are locked; `None` once a confirmed policy is on screen.
fn policy_locked(loaded: bool, saving: bool) -> Option<&'static str> {
    if saving {
        Some(POLICY_SAVING)
    } else {
        (!loaded).then_some(POLICY_UNLOADED)
    }
}

fn policy_switch(
    id: &'static str,
    value: Option<bool>,
    locked: Option<&'static str>,
    patch: impl Fn(bool) -> UpdatePolicyPatch,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let Some(on) = value else {
        return switch_unavailable(id, locked.unwrap_or(POLICY_UNLOADED));
    };
    let control = match locked {
        Some(reason) => switch_locked(id, on, reason),
        None => {
            let patch = patch(!on);
            switch(id, on).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                trigger_update_policy_edit(s, patch.clone(), cx);
            }))
        }
    };
    control.debug_selector(move || id.to_owned())
}

fn policy_segments(
    items: Vec<(String, String, bool, UpdatePolicyPatch)>,
    loaded: bool,
    locked: Option<&'static str>,
    cx: &mut Context<DesktopSession>,
) -> Div {
    components::segmented(items.into_iter().map(|(id, label, active, patch)| {
        let seg = components::segment(SharedString::from(id), label, loaded && active);
        match locked {
            None => seg.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                trigger_update_policy_edit(s, patch.clone(), cx);
            })),
            Some(reason) => seg
                .text_color(theme::DISABLED)
                .cursor_not_allowed()
                .tooltip(components::text_tooltip(reason)),
        }
    }))
}

pub(super) fn render_updates_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let status = session.update_status();
    let policy = status.and_then(|s| s.policy.as_ref());
    let loaded = policy.is_some();
    let edit = update_policy_edit(cx.entity_id(), cx);
    let locked = policy_locked(loaded, edit.pending);
    let channel = policy
        .and_then(|p| p.channel)
        .and_then(|raw| v1::UpdateChannel::try_from(raw).ok())
        .unwrap_or(v1::UpdateChannel::Stable);
    let drain_grace = policy.map_or(DEFAULT_DRAIN_GRACE_SECS, |p| p.drain_grace_secs);
    let source_sha = status
        .map(|s| s.current_source_sha.clone())
        .filter(|sha| !sha.is_empty());

    let auto_check = policy.map(|p| p.auto_check);
    let auto_stage = policy.map(|p| p.auto_stage);
    let check_row = setting_row(
        "Check for updates automatically",
        None,
        policy_switch(
            "settings-update-auto-check",
            auto_check,
            locked,
            |on| UpdatePolicyPatch {
                auto_check: Some(on),
                ..Default::default()
            },
            cx,
        ),
        bump,
    );
    let stage_row = setting_row(
        "Download updates automatically",
        Some("Updates are verified first and never applied without you.".into()),
        policy_switch(
            "settings-update-auto-stage",
            auto_stage,
            locked,
            |on| UpdatePolicyPatch {
                auto_stage: Some(on),
                ..Default::default()
            },
            cx,
        ),
        bump,
    );
    let channels = [
        (v1::UpdateChannel::Stable, "Stable"),
        (v1::UpdateChannel::Beta, "Beta"),
    ]
    .map(|(ch, label)| {
        (
            format!("settings-update-channel-{label}"),
            label.to_owned(),
            channel == ch,
            UpdatePolicyPatch {
                channel: Some(ch),
                ..Default::default()
            },
        )
    });
    let channel_row = setting_row(
        "Release channel",
        None,
        policy_segments(channels.to_vec(), loaded, locked, cx),
        bump,
    );
    let advanced = disclosure("settings-update-advanced", "Advanced", bump, cx, |cx| {
        let graces = DRAIN_GRACE_PRESETS.map(|secs| {
            (
                format!("settings-update-grace-{secs}"),
                format!("{secs} s"),
                drain_grace == secs,
                UpdatePolicyPatch {
                    drain_grace_secs: Some(secs),
                    ..Default::default()
                },
            )
        });
        widgets::col()
            .child(
                row()
                    .justify_between()
                    .gap(px(16.0))
                    .child(title_block(
                        "Wait for running agents",
                        Some("How long an update waits for turns to finish.".into()),
                        bump,
                    ))
                    .child(policy_segments(graces.to_vec(), loaded, locked, cx)),
            )
            .children(source_sha.map(|sha| code_row("Source revision", sha, bump)))
    });

    rows_card(
        [
            render_status(session, drain_grace, &edit, bump, cx),
            check_row,
            stage_row,
            channel_row,
            advanced,
        ]
        .map(IntoElement::into_any_element),
    )
}

fn render_status(
    session: &DesktopSession,
    drain_grace: u32,
    edit: &UpdatePolicyEdit,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let status = session.update_status();
    let summary = update_banner_summary(status);
    let phase = session.update_phase().unwrap_or(v1::UpdatePhase::Idle);
    let available = version_of(status.and_then(|s| s.available.as_ref()));
    let staged = version_of(status.and_then(|s| s.staged.as_ref()));
    let applicable = staged.clone().or_else(|| available.clone());
    let current = status
        .filter(|s| !s.current_version.is_empty())
        .map_or_else(
            || "Akort".to_owned(),
            |s| format!("Akort {}", s.current_version),
        );
    let (tone, detail) = match (status, phase) {
        (None, _) => (
            Tone::Neutral,
            Some("Refresh to load your update settings.".to_owned()),
        ),
        (Some(_), v1::UpdatePhase::Idle) => (Tone::Positive, None),
        _ if summary.is_error => (Tone::Danger, Some(summary.detail.clone())),
        _ if summary.is_ready => (Tone::Accent, Some(summary.headline.clone())),
        _ => (
            Tone::Info,
            Some(format!("{}. {}", summary.headline, summary.detail)),
        ),
    };
    let badge = if status.is_none() {
        "Not loaded".to_owned()
    } else {
        summary.badge.clone()
    };

    let mut buttons = row()
        .flex_none()
        .gap(px(8.0))
        .child(
            components::icon_button("settings-update-refresh", "rotate-cw", false)
                .tooltip(components::text_tooltip("Refresh update status"))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_update_status(cx))),
        )
        .child(unless_saving(
            components::secondary_button("settings-update-check", "Check now"),
            ("settings-update-check", "Check now"),
            edit.pending,
            cx.listener(|s, _: &ClickEvent, _, cx| s.check_for_update(None, cx)),
        ));
    if let Some(version) = available.filter(|v| staged.as_ref() != Some(v)) {
        let label = format!("Download {version}");
        let button = if phase == v1::UpdatePhase::Staged {
            components::secondary_button("settings-update-stage", label.clone())
        } else {
            components::primary_button("settings-update-stage", label.clone())
        };
        buttons = buttons.child(unless_saving(
            button,
            ("settings-update-stage", label),
            edit.pending,
            cx.listener(move |s, _: &ClickEvent, _, cx| s.stage_update(&version, cx)),
        ));
    }
    let mut block = widgets::col()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(14.0))
        .child(
            row()
                .justify_between()
                .gap(px(16.0))
                .child(
                    widgets::col()
                        .flex_1()
                        .gap(px(4.0))
                        .child(
                            row()
                                .gap(px(10.0))
                                .child(components::title(theme::size::NODE_TITLE + bump, current))
                                .child(components::state_pill(badge, tone.fg(), tone.fill())),
                        )
                        .children(detail.map(|text| {
                            components::metadata(theme::size::CHROME_SMALL + bump, text)
                        })),
                )
                .child(buttons),
        );
    if let Some(pct) = summary.progress_pct {
        block = block.child(
            row()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .child(components::progress_bar(pct / 100.0, theme::ACCENT)),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    format!("{pct:.0}%"),
                )),
        );
    }
    let last_error = status
        .and_then(|s| s.last_error.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty() && *e != summary.detail.trim());
    if let Some(err) = last_error {
        block = block.child(widgets::notice(Tone::Danger, err.to_owned(), bump));
    }
    if let Some(error) = &edit.error {
        block = block.child(widgets::notice(Tone::Danger, error.clone(), bump));
    }
    match render_apply_actions(phase, applicable, drain_grace, edit.pending, cx) {
        Some(actions) => block.child(actions),
        None => block,
    }
}

/// `button` with its action, or a disabled copy while a policy edit it depends on is being saved.
fn unless_saving(
    button: gpui::Stateful<Div>,
    (id, label): (&'static str, impl Into<SharedString>),
    saving: bool,
    on_click: impl Fn(&ClickEvent, &mut gpui::Window, &mut App) + 'static,
) -> gpui::Stateful<Div> {
    if saving {
        components::disabled_cta(id, label, POLICY_SAVING)
    } else {
        button.on_click(on_click)
    }
}

fn render_apply_actions(
    phase: v1::UpdatePhase,
    version: Option<String>,
    drain_grace: u32,
    saving: bool,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let cancellable = matches!(
        phase,
        v1::UpdatePhase::Available
            | v1::UpdatePhase::Staging
            | v1::UpdatePhase::Staged
            | v1::UpdatePhase::Draining
            | v1::UpdatePhase::Applying
    );
    if !cancellable {
        return None;
    }
    let mut actions = row().flex_wrap().gap(px(8.0));
    if let Some(version) = version.clone().filter(|_| phase == v1::UpdatePhase::Staged) {
        let (desktop, daemon, hibernate) = (version.clone(), version.clone(), version);
        actions = actions
            .child(unless_saving(
                components::primary_button(
                    "settings-update-apply-desktop",
                    "Restart app to update",
                ),
                ("settings-update-apply-desktop", "Restart app to update"),
                saving,
                cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.apply_update(
                        &desktop,
                        Some(v1::UpdateApplyTarget::DesktopOnly),
                        None,
                        None,
                        cx,
                    );
                }),
            ))
            .child(unless_saving(
                components::secondary_button(
                    "settings-update-apply-daemon",
                    "Update host when agents finish",
                ),
                (
                    "settings-update-apply-daemon",
                    "Update host when agents finish",
                ),
                saving,
                cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.apply_update(
                        &daemon,
                        Some(v1::UpdateApplyTarget::Daemon),
                        Some(v1::UpdateDrainMode::WaitActiveTurns),
                        Some(drain_grace),
                        cx,
                    );
                }),
            ))
            .child(unless_saving(
                components::secondary_button(
                    "settings-update-apply-hibernate",
                    "Pause agents and update host now",
                ),
                (
                    "settings-update-apply-hibernate",
                    "Pause agents and update host now",
                ),
                saving,
                cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.apply_update(
                        &hibernate,
                        Some(v1::UpdateApplyTarget::Daemon),
                        Some(v1::UpdateDrainMode::HibernateNow),
                        Some(drain_grace),
                        cx,
                    );
                }),
            ));
    }
    Some(actions.child(
        components::danger_button("settings-update-cancel", "Cancel").on_click(
            cx.listener(move |s, _: &ClickEvent, _, cx| s.cancel_update(version.clone(), cx)),
        ),
    ))
}
