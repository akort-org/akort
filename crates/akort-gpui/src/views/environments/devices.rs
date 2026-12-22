//! Paired devices, and where the open thread can move.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::{rows_card, setting_row, title_block};

const COLUMN_W: f32 = 960.0;

pub(super) fn render_paired_devices(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    ensure_paired_devices_fetched(session, cx);
    let devices: Vec<v1::Device> = ui_state()
        .lock()
        .paired_devices_cache
        .get(&session.snapshot.environment_id)
        .map(|(_, rows)| rows.clone())
        .unwrap_or_default();
    if devices.is_empty() {
        return components::empty_state(
            "monitor",
            "No paired devices",
            "Phones and computers you pair with this machine appear here.",
        )
        .into_any_element();
    }
    let rows: Vec<AnyElement> = devices
        .into_iter()
        .enumerate()
        .map(|(idx, device)| render_device(idx, &device, bump).into_any_element())
        .collect();
    let content = col()
        .gap(px(16.0))
        .child(title_block(
            "Devices that can open this workspace",
            None,
            bump,
        ))
        .child(rows_card(rows));
    page_scroll("env-paired-scroll", COLUMN_W, content).into_any_element()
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

pub(super) fn render_handoffs(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let Some(thread) = active_thread_title(session) else {
        return components::empty_state(
            "arrow-left-right",
            "No thread open",
            "Open a thread, then come back to move it to another machine.",
        )
        .into_any_element();
    };
    let current = &session.snapshot.environment_id;
    let current_name = session
        .snapshot
        .environments
        .get(current)
        .map(|e| e.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "this machine".to_owned());
    let targets: Vec<&v1::Environment> = live_environments(session, "")
        .into_iter()
        .filter(|env| env_id_of(env) != current)
        .collect();
    let mut content = col().gap(px(16.0)).child(title_block(
        format!("Move {thread}"),
        Some(
            format!(
                "It runs on {current_name} now. Agents pause, then continue on the machine you pick."
            )
            .into(),
        ),
        bump,
    ));
    if targets.is_empty() {
        content = content.child(components::card().child(components::empty_state(
            "monitor",
            "No other machines",
            "Connect another machine to move this thread there.",
        )));
        return page_scroll("env-handoffs-scroll", COLUMN_W, content).into_any_element();
    }
    let rows: Vec<AnyElement> = targets
        .into_iter()
        .map(|env| {
            let env_id = env_id_of(env).to_owned();
            let id = SharedString::from(format!("env-handoff-pick-{env_id}"));
            let control = if env.stale_since.is_some() {
                components::disabled_cta(id, "Move here", "This machine is offline")
                    .into_any_element()
            } else {
                components::secondary_button(id, "Move here")
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        machines::open_machine(s, &env_id, true, cx);
                    }))
                    .into_any_element()
            };
            setting_row(
                env.name.clone(),
                Some(env_summary(session, env).into()),
                control,
                bump,
            )
            .into_any_element()
        })
        .collect();
    page_scroll(
        "env-handoffs-scroll",
        COLUMN_W,
        content.child(rows_card(rows)),
    )
    .into_any_element()
}
