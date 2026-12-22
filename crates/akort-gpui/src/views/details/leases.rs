//! The host's live leases and the owner's way to take one back.

use akort_client::Command;

use super::live::{self, Leases};
use super::*;

/// The owner's steps. Each is a `ForceRelease`: `ReleaseLease` frees the slot while the holder may still be running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Stop the holder's processes; the host frees the slot once it has proven them gone.
    Stop,
    /// Repeat that for a lease already being released.
    Recheck,
    /// The owner vouches that the holder has stopped, for what the host can't observe.
    Attest,
}

/// What the confirmation text names. A lane can change owner while the lease and its fence stay the same.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Shown {
    lease_id: String,
    fence: u64,
    holder_id: String,
    /// The holding lane's owner and `structural_revision`; `None` when no loaded lane holds the lease.
    lane: Option<(String, u64)>,
}

/// The step awaiting its second click, for the lease and holder exactly as they were shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Armed {
    shown: Shown,
    step: Step,
}

struct Row<'a> {
    lease: &'a v1::Lease,
    shown: Shown,
    holder: String,
    releasing: bool,
}

pub(super) fn render_leases(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let view = live::watch::<Leases>(session, cx);
    let leases = match live::ready(&view, cx) {
        Ok(leases) => leases,
        Err(instead) => return instead,
    };
    let body = page_body().children(live::notices(&view, bump, cx));
    let body = if leases.0.rows.is_empty() {
        body.child(components::empty_state(
            "cpu",
            "No shared resources in use",
            "No agent holds a build slot, device or other lease on this host.",
        ))
    } else {
        let mut list = card()
            .child(section_header("Shared resources in use", bump))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                "Every lease on this host, including those held by other threads.",
            ));
        for lease in &leases.0.rows {
            list = list.child(components::hairline_h()).child(lease_row(
                session,
                lease,
                view.busy.as_deref(),
                bump,
                cx,
            ));
        }
        body.child(list)
    };
    page("details-resources-scroll")
        .child(body)
        .into_any_element()
}

/// The holder's agent title, directly or as owner of the holding lane, else the raw id.
fn holder_name(session: &DesktopSession, holder_id: &str) -> String {
    let lane_owner = session
        .snapshot
        .plan_nodes
        .get(holder_id)
        .map(|node| node.owner.as_str());
    [Some(holder_id), lane_owner]
        .into_iter()
        .flatten()
        .filter_map(|id| session.agent(id))
        .map(|agent| agent.title.trim())
        .find(|title| !title.is_empty())
        .unwrap_or(holder_id)
        .to_owned()
}

pub(super) fn held_for(acquired_secs: Option<i64>, now_secs: i64) -> String {
    let Some(at) = acquired_secs.filter(|secs| *secs > 0) else {
        return "held since unknown".to_owned();
    };
    match (now_secs - at).max(0) {
        0..60 => "held under 1m".to_owned(),
        age @ 60..3_600 => format!("held {}m", age / 60),
        age @ 3_600..86_400 => format!("held {}h {}m", age / 3_600, age % 3_600 / 60),
        age => format!("held {}d {}h", age / 86_400, age % 86_400 / 3_600),
    }
}

fn slots_text(slots: u32) -> String {
    match slots {
        1 => "1 slot".to_owned(),
        n => format!("{n} slots"),
    }
}

fn details_line(lease: &v1::Lease) -> String {
    let phase = lease
        .phase
        .and_then(|raw| v1::LeasePhase::try_from(raw).ok())
        .and_then(|phase| match phase {
            v1::LeasePhase::Build => Some("build phase"),
            v1::LeasePhase::Verify => Some("verify phase"),
            v1::LeasePhase::Gate => Some("gate phase"),
            v1::LeasePhase::Unspecified => None,
        });
    let mut parts = vec![slots_text(lease.slots)];
    parts.extend(phase.map(str::to_owned));
    parts.push(held_for(
        lease.acquired_at.as_ref().map(|at| at.seconds),
        chrono::Utc::now().timestamp(),
    ));
    parts.push(format!("fence {}", lease.fence));
    parts.join(" · ")
}

fn lease_row(
    session: &DesktopSession,
    lease: &v1::Lease,
    busy: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let small = theme::size::CHROME_SMALL + bump;
    let shown = Shown {
        lease_id: lease.r#ref.as_ref().map_or("", |r| &r.id).to_owned(),
        fence: lease.fence,
        holder_id: lease.holder_id.clone(),
        lane: session
            .snapshot
            .plan_nodes
            .get(&lease.holder_id)
            .map(|node| (node.owner.clone(), node.structural_revision)),
    };
    let row = Row {
        lease,
        shown,
        holder: holder_name(session, &lease.holder_id),
        releasing: lease.revoking || lease.state == Some(v1::LeaseState::Revoking as i32),
    };
    let status = if row.releasing {
        badge("Releasing", components::Tone::Warn, bump)
    } else {
        badge("In use", components::Tone::Neutral, bump)
    };
    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(status_row(
            components::title(theme::size::CHROME + bump, lease.resource_key.clone()),
            &row.holder,
            "",
            status,
            bump,
        ))
        .child(components::text(
            small,
            theme::TERTIARY,
            details_line(lease),
        ));
    if row.releasing {
        body = body.child(components::text(
            small,
            theme::MUTED,
            "The slot stays taken until the holder is proven stopped. If this host can't prove it, check the holder yourself and confirm.",
        ));
    }
    let armed = cx
        .default_global::<DetailsUiState>()
        .lease_armed
        .as_ref()
        .filter(|armed| armed.shown == row.shown)
        .map(|armed| armed.step)
        .filter(|step| (*step == Step::Stop) != row.releasing);
    if busy == Some(row.shown.lease_id.as_str()) {
        body.child(components::text(small, theme::MUTED, "Sending…"))
    } else if busy.is_some() || row.shown.lease_id.is_empty() {
        body
    } else if let Some(step) = armed {
        body.child(confirmation(&row, step, bump, cx))
    } else {
        let steps: &[Step] = if row.releasing {
            &[Step::Recheck, Step::Attest]
        } else {
            &[Step::Stop]
        };
        body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .children(steps.iter().map(|step| arm_button(&row, *step, cx))),
        )
    }
}

