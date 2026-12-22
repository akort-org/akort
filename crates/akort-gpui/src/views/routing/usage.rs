//! Usage: scope switch, metric tiles and the token breakdown.

use super::*;
use crate::views::settings::nav::content_width;

const FOUR_TILES_MIN: f32 = 880.0;
const BAR_H: f32 = 10.0;

/// The open agent, else the selected one, else the thread's coordinator, with its title.
pub(super) fn measured_agent(session: &DesktopSession) -> Option<(String, String)> {
    let id = session
        .inline_agent
        .as_ref()
        .map(|t| t.agent_id.clone())
        .or_else(|| session.selected_agent_id.clone())
        .or_else(|| session.coordinator_agent_id())
        .filter(|id| !id.is_empty())?;
    let agent = session.snapshot.agents.get(&id)?;
    let title = if agent.title.trim().is_empty() {
        "Untitled agent".to_owned()
    } else {
        agent.title.clone()
    };
    Some((id, title))
}

fn empty_scope(
    content: Div,
    id: &'static str,
    title: &'static str,
    body: impl Into<SharedString>,
) -> AnyElement {
    let empty = components::card()
        .id(id)
        .debug_selector(move || id.to_owned())
        .child(components::empty_state("user-round", title, body));
    page_scroll("usage-scroll", frame::PAGE_W, content.child(empty)).into_any_element()
}

pub(super) fn render_usage(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let snapshot = &session.snapshot;
    let (scope, selected_harness, selected_account) = {
        let st = ui_state().lock();
        (
            st.usage_scope,
            st.selected_harness.clone(),
            st.selected_account.clone(),
        )
    };
    let selected_harness =
        providers::resolve_provider(snapshot, &selected_harness).unwrap_or(selected_harness);
    let account_key =
        resolve_selected_account_key(snapshot, &selected_harness, selected_account.as_deref());
    let agent = measured_agent(session);
    let heading = match scope {
        UsageScope::Tree => session.active_mission().map(|m| m.title.clone()),
        UsageScope::Thread => agent.as_ref().map(|(_, title)| title.clone()),
        UsageScope::Account | UsageScope::Provider => None,
    };
    let content = col()
        .gap(px(16.0))
        .child(render_scopes(heading, scope, bump, cx));

    if scope == UsageScope::Thread && agent.is_none() {
        return empty_scope(
            content,
            "usage-agent-empty",
            "No agent selected",
            "Open an agent to see what it used, or pick another scope above.",
        );
    }

    if scope == UsageScope::Account && account_key.is_none() {
        let label = providers::provider_label(snapshot, &selected_harness);
        return empty_scope(
            content,
            "usage-account-empty",
            "No accounts for this provider",
            format!("Connect a {label} account, or pick another scope above."),
        );
    }

    let mut width = content_width(layout) - 40.0;
    if matches!(scope, UsageScope::Account | UsageScope::Provider) {
        width -= LIST_W;
    }
    let columns = if width >= FOUR_TILES_MIN { 4 } else { 2 };

    let content = if scope == UsageScope::Tree {
        let (fingerprint, breakdown) = cached_roi_inputs(snapshot, &session.active_mission_id);
        ensure_roi_fetched(session, fingerprint, cx);
        let summary = snapshot.roi_summaries.get(&session.active_mission_id);
        content
            .child(render_tiles(
                roi_cards(summary, &breakdown, !snapshot.usage_pages_complete),
                columns,
                bump,
            ))
            .child(render_breakdown(
                breakdown.total(),
                breakdown.segments(),
                bump,
            ))
            .child(usage_detail::render_methodology(
                roi_drawer(summary),
                bump,
                cx,
            ))
    } else {
        let eff = scoped_delegation_efficiency(
            snapshot,
            scope,
            agent.as_ref().map(|(id, _)| id.as_str()),
            account_key.as_deref(),
            &selected_harness,
        );
        let spend_note = if eff.usage_pages_complete || eff.actual_total_tokens == 0 {
            usage_scope_label(scope).to_owned()
        } else {
            format!("{}, still loading", usage_scope_label(scope))
        };
        content
            .child(render_tiles(
                scoped_usage_metrics(&eff, &spend_note),
                columns,
                bump,
            ))
            .child(render_breakdown(
                eff.actual_total_tokens,
                scoped_segments(&eff),
                bump,
            ))
            .child(usage_detail::render_efficiency_card(&eff, bump))
    };
    page_scroll("usage-scroll", frame::PAGE_W, content).into_any_element()
}

