//! The open pull request guide: ordered steps a reviewer can follow.

use super::*;

pub(super) fn step_count(n: usize) -> String {
    match n {
        1 => "1 step".into(),
        n => format!("{n} steps"),
    }
}

fn update_button(guide: &PrGuideSummaryRow, cx: &mut Cx) -> AnyElement {
    let id = SharedString::from(format!("docs-pr-reaudit-{}", guide.pr_id));
    let label = if guide.entry_count == 0 {
        "Write guide"
    } else {
        "Update guide"
    };
    if guide.head_sha.is_empty() {
        return components::disabled_cta(id, label, "This pull request has no commit yet")
            .into_any_element();
    }
    let (pr_id, head) = (guide.pr_id.clone(), guide.head_sha.clone());
    let button = if guide.entry_count == 0 {
        components::primary_button(id, label)
    } else {
        components::secondary_button(id, label)
    };
    button
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            session.generate_pr_guide(&pr_id, &head, cx);
        }))
        .into_any_element()
}

fn render_step(entry: &v1::GuideEntry, number: usize, bump: f32) -> Div {
    let mut body = col(6.0).flex_1().child(components::title(
        size::NODE_TITLE + bump,
        entry.title.clone(),
    ));
    if !entry.summary.is_empty() {
        body = body.child(
            components::text(
                size::CONVERSATION + bump,
                theme::BODY,
                entry.summary.clone(),
            )
            .line_height(px(size::CONVERSATION_LINE + bump)),
        );
    }
    if let Some(quote) = entry.quote.as_ref().filter(|q| !q.path.is_empty()) {
        body = body.child(
            components::mono(
                size::MONO_COUNTER + bump,
                theme::MUTED,
                format!("{}:{}-{}", quote.path, quote.start_line, quote.end_line),
            )
            .truncate(),
        );
    }
    if entry.red_before_green.is_some() {
        body = body.child(row(0.0).child(components::state_pill(
            "Tested: failed before, passes now",
            Tone::Positive.fg(),
            Tone::Positive.fill(),
        )));
    }
    components::card().p(px(16.0)).child(
        row(12.0)
            .items_start()
            .child(components::count_pill(number, Tone::Neutral))
            .child(body),
    )
}

pub(super) fn render_guide(
    session: &DesktopSession,
    guide: &PrGuideSummaryRow,
    bump: f32,
    cx: &mut Cx,
) -> AnyElement {
    let refresh_pr = guide.pr_id.clone();
    let refresh = components::ghost_button(
        SharedString::from(format!("docs-pr-refresh-{}", guide.pr_id)),
        "Refresh",
    )
    .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
        session.refresh_pr_guide(&refresh_pr, cx);
    }));
    let has_steps = guide.entry_count > 0;
    let mut meta = row(8.0).when(has_steps, |el| {
        el.child(components::text(
            size::CHROME_SMALL + bump,
            theme::MUTED,
            step_count(guide.entry_count),
        ))
    });
    if !guide.head_sha.is_empty() {
        meta = meta.child(components::mono(
            size::MONO_COUNTER + bump,
            theme::TERTIARY,
            guide.head_sha.chars().take(10).collect::<String>(),
        ));
    }
    if guide.stale {
        meta = meta.child(stale_pill());
    }
    let head = row(16.0)
        .items_start()
        .justify_between()
        .child(
            col(6.0)
                .flex_1()
                .child(components::heading(size::HEADING + bump, guide.pr_label.clone()).truncate())
                .child(meta),
        )
        .child(
            row(4.0)
                .flex_none()
                .child(refresh)
                .when(has_steps, |el| el.child(update_button(guide, cx))),
        );
    if !has_steps {
        return col(0.0)
            .size_full()
            .p(px(PAD))
            .child(head)
            .child(
                components::empty_state(
                    "git-pull-request",
                    "No guide for this pull request",
                    "A guide walks a reviewer through the change, one step at a time.",
                )
                .child(div().pt(px(8.0)).child(update_button(guide, cx))),
            )
            .into_any_element();
    }
    let steps: Vec<_> = session
        .snapshot
        .pr_guide(&guide.pr_id)
        .iter()
        .enumerate()
        .map(|(ix, entry)| render_step(entry, ix + 1, bump))
        .collect();
    reading_pane(
        "docs-guide-scroll",
        col(12.0).child(head.pb(px(8.0))).children(steps),
    )
}