fn arm_button(row: &Row<'_>, step: Step, cx: &mut Context<DesktopSession>) -> AnyElement {
    let (name, label) = match step {
        Step::Stop => ("release", "Release…"),
        Step::Recheck => ("recheck", "Check again…"),
        Step::Attest => ("attest", "Confirm stopped…"),
    };
    let armed = Armed {
        shown: row.shown.clone(),
        step,
    };
    let id = format!("details-lease-{name}-{}", row.shown.lease_id);
    components::danger_button(SharedString::from(id.clone()), label)
        .debug_selector(move || id)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.default_global::<DetailsUiState>().lease_armed = Some(armed.clone());
            cx.notify();
        }))
        .into_any_element()
}

/// Says what the second click does or vouches for, then sends exactly that.
fn confirmation(
    row: &Row<'_>,
    step: Step,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let holder = &row.holder;
    let resource = &row.lease.resource_key;
    let (text, label) = match step {
        Step::Stop => (
            format!(
                "This stops the processes {holder} runs on this host; unsaved work in them is lost. {resource} is freed once they are proven stopped."
            ),
            "Stop and release",
        ),
        Step::Recheck => (
            format!(
                "This host looks for {holder}'s processes again and stops any still running. {resource} stays taken until they are proven stopped."
            ),
            "Check and stop",
        ),
        Step::Attest => (
            format!(
                "You are vouching that {holder} no longer uses {resource} anywhere, including on other machines. It is freed at once and the next in line may start."
            ),
            "It has stopped, free it",
        ),
    };
    let shown = row.shown.clone();
    let confirm_id = format!("details-lease-confirm-{}", shown.lease_id);
    let confirm = components::danger_button(SharedString::from(confirm_id.clone()), label)
        .debug_selector(move || confirm_id)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.default_global::<DetailsUiState>().lease_armed = None;
            send(s, &shown, step, cx);
        }));
    let cancel = components::ghost_button("details-lease-cancel", "Cancel")
        .debug_selector(|| "details-lease-cancel".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            cx.default_global::<DetailsUiState>().lease_armed = None;
            cx.notify();
        }));
    components::sub_card()
        .gap(px(10.0))
        .p(px(12.0))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::BODY,
            text,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(8.0))
                .child(confirm)
                .child(cancel),
        )
}

fn send(session: &DesktopSession, shown: &Shown, step: Step, cx: &mut Context<DesktopSession>) {
    let (label, statement) = match step {
        Step::Stop => ("release lease", "stop"),
        Step::Recheck => ("check lease holder", "recheck"),
        Step::Attest => ("confirm lease holder stopped", "attest-stopped"),
    };
    let scope = session.store.scope();
    let environment_id = scope.environment_id.clone();
    let (lease_id, fence) = (shown.lease_id.as_str(), shown.fence);
    let (kind, id, revision) = match &shown.lane {
        Some((_, revision)) => ("plan_nodes", shown.holder_id.clone(), *revision),
        None => (
            "owner_confirm",
            format!("{lease_id}:{fence}:{statement}"),
            fence,
        ),
    };
    let command = Command::ForceRelease(v1::ForceReleaseRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: environment_id.clone(),
                ..Default::default()
            }),
            device_id: scope.device_id.clone(),
            ..Default::default()
        }),
        lease_id: lease_id.to_owned(),
        fence,
        confirmation_ref: Some(v1::Ref {
            kind: kind.to_owned(),
            id,
            revision,
            environment_id,
        }),
        confirm_quiesced: step == Step::Attest,
    });
    live::act::<Leases>(session, lease_id, label, command, cx);
}

#[cfg(test)]
mod tests {
    use super::held_for;

    #[test]
    fn held_time_is_never_invented() {
        let now = 1_000_000;
        assert_eq!(held_for(None, now), "held since unknown");
        assert_eq!(held_for(Some(0), now), "held since unknown");
        assert_eq!(held_for(Some(now + 90), now), "held under 1m");
        assert_eq!(held_for(Some(now - 372), now), "held 6m");
        assert_eq!(held_for(Some(now - 3_900), now), "held 1h 5m");
        assert_eq!(held_for(Some(now - 90_000), now), "held 1d 1h");
    }
}
