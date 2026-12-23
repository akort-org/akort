//! App / Advanced: how long an update waits, which build runs, and the developer details.

use super::parts::{disclosure_row, select};
use super::tools_rows::{copy_row, disclosure_body};
use super::updates::PolicyView;
use super::widgets::{code_row, rows_card, setting_row};
use super::*;
use crate::views::routing::fault_simulator::render_fault_simulator;

const SHORT_REVISION: usize = 12;

pub(super) fn render_advanced_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let mut rows = vec![
        render_wait(session, bump, cx),
        render_revision(session, bump, cx),
    ];
    if let Some(backend) = backend_info_row(session.dev_mode, &session.backend_label) {
        rows.push(render_developer(session, backend, bump, cx));
    }
    rows_card(rows.into_iter().map(IntoElement::into_any_element))
}

pub(super) fn wait_text(policy: Option<&v1::UpdatePolicy>) -> String {
    policy.map_or_else(
        || "Not loaded".to_owned(),
        |p| format!("{} s", p.drain_grace_secs),
    )
}

/// The revision this build was made from, or why it is not known.
pub(super) fn source_revision(session: &DesktopSession) -> Result<String, &'static str> {
    let status = session.update_status().ok_or("Not loaded")?;
    let revision = status.current_source_sha.trim();
    if revision.is_empty() {
        return Err("Not reported by the host");
    }
    Ok(revision.to_owned())
}

pub(super) fn short_revision(revision: &str) -> String {
    revision.chars().take(SHORT_REVISION).collect()
}

fn render_wait(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let policy = PolicyView::of(session, cx);
    let value = wait_text(policy.current.as_ref());
    disclosure_row(
        "settings-update-wait",
        "Wait for running agents",
        None,
        value.clone(),
        bump,
        cx,
        |cx| {
            let id = "settings-update-grace";
            let control = match policy.locked {
                Some(reason) => components::disabled_cta(id, value, reason)
                    .debug_selector(move || id.to_owned())
                    .into_any_element(),
                None => select(
                    session,
                    id,
                    value,
                    DRAIN_GRACE_PRESETS.map(|secs| (format!("{secs} s").into(), secs)),
                    |s, secs, cx| {
                        let patch = UpdatePolicyPatch {
                            drain_grace_secs: Some(secs),
                            ..Default::default()
                        };
                        trigger_update_policy_edit(s, patch, cx);
                    },
                    bump,
                    cx,
                )
                .into_any_element(),
            };
            setting_row(
                "Longest wait",
                Some("How long a host update waits for agents to finish their turns.".into()),
                control,
                bump,
            )
        },
    )
}

fn revision_missing(why: &'static str, bump: f32) -> Div {
    let why = components::metadata(theme::size::CHROME + bump, why);
    setting_row("Source revision", None, why, bump)
}

fn render_revision(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let revision = match source_revision(session) {
        Ok(revision) => revision,
        Err(why) => return revision_missing(why, bump),
    };
    let short = short_revision(&revision);
    disclosure_row(
        "settings-update-revision",
        "Source revision",
        None,
        short,
        bump,
        cx,
        |cx| {
            disclosure_body().child(copy_row(
                "settings-update-revision-copy",
                "Source revision",
                revision,
                bump,
                cx,
            ))
        },
    )
}

fn render_developer(
    session: &DesktopSession,
    (label, backend): (&'static str, String),
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    disclosure_row(
        "settings-developer",
        "Developer",
        None,
        backend.clone(),
        bump,
        cx,
        |cx| {
            let snapshot = &session.snapshot;
            let loaded = format!(
                "{} threads, {} agents, {} pop-out windows",
                snapshot.missions.len(),
                snapshot.agents.len(),
                session.window_registry.len()
            );
            disclosure_body()
                .child(code_row(label, backend, bump))
                .child(copy_row(
                    "settings-developer-environment",
                    "Environment id",
                    snapshot.environment_id.clone(),
                    bump,
                    cx,
                ))
                .child(copy_row(
                    "settings-developer-thread",
                    "Active thread id",
                    session.active_mission_id.clone(),
                    bump,
                    cx,
                ))
                .child(code_row("Loaded state", loaded, bump))
                .child(render_fault_simulator(session, bump, cx))
        },
    )
}
