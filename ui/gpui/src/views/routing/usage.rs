//! Usage: scope switch, metric tiles and the token breakdown.

use super::usage_subject::Subject;
use super::*;
use crate::views::settings::page::usage_width;
use crate::views::settings::parts::page_title;

const FOUR_TILES_MIN: f32 = 880.0;
const BAR_H: f32 = 10.0;

fn empty_scope(id: &'static str, title: &'static str, body: &'static str) -> Div {
    components::card()
        .debug_selector(move || id.to_owned())
        .child(components::empty_state("activity", title, body))
}

fn render_thread(
    session: &DesktopSession,
    columns: u16,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let snapshot = &session.snapshot;
    let mission_id = &session.active_mission_id;
    let (fingerprint, breakdown) = cached_roi_inputs(snapshot, mission_id);
    ensure_roi_fetched(session, fingerprint, cx);
    let summary = snapshot.roi_summaries.get(mission_id);
    let failed = roi_fetch_failed(mission_id).then(|| {
        notice(
            components::Tone::Warn,
            "Couldn't read this thread's spend and savings. Trying again shortly.",
            bump,
        )
        .debug_selector(|| "usage-roi-failed".to_owned())
    });
    let cards = roi_cards(summary, &breakdown, !snapshot.usage_pages_complete);
    col()
        .gap(px(16.0))
        .children(failed)
        .child(render_tiles(cards, columns, bump))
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
}

fn render_measured(
    eff: &DelegationEfficiency,
    scope: UsageScope,
    columns: u16,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let label = usage_scope_label(scope);
    let note = if eff.usage_pages_complete {
        label.to_owned()
    } else {
        format!("{label}, still loading")
    };
    col()
        .gap(px(16.0))
        .child(render_tiles(
            scoped_usage_metrics(eff, &note),
            columns,
            bump,
        ))
        .child(render_breakdown(
            eff.actual_total_tokens,
            scoped_segments(eff),
            bump,
        ))
        .child(usage_detail::render_efficiency(eff, bump, cx))
}

pub(in crate::views) fn render_usage(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let columns = if usage_width(layout) >= FOUR_TILES_MIN {
        4
    } else {
        2
    };
    let subject = Subject::of(session, cx);
    let scope = subject.scope();
    let body = match &subject {
        Subject::Thread(Some(_)) => render_thread(session, columns, bump, cx),
        Subject::Thread(None) => empty_scope(
            "usage-thread-empty",
            "No thread open",
            "Open a thread to see what it used, or pick another scope above.",
        ),
        Subject::Agent(None) => empty_scope(
            "usage-agent-empty",
            "No agent selected",
            "Open an agent to see what it used, or pick another scope above.",
        ),
        Subject::Account(None) => empty_scope(
            "usage-account-empty",
            "No accounts yet",
            "Add an account in Settings, or pick another scope above.",
        ),
        Subject::Provider(None) => empty_scope(
            "usage-provider-empty",
            "No providers yet",
            "Add an account in Settings, or pick another scope above.",
        ),
        Subject::Agent(Some(choice))
        | Subject::Account(Some(choice))
        | Subject::Provider(Some(choice)) => {
            let eff = scoped_delegation_efficiency(&session.snapshot, scope, &choice.key);
            render_measured(&eff, scope, columns, bump, cx)
        }
    };
    col()
        .gap(px(20.0))
        .child(page_title(
            "Usage",
            Some("Tokens, spend and savings.".into()),
            None,
            bump,
        ))
        .child(usage_subject::render_subject(session, &subject, bump, cx))
        .child(body)
}

fn render_tiles(cards: [RoiCard; 4], columns: u16, bump: f32) -> Div {
    div()
        .grid()
        .grid_cols(columns)
        .gap(px(12.0))
        .children(cards.map(|card| {
            let selector = format!("usage-tile:{}:{}", card.label, card.value);
            components::card()
                .debug_selector(move || selector)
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
        .debug_selector(|| "usage-breakdown".to_owned())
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
