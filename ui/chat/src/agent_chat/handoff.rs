//! Context handoff copy and the one-line handoff row.

use super::header::{harness_display, route_model_label};
use super::message::inset;
use super::row_height::RowRef;
use super::*;

#[derive(Default)]
struct HandoffDisclosureState {
    overrides: HashMap<String, bool>,
}

impl Global for HandoffDisclosureState {}

fn handoff_disclosure_expanded(key: &str, default_open: bool, cx: &App) -> bool {
    cx.try_global::<HandoffDisclosureState>()
        .and_then(|s| s.overrides.get(key).copied())
        .unwrap_or(default_open)
}

fn toggle_handoff_disclosure(key: &str, default_open: bool, cx: &mut App) {
    let current = handoff_disclosure_expanded(key, default_open, cx);
    cx.default_global::<HandoffDisclosureState>()
        .overrides
        .insert(key.to_owned(), !current);
}

/// `None` when the notice records no reason.
pub(crate) fn handoff_reason_label(reason: Option<i32>) -> Option<&'static str> {
    Some(match v1::HandoffReason::try_from(reason?).ok()? {
        v1::HandoffReason::Manual => "Manual",
        v1::HandoffReason::Quota => "Auto · quota",
        v1::HandoffReason::Outage => "Auto · outage",
        v1::HandoffReason::Failback => "Switch back",
    })
}

pub(crate) fn handoff_cache_impact_label(impact: Option<i32>) -> &'static str {
    match impact.and_then(|raw| v1::CacheImpact::try_from(raw).ok()) {
        Some(v1::CacheImpact::Warm) => "Warm cache preserved",
        Some(v1::CacheImpact::Partial) => "Partial cache rebuild",
        Some(v1::CacheImpact::Cold) => "Prompt cache rebuilt on new provider",
        None => "Prompt cache impact unavailable",
    }
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

pub(crate) fn format_handoff_carried_line(notice: &v1::HandoffNotice) -> String {
    let policy = notice
        .context_policy
        .and_then(|raw| v1::ContextPolicy::try_from(raw).ok())
        .unwrap_or(v1::ContextPolicy::Compact);
    match policy {
        v1::ContextPolicy::Keep => match notice.summary_stats.as_ref() {
            Some(stats) if stats.tokens_after > 0 => format!(
                "Full context · {} retained",
                format_compact_tokens(stats.tokens_after)
            ),
            _ => "Full context requested".to_owned(),
        },
        v1::ContextPolicy::Compact => match notice.summary_stats.as_ref() {
            Some(stats) if stats.turns_compacted > 0 && stats.tokens_before > 0 => {
                let unit = if stats.turns_compacted == 1 {
                    "turn"
                } else {
                    "turns"
                };
                format!(
                    "Smart summary · {} {unit} compacted · {} → {}",
                    stats.turns_compacted,
                    format_compact_tokens(stats.tokens_before),
                    format_compact_tokens(stats.tokens_after),
                )
            }
            Some(stats) if stats.turns_compacted > 0 => {
                let unit = if stats.turns_compacted == 1 {
                    "turn"
                } else {
                    "turns"
                };
                format!("Smart summary · {} {unit} compacted", stats.turns_compacted)
            }
            Some(stats) if stats.tokens_after > 0 => format!(
                "Smart summary · {} retained",
                format_compact_tokens(stats.tokens_after)
            ),
            _ => "Smart summary requested".to_owned(),
        },
        v1::ContextPolicy::Fresh => match notice.summary_stats.as_ref() {
            Some(_) => "Fresh start · clean context".to_owned(),
            None => "Fresh start requested".to_owned(),
        },
    }
}

fn handoff_account_label(snapshot: &StoreSnapshot, account_key: &str) -> Option<String> {
    if account_key.is_empty() {
        return None;
    }
    Some(
        snapshot
            .accounts
            .get(account_key)
            .map(|a| a.label.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| account_key.to_owned()),
    )
}

/// The route's model without the provider's name in front of it, unless only "default" would be left.
fn short_route_model_label(snapshot: &StoreSnapshot, route: &v1::RouteTarget) -> Option<String> {
    let label = route_model_label(snapshot, route)?;
    let provider = harness_display(snapshot, &route.harness_key);
    let short = label
        .strip_prefix(provider.as_str())
        .filter(|_| !provider.is_empty())
        .and_then(|rest| rest.strip_prefix(" · ").or_else(|| rest.strip_prefix(' ')))
        .map(str::trim)
        .filter(|rest| !rest.is_empty() && !rest.eq_ignore_ascii_case("default"))
        .unwrap_or(label.trim());
    Some(match short {
        "Qwen4-35B-A3B" => "Qwen4-35B".to_owned(),
        other => other.to_owned(),
    })
}

