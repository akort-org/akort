//! Batch dividers, folded batches and the portrait Needs you strip.

use super::*;

pub(crate) fn batch_progress_label(done: u64, required: u64) -> String {
    if required > 0 && done >= required {
        format!("All {required} leads done")
    } else {
        format!("Waiting on {done}/{required} leads")
    }
}

pub(super) fn render_batch_divider(
    title: impl Into<SharedString>,
    status: Option<String>,
    bump: f32,
) -> AnyElement {
    let label = |text: SharedString| {
        components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, text)
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(12.0))
        .child(label(title.into()).flex_none())
        .child(components::hairline_h().flex_1())
        .children(status.map(|status| label(status.into()).min_w_0().truncate()))
        .into_any_element()
}

pub(super) fn render_needs_you_strip(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let open = session.requests_in(&session.tab_needs_scope());
    let count = open.len();
    let request = open.into_iter().next()?;
    let single_id = (count == 1)
        .then(|| request.r#ref.as_ref().map(|r| r.id.clone()))
        .flatten()
        .filter(|id| !id.is_empty());
    let source = session
        .agent(&request.source_id)
        .map(|a| a.title.as_str())
        .filter(|title| !title.is_empty());
    let summary = match source {
        Some(source) => format!("{count} Needs you · {source}"),
        None => format!("{count} Needs you"),
    };
    let amber = AgentState::NeedsYou.color();

    Some(
        div()
            .id("coordinator-needs-you-strip")
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .h(px(NEEDS_YOU_STRIP_H))
            .overflow_hidden()
            .gap(px(8.0))
            .px(px(10.0))
            .rounded(px(theme::radius::BTN))
            .bg(theme::STATUS_WARN)
            .border_1()
            .border_color(theme::BORDER_AMBER)
            .hover(|s| s.border_color(amber))
            .cursor_pointer()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .child(components::icon(
                        AgentState::NeedsYou.icon_name(),
                        13.0,
                        amber,
                    ))
                    .child(
                        components::text(theme::size::CHROME_SMALL + bump, theme::INK, summary)
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    ),
            )
            .child(components::icon("chevron-right", 14.0, amber))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                if let Some(ref id) = single_id {
                    s.open_request(id, cx);
                } else {
                    s.set_tab(PanelTab::NeedsYou, cx);
                }
            }))
            .into_any_element(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_folded_wave(
    session: &DesktopSession,
    thread_id: &str,
    wave_id: &str,
    title: &str,
    summary: &str,
    expanded: bool,
    ui: Option<&Entity<CoordinatorUiState>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ui_clone = ui.cloned();
    let wid = wave_id.to_owned();
    let row = div()
        .id(SharedString::from(format!("folded-wave-{wave_id}")))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(8.0))
        .h(px(36.0))
        .px(px(12.0))
        .rounded(px(theme::radius::BTN))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::HAIRLINE)
        .hover(|s| s.bg(theme::PANEL).border_color(theme::CARD_EDGE))
        .cursor_pointer()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .overflow_hidden()
                .gap(px(8.0))
                .child(components::icon(
                    if expanded {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    13.0,
                    theme::TERTIARY,
                ))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        title.to_owned(),
                    )
                    .min_w_0()
                    .truncate(),
                ),
        )
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                summary.to_owned(),
            )
            .flex_none(),
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            if let Some(ui_entity) = &ui_clone {
                ui_entity.update(cx, |s, cx| {
                    s.toggle_wave(&wid);
                    cx.notify();
                });
            }
        }));

    if !expanded {
        return row.into_any_element();
    }

    let window = session.snapshot.transcript.thread(thread_id);
    let mut turns: Vec<String> = window
        .into_iter()
        .flat_map(|window| window.rows())
        .filter(|item| item.wave_id == wave_id)
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.clone()),
            _ => None,
        })
        .collect();
    let total = turns.len();
    let truncated = total.saturating_sub(EXPANDED_WAVE_LIMIT);
    turns.truncate(EXPANDED_WAVE_LIMIT);

    let mut list =
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(theme::radius::BTN))
            .bg(theme::NAV)
            .border_1()
            .border_color(theme::HAIRLINE)
            .children(turns.into_iter().map(|line| {
                components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, line)
            }));
    if truncated > 0 {
        list = list.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            format!("{truncated} more earlier turns"),
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(row)
        .child(list)
        .into_any_element()
}