fn render_scopes(
    heading: Option<String>,
    scope: UsageScope,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let segments = components::segmented(
        [
            (UsageScope::Tree, "Thread"),
            (UsageScope::Thread, "Agent"),
            (UsageScope::Account, "Account"),
            (UsageScope::Provider, "Provider"),
        ]
        .map(|(target, label)| {
            components::segment(
                SharedString::from(format!("usage-scope-{label}")),
                label,
                scope == target,
            )
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                ui_state().lock().usage_scope = target;
                cx.notify();
            }))
        }),
    );
    let mut line = row().justify_between().gap(px(16.0));
    line = line.child(row().flex_1().children(heading.map(|title| {
        components::heading(theme::size::HEADING + bump, title)
            .min_w_0()
            .truncate()
    })));
    line.child(segments)
}

fn render_tiles(cards: [RoiCard; 4], columns: u16, bump: f32) -> Div {
    div()
        .grid()
        .grid_cols(columns)
        .gap(px(12.0))
        .children(cards.map(|card| {
            components::card()
                .gap(px(6.0))
                .p(px(16.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    card.label,
                ))
                .child(components::heading(18.0 + bump, card.value).line_height(px(26.0 + bump)))
                .children(card.sub.into_iter().map(|line| {
                    components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, line)
                        .line_height(px(17.0 + bump))
                }))
        }))
}

fn scoped_segments(eff: &DelegationEfficiency) -> Vec<UsageSegment> {
    let total = eff.actual_total_tokens;
    let output = total
        .saturating_sub(eff.actual_cached_tokens)
        .saturating_sub(eff.actual_input_tokens);
    [
        ("Cached", theme::RUNNING_DOT, eff.actual_cached_tokens),
        ("Input", theme::PRIMARY, eff.actual_input_tokens),
        ("Output", theme::ACCENT, output),
    ]
    .map(|(label, color, tokens)| UsageSegment {
        label,
        color,
        tokens,
        frac: (tokens as f32 / total.max(1) as f32).clamp(0.0, 1.0),
    })
    .into()
}

fn render_breakdown(total: u64, segments: Vec<UsageSegment>, bump: f32) -> Div {
    let segments: Vec<UsageSegment> = segments.into_iter().filter(|s| s.tokens > 0).collect();
    let card = components::card()
        .gap(px(14.0))
        .p(px(16.0))
        .child(components::title(
            theme::size::NODE_TITLE + bump,
            "Where the tokens went",
        ));
    if segments.is_empty() {
        return card.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "No tokens recorded yet.",
        ));
    }
    let last = segments.len() - 1;
    let bar = row()
        .w_full()
        .h(px(BAR_H))
        .gap(px(2.0))
        .children(segments.iter().enumerate().map(|(idx, seg)| {
            let mut part = div()
                .h_full()
                .min_w(px(BAR_H / 2.0))
                .w(relative(seg.frac))
                .bg(seg.color);
            if idx == 0 {
                part = part.rounded_l(px(BAR_H / 2.0));
            }
            if idx == last {
                part = part.rounded_r(px(BAR_H / 2.0));
            }
            part
        }));
    let legend =
        row()
            .flex_wrap()
            .gap_x(px(24.0))
            .gap_y(px(8.0))
            .children(segments.into_iter().map(|seg| {
                let share = (seg.tokens as f64 * 100.0 / total.max(1) as f64).round() as u32;
                row()
                    .gap(px(8.0))
                    .child(div().flex_none().size(px(8.0)).rounded_full().bg(seg.color))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::BODY,
                        seg.label,
                    ))
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        format!("{share}%, {}", format_tokens(seg.tokens)),
                    ))
            }));
    card.child(bar).child(legend)
}