fn format_handoff_endpoint(
    snapshot: &StoreSnapshot,
    route: Option<&v1::RouteTarget>,
    account_key: &str,
) -> String {
    let model = route.and_then(|r| route_model_label(snapshot, r));
    let account = handoff_account_label(snapshot, account_key);
    match (model, account) {
        (Some(m), Some(a)) => format!("{m} ({a})"),
        (Some(m), None) => m,
        (None, Some(a)) => a,
        (None, None) => "Default route".to_owned(),
    }
}

pub(crate) fn format_handoff_route_detail(
    snapshot: &StoreSnapshot,
    notice: &v1::HandoffNotice,
    time: &str,
) -> String {
    let from = format_handoff_endpoint(
        snapshot,
        notice.from_route.as_ref(),
        &notice.from_account_key,
    );
    let to = format_handoff_endpoint(snapshot, notice.to_route.as_ref(), &notice.to_account_key);
    let mut detail = format!("{from} → {to}");
    for part in handoff_reason_label(notice.reason)
        .into_iter()
        .chain((!time.is_empty()).then_some(time))
    {
        detail.push_str(" · ");
        detail.push_str(part);
    }
    detail
}

/// Disclosure rows for what the notice records; an unset policy or cache impact gets no row.
fn handoff_detail_rows(
    snapshot: &StoreSnapshot,
    notice: &v1::HandoffNotice,
    time: &str,
    concise: bool,
) -> Vec<(&'static str, String)> {
    let route = concise.then(|| ("Route", format_handoff_route_detail(snapshot, notice, time)));
    let carried = notice
        .context_policy
        .map(|_| ("Carried", format_handoff_carried_line(notice)));
    let cache = notice
        .cache_impact
        .map(|impact| ("Cache", handoff_cache_impact_label(Some(impact)).to_owned()));
    [route, carried, cache].into_iter().flatten().collect()
}

pub(crate) fn format_handoff_headline(
    snapshot: &StoreSnapshot,
    notice: &v1::HandoffNotice,
    time: &str,
) -> String {
    format!(
        "Context handoff · {}",
        format_handoff_route_detail(snapshot, notice, time)
    )
}

