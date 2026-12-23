//! Devices paired with the connected machine.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::{notice, rows_card, setting_row, title_block};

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
    ensure_loaded(session, cx);
    let entry = ui_state(cx)
        .paired_devices
        .entry(session.snapshot.environment_id.clone())
        .or_default();
    let (devices, failed) = (entry.rows.clone(), entry.failed);
    let Some(devices) = devices else {
        if failed {
            return components::empty_state(
                "monitor",
                "Couldn't load paired devices",
                "This machine did not return its device list. Your paired devices still have access.",
            )
            .debug_selector(|| "env-devices-failed".to_owned())
            .child(div().mt(px(8.0)).child(retry_button(cx)));
        }
        return components::empty_state(
            "monitor",
            "Loading paired devices",
            "They appear here as soon as this machine answers.",
        )
        .debug_selector(|| "env-devices-loading".to_owned());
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
    let mut content = col()
        .gap(px(16.0))
        .child(title_block(
            "Devices that can open this workspace",
            None,
            bump,
        ))
        .children(stale);
    if devices.is_empty() {
        let empty = components::empty_state(
            "monitor",
            "No paired devices",
            "Phones and computers you pair with this machine appear here.",
        )
        .debug_selector(|| "env-devices-empty".to_owned());
        if !failed {
            return empty;
        }
        content = content.child(components::card().child(empty));
    } else {
        let rows = devices
            .iter()
            .enumerate()
            .map(|(idx, device)| render_device(idx, device, bump).into_any_element());
        content = content.child(rows_card(rows).debug_selector(|| "env-devices-list".to_owned()));
    }
    content
}

fn render_device(idx: usize, device: &v1::Device, bump: f32) -> Div {
    let label = Some(device.label.trim())
        .filter(|l| !l.is_empty())
        .or_else(|| {
            device
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
        })
        .map_or_else(|| format!("Device {}", idx + 1), ToOwned::to_owned);
    let seen = device.last_seen.as_ref().map_or_else(
        || "Never connected".to_owned(),
        |ts| format!("Last seen {}", format_proto_ts(ts.seconds, ts.nanos)),
    );
    let platform = device.platform_key.trim();
    let detail = if platform.is_empty() {
        seen
    } else {
        let platform = match platform {
            "macos" => "macOS",
            "ios" => "iOS",
            "android" => "Android",
            "linux" => "Linux",
            "windows" => "Windows",
            other => other,
        };
        format!("{platform}, {}", seen.to_lowercase().replace("utc", "UTC"))
    };
    let control = if device.revoked {
        components::state_pill("Access removed", Tone::Neutral.fg(), Tone::Neutral.fill())
            .into_any_element()
    } else {
        components::disabled_cta(
            SharedString::from(format!("revoke-disabled-{idx}-{label}")),
            "Remove access",
            LINK_UNAVAILABLE,
        )
        .into_any_element()
    };
    setting_row(label, Some(detail.into()), control, bump)
}
