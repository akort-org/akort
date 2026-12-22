//! Provider registry: what can be connected, custom providers and local endpoints.

use super::*;
use crate::components::Tone;

const CONNECT_UNAVAILABLE: &str = "Connecting a provider from the app is not available yet";

fn verified_pill(harness: &v1::Harness) -> Div {
    let (label, tone) = if harness.handshake_verified {
        ("Verified", Tone::Positive)
    } else {
        ("Not verified", Tone::Neutral)
    };
    components::state_pill(label, tone.fg(), tone.fill())
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn harness_detail(harness: &v1::Harness) -> Option<SharedString> {
    let mut parts = Vec::new();
    if harness.model_count > 0 {
        parts.push(plural(harness.model_count, "model", "models"));
    }
    if harness.account_count > 0 {
        parts.push(plural(harness.account_count, "account", "accounts"));
    }
    (!parts.is_empty()).then(|| parts.join(", ").into())
}

fn group(title: &'static str, count: usize, rows: Vec<AnyElement>, bump: f32) -> Div {
    components::card()
        .child(card_header(title, Some(count.to_string().into()), bump))
        .child(divided(rows))
}

pub(super) fn render_registry(
    session: &DesktopSession,
    bump: f32,
    _cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let harnesses = &session.snapshot.harnesses;
    let with_connection = |wanted: v1::HarnessConnection| {
        harnesses
            .values()
            .filter(move |h| h.connection == Some(wanted as i32))
    };
    let available: Vec<&v1::Harness> = with_connection(v1::HarnessConnection::Available).collect();
    let custom: Vec<&v1::Harness> = with_connection(v1::HarnessConnection::Connected)
        .filter(|h| h.adapter_key == "acp")
        .collect();
    let local: Vec<&v1::Harness> = with_connection(v1::HarnessConnection::Connected)
        .filter(|h| h.harness_key == HARNESS_LOCAL_V1)
        .collect();

    let header = row()
        .justify_between()
        .gap(px(16.0))
        .child(title_block(
            "Connect more providers",
            Some("Coding agents and local models your threads can run on.".into()),
            bump,
        ))
        .child(components::disabled_cta(
            "acp-connect",
            "Connect a provider",
            CONNECT_UNAVAILABLE,
        ));
    let mut content = col().gap(px(16.0)).child(header);
    if available.is_empty() && custom.is_empty() && local.is_empty() {
        return page_scroll(
            "registry-scroll",
            frame::PAGE_W,
            content.child(components::card().child(components::empty_state(
                "blocks",
                "No providers registered",
                "Providers known to this machine appear here.",
            ))),
        )
        .into_any_element();
    }

    if !available.is_empty() {
        let rows = available
            .iter()
            .map(|h| {
                setting_row(
                    h.label.clone(),
                    harness_detail(h),
                    components::metadata(theme::size::CHROME_SMALL + bump, "Not connected"),
                    bump,
                )
                .into_any_element()
            })
            .collect();
        content = content.child(group("Available", available.len(), rows, bump));
    }
    if !custom.is_empty() {
        let rows = custom
            .iter()
            .map(|h| {
                let detail = harness_detail(h).unwrap_or_else(|| {
                    if h.permission_reviewed {
                        "Permissions reviewed".into()
                    } else {
                        "Permissions not reviewed yet".into()
                    }
                });
                setting_row(h.label.clone(), Some(detail), verified_pill(h), bump)
                    .into_any_element()
            })
            .collect();
        content = content.child(group("Custom (ACP)", custom.len(), rows, bump));
    }
    if !local.is_empty() {
        let rows = local
            .iter()
            .map(|h| {
                setting_row(
                    h.label.clone(),
                    Some("Works with llama-server, vLLM, SGLang, MLX, LM Studio and Ollama. No cloud sign-in.".into()),
                    verified_pill(h),
                    bump,
                )
                .into_any_element()
            })
            .collect();
        content = content.child(group("Local models", local.len(), rows, bump));
    }
    page_scroll("registry-scroll", frame::PAGE_W, content).into_any_element()
}