pub(crate) fn format_handoff_concise_headline(
    snapshot: &StoreSnapshot,
    notice: &v1::HandoffNotice,
) -> String {
    let same_model = match (notice.from_route.as_ref(), notice.to_route.as_ref()) {
        (Some(from), Some(to)) if !from.model_key.is_empty() && !to.model_key.is_empty() => {
            from.model_key == to.model_key && from.harness_key == to.harness_key
        }
        _ => false,
    };
    let from_account = handoff_account_label(snapshot, &notice.from_account_key);
    let to_account = handoff_account_label(snapshot, &notice.to_account_key);
    if same_model
        && let (Some(from_acc), Some(to_acc)) = (from_account.as_deref(), to_account.as_deref())
        && from_acc != to_acc
    {
        return format!("Context handoff · {from_acc} → {to_acc}");
    }
    let short_model = |route: Option<&v1::RouteTarget>| {
        route.and_then(|route| short_route_model_label(snapshot, route))
    };
    let from = short_model(notice.from_route.as_ref())
        .or(from_account)
        .unwrap_or_else(|| "Default".to_owned());
    let to = short_model(notice.to_route.as_ref())
        .or(to_account)
        .unwrap_or_else(|| "Default".to_owned());
    format!("Context handoff · {from} → {to}")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_handoff_divider(
    session: &DesktopSession,
    agent_id: &str,
    item_key: &str,
    notice: &v1::HandoffNotice,
    time: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_handoff_divider_inner(session, agent_id, item_key, notice, time, bump, false, cx)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_handoff_divider_concise(
    session: &DesktopSession,
    agent_id: &str,
    item_key: &str,
    notice: &v1::HandoffNotice,
    time: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_handoff_divider_inner(session, agent_id, item_key, notice, time, bump, true, cx)
}

#[allow(clippy::too_many_arguments)]
fn render_handoff_divider_inner(
    session: &DesktopSession,
    agent_id: &str,
    item_key: &str,
    notice: &v1::HandoffNotice,
    time: &str,
    bump: f32,
    concise: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let headline = if concise {
        format_handoff_concise_headline(&session.snapshot, notice)
    } else {
        format_handoff_headline(&session.snapshot, notice, time)
    };
    let details = handoff_detail_rows(&session.snapshot, notice, time, concise);
    let default_open = session.route_picker_open;
    let expanded = handoff_disclosure_expanded(item_key, default_open, cx);
    let route_view = resolve_agent_route_view(&session.snapshot, agent_id);
    let is_failback = notice.reason == Some(v1::HandoffReason::Failback as i32);
    let show_switch_back = route_view.can_switch_back && !is_failback;

    let toggle_key = item_key.to_owned();
    let toggle_agent = agent_id.to_owned();
    let failback_agent = agent_id.to_owned();

    let action = |id: String, label: &'static str| {
        components::ghost_button(SharedString::from(id), label)
            .h(px(24.0))
            .px(px(6.0))
            .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
    };
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(4.0))
        .child(components::icon("arrow-left-right", 13.0, theme::TERTIARY))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, headline)
                .flex_1()
                .min_w_0()
                .pl(px(4.0))
                .truncate(),
        )
        .children((!details.is_empty()).then(|| {
            action(format!("handoff-details-{item_key}"), "Details")
                .gap(px(4.0))
                .child(components::icon(
                    if expanded {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    12.0,
                    theme::TERTIARY,
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    toggle_handoff_disclosure(&toggle_key, default_open, cx);
                    if let Some(agent) = s.agent(&toggle_agent) {
                        RowRef::new(&agent.thread_id, &toggle_key).height_changed(cx);
                    }
                    cx.notify();
                }))
        }));

    if show_switch_back {
        row = row.child(
            action(format!("handoff-switch-back-{item_key}"), "Switch back").on_click(cx.listener(
                move |s, _: &ClickEvent, _, cx| {
                    s.failback_agent(&failback_agent, cx);
                },
            )),
        );
    }

    if !expanded || details.is_empty() {
        return inset(row);
    }

    let detail = |label: &'static str, value: String| {
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.0))
            .min_w_0()
            .child(
                components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, label)
                    .w(px(72.0))
                    .flex_none(),
            )
            .child(
                components::text(theme::size::CHROME_SMALL + bump, theme::BODY, value)
                    .flex_1()
                    .min_w_0(),
            )
    };
    inset(
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .child(row)
            .child(
                components::sub_card()
                    .w_full()
                    .gap(px(6.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .children(
                        details
                            .into_iter()
                            .map(|(label, value)| detail(label, value)),
                    ),
            ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_show_only_what_the_notice_records() {
        let snapshot = StoreSnapshot::default();
        let bare = v1::HandoffNotice {
            from_account_key: "studio".to_owned(),
            to_account_key: "north".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            handoff_detail_rows(&snapshot, &bare, "10:42", true),
            [("Route", "studio → north · 10:42".to_owned())]
        );
        assert!(handoff_detail_rows(&snapshot, &bare, "10:42", false).is_empty());

        let recorded = v1::HandoffNotice {
            reason: Some(v1::HandoffReason::Manual as i32),
            context_policy: Some(v1::ContextPolicy::Keep as i32),
            cache_impact: Some(v1::CacheImpact::Warm as i32),
            ..bare
        };
        assert_eq!(
            handoff_detail_rows(&snapshot, &recorded, "", true),
            [
                ("Route", "studio → north · Manual".to_owned()),
                ("Carried", "Full context requested".to_owned()),
                ("Cache", "Warm cache preserved".to_owned()),
            ]
        );
    }

    #[test]
    fn a_short_label_keeps_the_provider_when_only_default_would_be_left() {
        let mut snapshot = StoreSnapshot::default();
        let harness = v1::Harness {
            harness_key: "made-up".to_owned(),
            label: "Made Up".to_owned(),
            ..Default::default()
        };
        std::sync::Arc::make_mut(&mut snapshot.harnesses).insert("made-up".to_owned(), harness);
        for (model, short) in [
            ("Made Up default", "Made Up default"),
            ("Made Up", "Made Up"),
            ("Made Up Large", "Large"),
        ] {
            let route = v1::RouteTarget {
                harness_key: "made-up".to_owned(),
                model_key: model.to_owned(),
                ..Default::default()
            };
            assert_eq!(
                short_route_model_label(&snapshot, &route).as_deref(),
                Some(short)
            );
        }
    }
}
