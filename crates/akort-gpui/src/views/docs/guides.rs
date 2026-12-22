//! The open pull request guide: ordered steps a reviewer can follow.

use super::*;

pub(super) fn step_count(n: usize) -> String {
    match n {
        1 => "1 step".into(),
        n => format!("{n} steps"),
    }
}

fn generate_button(guide: &PrGuideSummaryRow, cx: &mut Cx) -> AnyElement {
    let id = SharedString::from(format!("docs-pr-reaudit-{}", guide.pr_id));
    let writing = guide.entry_count == 0;
    let label = if writing {
        "Write guide"
    } else {
        "Update guide"
    };
    if guide.head_sha.is_empty() {
        return components::disabled_cta(id, label, "This pull request has no commit yet")
            .into_any_element();
    }
    let (pr_id, head) = (guide.pr_id.clone(), guide.head_sha.clone());
    let button = if writing {
        components::primary_button(id, label).debug_selector(|| "docs-guide-write".to_owned())
    } else {
        components::secondary_button(id, label)
    };
    button
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            session.generate_pr_guide(&pr_id, &head, cx);
        }))
        .into_any_element()
}

fn read_again(guide: &PrGuideSummaryRow, label: &'static str, cx: &mut Cx) -> Stateful<Div> {
    let pr_id = guide.pr_id.clone();
    components::secondary_button(
        SharedString::from(format!("docs-pr-retry-{}", guide.pr_id)),
        label,
    )
    .debug_selector(|| "docs-guide-retry".to_owned())
    .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
        session.refresh_pr_guide(&pr_id, cx);
    }))
}

/// What the pane says while there are no steps to show; only a finished read proves the guide is missing.
fn render_no_steps(guide: &PrGuideSummaryRow, load: Option<&GuideLoad>, cx: &mut Cx) -> Div {
    let action = |button: AnyElement| div().pt(px(8.0)).child(button);
    match load {
        Some(GuideLoad::Loading) => components::empty_state(
            "git-pull-request",
            "Loading guide",
            "It appears here as soon as this computer answers.",
        ),
        Some(GuideLoad::Failed(reason)) => {
            components::empty_state("circle-x", "The guide could not be loaded", reason.clone())
                .child(action(read_again(guide, "Retry", cx).into_any_element()))
        }
        None => components::empty_state(
            "git-pull-request",
            "This guide may have changed",
            "Load it again to see the current steps.",
        )
        .child(action(
            read_again(guide, "Load guide", cx).into_any_element(),
        )),
        Some(GuideLoad::Loaded) => components::empty_state(
            "git-pull-request",
            "No guide for this pull request",
            "A guide walks a reviewer through the change, one step at a time.",
        )
        .child(action(generate_button(guide, cx))),
    }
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
    let load = session.pr_guide_load(&guide.pr_id);
    let has_steps = guide.entry_count > 0;
    let refresh_id = SharedString::from(format!("docs-pr-refresh-{}", guide.pr_id));
    let refresh = if load == Some(&GuideLoad::Loading) {
        components::disabled_cta(refresh_id, "Refreshing…", "Reading the guide")
    } else {
        let refresh_pr = guide.pr_id.clone();
        components::ghost_button(refresh_id, "Refresh").on_click(cx.listener(
            move |session, _: &ClickEvent, _, cx| session.refresh_pr_guide(&refresh_pr, cx),
        ))
    };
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
                .when(has_steps || load == Some(&GuideLoad::Loaded), |el| {
                    el.child(refresh)
                })
                .when(has_steps, |el| el.child(generate_button(guide, cx))),
        );
    if !has_steps {
        return col(0.0)
            .size_full()
            .p(px(PAD))
            .child(head)
            .child(render_no_steps(guide, load, cx))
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
        col(12.0)
            .child(head.pb(px(8.0)))
            .children(match load {
                Some(GuideLoad::Failed(reason)) => Some(problem(
                    format!("These steps may be out of date. Refresh failed: {reason}"),
                    bump,
                )),
                _ => None,
            })
            .children(steps),
    )
}
