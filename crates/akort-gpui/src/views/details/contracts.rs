//! Contracts and artifacts.

use std::collections::BTreeMap;

use super::live::{self, Contracts};
use super::*;
use crate::views::plan::labels::plan_node_title;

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
    let view = live::watch::<Contracts>(session, cx);
    let mut body = page_body();
    if session.is_paused() {
        body = body.child(paused_card("Paused", bump, cx));
    }
    let body = match live::ready(&view, cx) {
        Err(instead) => body.child(instead),
        Ok(contracts) => {
            let body = body.children(live::notices(&view, bump, cx));
            if contracts.0.rows.is_empty() {
                body.child(components::empty_state(
                    "file-text",
                    "No contracts yet",
                    "No agent in this thread has published a contract.",
                ))
            } else {
                body.child(contract_list(session, &contracts.0.rows, bump))
            }
        }
    };
    page("details-contracts-scroll")
        .child(body)
        .into_any_element()
}

/// By name, newest version first.
fn contract_list(session: &DesktopSession, rows: &[v1::Contract], bump: f32) -> gpui::Div {
    let mut by_name: BTreeMap<&str, Vec<&v1::Contract>> = BTreeMap::new();
    for contract in rows {
        by_name.entry(&contract.name).or_default().push(contract);
    }
    let mut list = card().child(section_header("Published contracts", bump));
    for versions in by_name.values_mut() {
        versions.sort_by_key(|contract| std::cmp::Reverse(contract.version));
        let latest = versions[0].version;
        for contract in versions.iter() {
            let version = format!("v{}", contract.version);
            let status = match (versions.len(), contract.version == latest) {
                (1, _) => badge(version, components::Tone::Neutral, bump),
                (_, true) => badge(
                    format!("Latest · {version}"),
                    components::Tone::Positive,
                    bump,
                ),
                (_, false) => badge(
                    format!("Older · {version}"),
                    components::Tone::Neutral,
                    bump,
                ),
            };
            list = list.child(components::hairline_h()).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(status_row(
                        components::title(theme::size::CHROME + bump, contract.name.clone()),
                        &publisher(session, contract),
                        "",
                        status,
                        bump,
                    ))
                    .child(
                        components::mono(
                            theme::size::CHROME_SMALL + bump,
                            theme::TERTIARY,
                            signature(contract),
                        )
                        .truncate(),
                    ),
            );
        }
    }
    list
}

fn publisher(session: &DesktopSession, contract: &v1::Contract) -> String {
    let id = contract.publisher_node_id.as_str();
    match session.snapshot.plan_nodes.get(id) {
        Some(node) => format!("Published by {}", plan_node_title(node)),
        None if id.is_empty() => "Publisher not recorded".to_owned(),
        None => format!("Published by {id}, which isn't in the loaded plan"),
    }
}

fn signature(contract: &v1::Contract) -> String {
    match contract.signature_ref.as_ref().filter(|r| !r.id.is_empty()) {
        Some(r) => format!("{} {} · revision {}", r.kind, r.id, r.revision),
        None => "No signature recorded".to_owned(),
    }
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
