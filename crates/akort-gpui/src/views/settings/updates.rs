//! Updates: what runs now, the next step, and the host's update settings.

use super::app_update_status::render_status;
use super::widgets::{rows_card, setting_row, switch, switch_locked, switch_unavailable};
use super::*;

const POLICY_UNLOADED: &str = "Refresh the update status before changing this";
pub(super) const POLICY_SAVING: &str = "Saving your last change";

/// The host's update settings as last confirmed, and why they cannot be changed right now.
pub(super) struct PolicyView {
    pub(super) current: Option<v1::UpdatePolicy>,
    pub(super) locked: Option<&'static str>,
    pub(super) edit: UpdatePolicyEdit,
}

impl PolicyView {
    pub(super) fn of(session: &DesktopSession, cx: &mut Context<DesktopSession>) -> Self {
        let current = session.update_status().and_then(|s| s.policy.clone());
        let edit = update_policy_edit(cx.entity_id(), cx);
        let locked = if edit.pending {
            Some(POLICY_SAVING)
        } else {
            current.is_none().then_some(POLICY_UNLOADED)
        };
        Self {
            current,
            locked,
            edit,
        }
    }
}

fn policy_switch(
    id: &'static str,
    value: Option<bool>,
    locked: Option<&'static str>,
    patch: impl Fn(bool) -> UpdatePolicyPatch,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let control = match (value, locked) {
        (None, reason) => switch_unavailable(id, reason.unwrap_or(POLICY_UNLOADED)),
        (Some(on), Some(reason)) => switch_locked(id, on, reason),
        (Some(on), None) => {
            let patch = patch(!on);
            switch(id, on).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                trigger_update_policy_edit(s, patch.clone(), cx);
            }))
        }
    };
    control.debug_selector(move || id.to_owned())
}

fn channel_segments(policy: &PolicyView, cx: &mut Context<DesktopSession>) -> Div {
    let current = policy.current.as_ref().map(|p| {
        p.channel
            .and_then(|raw| v1::UpdateChannel::try_from(raw).ok())
    });
    let items = [
        (
            "settings-update-channel-stable",
            "Stable",
            v1::UpdateChannel::Stable,
        ),
        (
            "settings-update-channel-beta",
            "Beta",
            v1::UpdateChannel::Beta,
        ),
    ];
    components::segmented(items.map(|(id, label, channel)| {
        let segment = components::segment(id, label, current == Some(Some(channel)))
            .debug_selector(move || id.to_owned());
        match policy.locked {
            None => segment.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let patch = UpdatePolicyPatch {
                    channel: Some(channel),
                    ..Default::default()
                };
                trigger_update_policy_edit(s, patch, cx);
            })),
            Some(reason) => segment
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
    let policy = PolicyView::of(session, cx);
    let current = policy.current.as_ref();
    let check = setting_row(
        "Check for updates automatically",
        None,
        policy_switch(
            "settings-update-auto-check",
            current.map(|p| p.auto_check),
            policy.locked,
            |on| UpdatePolicyPatch {
                auto_check: Some(on),
                ..Default::default()
            },
            cx,
        ),
        bump,
    );
    let download = setting_row(
        "Download updates automatically",
        Some("Updates are verified first and never installed without you.".into()),
        policy_switch(
            "settings-update-auto-stage",
            current.map(|p| p.auto_stage),
            policy.locked,
            |on| UpdatePolicyPatch {
                auto_stage: Some(on),
                ..Default::default()
            },
            cx,
        ),
        bump,
    );
    let channel = setting_row(
        "Release channel",
        Some("Beta gets new versions earlier.".into()),
        channel_segments(&policy, cx),
        bump,
    );
    let status = render_status(session, &policy, bump, cx);
    rows_card([status, check, download, channel].map(IntoElement::into_any_element))
}
