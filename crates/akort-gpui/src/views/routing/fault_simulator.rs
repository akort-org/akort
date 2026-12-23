//! Developer tool: injects faults into the simulated host.

use super::*;
use crate::components::Tone;
use crate::views::settings::widgets::disclosure;

/// Empty unless developer mode runs on the simulated host.
#[allow(dead_code, reason = "the App page shows it under Developer")]
pub(in crate::views) fn render_fault_simulator(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    if !(session.dev_mode && session.is_shadow()) {
        return div();
    }
    let north = || ACCOUNT_NORTH.to_owned();
    let faults = [
        (
            "sim-outage",
            "Outage",
            ScenarioInput::ProviderOutage {
                account_key: north(),
            },
        ),
        (
            "sim-429",
            "Brief rate limit",
            ScenarioInput::MicroRateLimit {
                account_key: north(),
                retry_after_ms: 4_000,
            },
        ),
        (
            "sim-macro",
            "Quota exhausted",
            ScenarioInput::MacroQuotaExhausted {
                account_key: north(),
            },
        ),
        (
            "sim-restore",
            "Restore",
            ScenarioInput::ProviderRecovered {
                account_key: north(),
            },
        ),
    ];
    components::card().child(disclosure(
        "dev-sim-disclosure",
        "Fault simulator",
        bump,
        cx,
        |cx| {
            col()
                .child(notice(
                    Tone::Warn,
                    "Injects faults into the simulated host.",
                    bump,
                ))
                .child(
                    row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .children(faults.map(|(id, label, input)| {
                            components::secondary_button(id, label).on_click(cx.listener(
                                move |s, _: &ClickEvent, _, cx| {
                                    s.inject_scenario(input.clone(), cx);
                                },
                            ))
                        })),
                )
        },
    ))
}
