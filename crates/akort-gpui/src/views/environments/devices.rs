//! Devices paired with the connected machine.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::{notice, setting_row};

/// Last known devices of one machine; `rows` is `None` until a list has loaded.
#[derive(Default)]
pub(super) struct PairedDevices {
    rows: Option<Vec<v1::Device>>,
    failed: bool,
    in_flight: bool,
    requested_rev: Option<u64>,
}

/// Fetches once per snapshot revision; a failure keeps the last rows and waits for Retry or a new revision.
pub(super) fn ensure_loaded(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let env_id = session.snapshot.environment_id.clone();
    let rev = session.snapshot.revision;
    let entry = ui_state(cx)
        .paired_devices
        .entry(env_id.clone())
        .or_default();
    if entry.in_flight || entry.requested_rev == Some(rev) {
        return;
    }
    entry.in_flight = true;
    entry.requested_rev = Some(rev);
    let request = v1::ListDevicesRequest {
        window: Some(v1::Window {
            target: Some(v1::Target {
                environment_id: env_id.clone(),
                ..Default::default()
            }),
            page: Some(v1::PageRequest {
                page_size: 100,
                page_token: String::new(),
            }),
            ..Default::default()
        }),
    };
    let handle = session
        .rt
        .spawn(session.store.client().list_devices(request));
    cx.spawn(async move |this, cx| {
        let outcome = match handle.await {
            Ok(Ok(response)) => Ok(response.rows),
            Ok(Err(error)) => Err(error.to_string()),
            Err(join) => Err(join.to_string()),
        };
        let _ = this.update(cx, |_, cx| {
            let entry = ui_state(cx).paired_devices.entry(env_id).or_default();
            entry.in_flight = false;
            match outcome {
                Ok(rows) => {
                    entry.rows = Some(rows);
                    entry.failed = false;
                }
                Err(error) => {
                    entry.failed = true;
                    tracing::warn!(%error, "paired devices unavailable");
                }
            }
            cx.notify();
        });
    })
    .detach();
}

/// Paired devices that still have access; `None` until the list has loaded.
pub(super) fn count_with_access(session: &DesktopSession, cx: &App) -> Option<usize> {
    let devices = cx
        .try_global::<EnvUiState>()?
        .paired_devices
        .get(&session.snapshot.environment_id)?;
    let rows = devices.rows.as_ref()?;
    Some(rows.iter().filter(|device| !device.revoked).count())
}

fn retry_button(cx: &mut Context<DesktopSession>) -> impl IntoElement + use<> {
    components::secondary_button("env-devices-retry", "Retry")
        .debug_selector(|| "env-devices-retry".to_owned())
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            let env_id = s.snapshot.environment_id.clone();
            let entry = ui_state(cx).paired_devices.entry(env_id).or_default();
            entry.failed = false;
            entry.requested_rev = None;
            cx.notify();
        }))
}

pub(super) fn render_paired_devices(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    section(
        "DEVICES THAT CAN OPEN THIS WORKSPACE",
        render_list(session, bump, cx),
    )
}

fn message(id: &'static str, title: &'static str, detail: &'static str) -> Div {
    components::empty_state("monitor", title, detail).debug_selector(move || id.to_owned())
}

fn render_list(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    ensure_loaded(session, cx);
    let entry = ui_state(cx)
        .paired_devices
        .entry(session.snapshot.environment_id.clone())
        .or_default();
    let (devices, failed) = (entry.rows.clone(), entry.failed);
    let Some(devices) = devices else {
        let state = if failed {
            message(
                "env-devices-failed",
                "Couldn't load paired devices",
                "This machine did not return its device list. Paired devices still have access.",
            )
            .child(div().mt(px(8.0)).child(retry_button(cx)))
        } else {
            message(
                "env-devices-loading",
                "Loading paired devices",
                "They appear here as soon as this machine answers.",
            )
        };
        return components::card().child(state);
    };
    let stale = failed.then(|| {
        notice(
            Tone::Danger,
            "Couldn't refresh this list. It may be out of date.",
            bump,
        )
        .debug_selector(|| "env-devices-stale".to_owned())
        .child(retry_button(cx))
    });
    let list = if devices.is_empty() {
        components::card().child(message(
            "env-devices-empty",
            "No paired devices",
            "No phone or other computer is paired with this machine.",
        ))
    } else {
        let now = now_unix_secs(session, cx);
        let rows = devices
            .iter()
            .enumerate()
            .map(|(idx, device)| render_device(idx, device, now, bump).into_any_element());
        rows_card(rows).debug_selector(|| "env-devices-list".to_owned())
    };
    col().gap(px(12.0)).children(stale).child(list)
}

fn platform_name(key: &str) -> &str {
    match key {
        "macos" => "macOS",
        "ios" => "iOS",
        "android" => "Android",
        "linux" => "Linux",
        "windows" => "Windows",
        "" => "Unknown platform",
        other => other,
    }
}

fn render_device(idx: usize, device: &v1::Device, now: i64, bump: f32) -> Div {
    let id = device.r#ref.as_ref().map_or("", |r| r.id.as_str());
    let label = [device.label.trim(), id]
        .into_iter()
        .find(|name| !name.is_empty())
        .map_or_else(|| format!("Device {}", idx + 1), str::to_owned);
    let seen = device.last_seen.as_ref().map_or_else(
        || "never connected".to_owned(),
        |at| format!("last seen {}", time_ago(at.seconds, now)),
    );
    let detail = format!("{}, {seen}", platform_name(device.platform_key.trim()));
    let removed = device.revoked.then(|| {
        components::state_pill("Access removed", Tone::Neutral.fg(), Tone::Neutral.fill())
    });
    let selector = format!("env-device-{id}:{detail}");
    setting_row(label, Some(detail.into()), row().children(removed), bump)
        .debug_selector(move || selector)
}
