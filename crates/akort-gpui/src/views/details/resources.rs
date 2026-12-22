//! Machine load, running commands and shared build slots.

use super::*;

pub(super) fn render_resources(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if !session.is_shadow() {
        return components::empty_state(
            "cpu",
            "No resource data yet",
            "This machine isn't reporting its load, running commands or build slots.",
        )
        .into_any_element();
    }
    let (gpu_acquired, compile_released) = cx
        .try_global::<DetailsUiState>()
        .map(|s| (s.gpu_acquired, s.compile_released))
        .unwrap_or_default();

    let metrics = [
        ("CPU", "41%", 0.41_f32),
        ("Memory", "68%", 0.68_f32),
        ("Swap", "2%", 0.02_f32),
        ("North left", "62%", 0.62_f32),
    ];
    let telemetry = div().flex().flex_row().flex_none().gap(px(12.0)).children(
        metrics
            .into_iter()
            .map(|(label, value, frac)| metric_tile(label, value, frac, bump)),
    );

    let commands = card()
        .child(section_header("Running commands", bump))
        .child(command_row(
            "cargo test -p delivery",
            "Map view",
            "pid 4411 · This Mac",
            badge("Running · 06:43", components::Tone::Positive, bump),
            bump,
        ))
        .child(components::hairline_h())
        .child(command_row(
            "cargo build -p events",
            "Events",
            "pid 4420 · This Mac",
            badge("Stuck · 12:08", components::Tone::Danger, bump),
            bump,
        ));

    let compile = if compile_released {
        ("Compile", "Released", "compile 0/2", false)
    } else {
        (
            "Compile",
            "Map view, Events · 2 waiting",
            "compile 2/2 · held 06:12",
            true,
        )
    };
    let gpu = if gpu_acquired {
        ("GPU", "Replay tests", "gpu 1/1 · held 00:01", true)
    } else {
        ("GPU", "Free on Studio", "gpu 0/1", false)
    };
    let release = components::danger_button(
        "details-force-release",
        if compile_released {
            "Restore slot"
        } else {
            "Force release"
        },
    )
    .debug_selector(|| "details-force-release".to_owned())
    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
        let ui = cx.default_global::<DetailsUiState>();
        ui.compile_released = !ui.compile_released;
        cx.notify();
    }));
    let acquire = components::primary_button(
        "details-acquire-lease",
        if gpu_acquired {
            "Release GPU"
        } else {
            "Reserve GPU"
        },
    )
    .debug_selector(|| "details-acquire-lease".to_owned())
    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
        let ui = cx.default_global::<DetailsUiState>();
        ui.gpu_acquired = !ui.gpu_acquired;
        cx.notify();
    }));

    let slots = card()
        .child(
            section_header("Shared build slots", bump).child(
                div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .gap(px(8.0))
                    .child(release)
                    .child(acquire),
            ),
        )
        .child(slot_row(compile, bump))
        .child(components::hairline_h())
        .child(slot_row(
            (
                "Build",
                "Map view",
                "cargo-build 1/1 · held 12:08 · This Mac",
                true,
            ),
            bump,
        ))
        .child(components::hairline_h())
        .child(slot_row(gpu, bump));

    page("details-resources-scroll")
        .child(page_body().child(telemetry).child(commands).child(slots))
        .into_any_element()
}

/// Load turns amber past 85%; below that every tile reads the same.
fn metric_tile(label: &'static str, value: &'static str, frac: f32, bump: f32) -> gpui::Div {
    let fill = if frac > 0.85 {
        AgentState::NeedsYou.color()
    } else {
        theme::WAITING_DOT
    };
    components::card()
        .flex_1()
        .gap(px(8.0))
        .p(px(14.0))
        .child(components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, label).truncate())
        .child(components::heading(18.0 + bump, value))
        .child(components::progress_bar(frac, fill))
}

fn command_row(
    command: &str,
    owner: &str,
    technical: &str,
    status: gpui::Div,
    bump: f32,
) -> gpui::Div {
    let command = components::mono(theme::size::CHROME + bump, theme::INK, command.to_owned());
    status_row(command, owner, technical, status, bump)
}

fn slot_row(
    (name, holders, technical, busy): (&'static str, &str, &str, bool),
    bump: f32,
) -> gpui::Div {
    let status = if busy {
        badge("In use", components::Tone::Neutral, bump)
    } else {
        badge("Available", components::Tone::Positive, bump)
    };
    status_row(
        components::title(theme::size::CHROME + bump, name),
        holders,
        technical,
        status,
        bump,
    )
}
