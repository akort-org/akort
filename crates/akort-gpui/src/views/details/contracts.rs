//! Contracts and artifacts.

use super::*;

pub(super) fn render_contracts(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if !session.is_shadow() {
        return render_live_contracts(session, bump, cx);
    }
    let contracts = [
        (
            "C1 Position",
            "PositionEvent { courier_id, lat, lng, ts }",
            "Verified",
            true,
        ),
        (
            "C2 StreamFrame",
            "Monotonic sequence & heartbeat envelope",
            "Verified",
            true,
        ),
        (
            "C3 FallbackMarker",
            "Offline last-known pin contract",
            "In review",
            false,
        ),
        (
            "C4 ReplayCase",
            "Deterministic 8-case route fixture",
            "Verified",
            true,
        ),
        (
            "C5 ExportDay",
            "Local-day boundary invariant",
            "Pending",
            false,
        ),
        (
            "C6 bind_feed",
            "Client map subscription hook",
            "Verified",
            true,
        ),
    ];

    let artifacts = [
        ("replay.json · 8 cases", "48 KB · head b21a4dc"),
        ("offline-route.mp4 · 00:42", "3.4 MB · Map view"),
        ("ios-replay.log · 148 lines", "14 KB · iOS tests"),
    ];

    let mut column = page_body();
    if session.is_paused() {
        column = column.child(paused_card("Paused · 6 checkpoints saved", bump, cx));
    }

    let mut contracts_card = card().child(section_header("Contracts", bump));
    for (index, (name, summary, status, verified)) in contracts.into_iter().enumerate() {
        if index > 0 {
            contracts_card = contracts_card.child(components::hairline_h());
        }
        let tone = if verified {
            components::Tone::Positive
        } else {
            components::Tone::Neutral
        };
        contracts_card = contracts_card.child(status_row(
            components::title(theme::size::CHROME + bump, name),
            summary,
            "",
            badge(status, tone, bump),
            bump,
        ));
    }

    let mut artifacts_card = card().child(
        section_header("Artifacts", bump).child(
            components::ghost_button("details-open-design-inspector", "Open design inspector")
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    open_design_inspector(s, None, cx);
                })),
        ),
    );
    for (index, (name, meta)) in artifacts.into_iter().enumerate() {
        if index > 0 {
            artifacts_card = artifacts_card.child(components::hairline_h());
        }
        artifacts_card = artifacts_card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    components::mono(theme::size::CHROME_SMALL + bump, theme::INK, name)
                        .min_w_0()
                        .truncate(),
                )
                .child(
                    components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, meta)
                        .flex_none(),
                ),
        );
    }

    let verification_note = card().child(section_header("Verification", bump)).child(
        components::text(
            theme::size::CHROME + bump,
            theme::MUTED,
            "All verified contracts match exact head b21a4dc. C3 FallbackMarker and C5 ExportDay remain gated until review and replay checks complete.",
        )
        .line_height(px(20.0 + bump)),
    );

    page("details-contracts-scroll")
        .child(
            column
                .child(contracts_card)
                .child(artifacts_card)
                .child(verification_note),
        )
        .into_any_element()
}

fn render_live_contracts(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let empty = components::empty_state(
        "file-text",
        "No contracts yet",
        "This thread isn't reporting contracts or artifacts.",
    );
    if !session.is_paused() {
        return empty.into_any_element();
    }
    page("details-contracts-scroll")
        .flex()
        .flex_col()
        .child(page_body().child(paused_card("Paused", bump, cx)))
        .child(empty)
        .into_any_element()
}

fn paused_card(label: &'static str, bump: f32, cx: &mut Context<DesktopSession>) -> gpui::Div {
    components::card()
        .flex_none()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(12.0))
        .border_color(theme::BORDER_AMBER)
        .child(badge(label, components::Tone::Warn, bump))
        .child(
            components::primary_button("details-resume-tree", "Resume thread")
                .debug_selector(|| "details-resume-tree".to_owned())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.pause_or_resume_tree(cx);
                })),
        )
}
