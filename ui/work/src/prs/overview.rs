//! Review guide: what changed in prose, test evidence, failing checks and open threads.

use super::evidence::render_witness;
use super::ui::{
    PrContext, col, menu_card, menu_row, open_file, open_tab_button, page, plural, row, tag,
};
use super::*;
use akort_ui_kit::components::Tone;

/// Splits a `path:12-20` location into the path and its line range.
pub(super) fn parse_location(location: &str) -> (&str, Option<(u32, u32)>) {
    let Some((path, lines)) = location.rsplit_once(':') else {
        return (location, None);
    };
    let (start, end) = lines.split_once('-').unwrap_or((lines, lines));
    match (start.parse(), end.parse()) {
        (Ok(start), Ok(end)) => (path, Some((start, end))),
        _ => (location, None),
    }
}

fn file_link(
    ctx: &PrContext<'_>,
    idx: usize,
    location: String,
    changes: &[&v1::ChangedFile],
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (path, range) = parse_location(&location);
    let file = changes.iter().copied().find(|f| f.path == path);
    let open = file.map(|file| open_file(ctx, file, range, cx));
    let label = ctx.code(location).min_w_0().truncate();
    match open {
        Some(open) => row()
            .child(
                label
                    .id(("pr-guide-file", idx))
                    .text_color(theme::WAITING_DOT)
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_click(open),
            )
            .into_any_element(),
        None => label.text_color(theme::MUTED).into_any_element(),
    }
}

fn guide_actions(ctx: &PrContext<'_>, cx: &mut Context<DesktopSession>) -> gpui::Div {
    let refresh: AnyElement = if ctx.pr_id.is_empty() {
        components::disabled_cta(
            "pr-guide-refresh-disabled",
            "Refresh",
            "Missing PR reference",
        )
        .into_any_element()
    } else {
        let pr_id = ctx.pr_id.to_owned();
        components::ghost_button("pr-guide-refresh", "Refresh")
            .on_click(cx.listener(move |session, _, _, cx| {
                session.refresh_pr_guide(&pr_id, cx);
            }))
            .into_any_element()
    };
    let generate: AnyElement = match can_generate_guide(ctx.pr, false) {
        Some((pr_id, head)) => components::secondary_button("pr-guide-generate", "Generate guide")
            .on_click(cx.listener(move |session, _, _, cx| {
                session.generate_pr_guide(&pr_id, &head, cx);
            }))
            .into_any_element(),
        None => components::disabled_cta(
            "pr-guide-generate-disabled",
            "Generate guide",
            "Missing PR head commit SHA",
        )
        .into_any_element(),
    };
    row()
        .flex_none()
        .gap(px(8.0))
        .child(refresh)
        .child(generate)
}

fn render_guide_card(
    ctx: &PrContext<'_>,
    changes: &[&v1::ChangedFile],
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let attestation = ctx.lane_id.and_then(|id| {
        cx.try_global::<PrFetchState>()
            .and_then(|state| state.cached_lane_attestation(ctx.env_id(), id))
    });
    let narrative = project_pr_review_narrative(
        &ctx.session.snapshot,
        ctx.pr,
        ctx.pr_id,
        attestation.as_ref(),
    );

    let mut card = components::card()
        .flex_none()
        .p(px(16.0))
        .gap(px(16.0))
        .child(
            row()
                .gap(px(8.0))
                .child(components::title(
                    theme::size::NODE_TITLE + ctx.bump,
                    "Review guide",
                ))
                .when(narrative.stale, |r| {
                    r.child(components::tone_pill("Stale", Tone::Warn))
                })
                .child(div().flex_1())
                .child(guide_actions(ctx, cx)),
        );
    if narrative.sections.is_empty() {
        card = card.child(ctx.body(fallback_narrative_copy(false)));
    }
    for (idx, section) in narrative.sections.iter().enumerate() {
        let link = section
            .quote_location
            .clone()
            .map(|location| file_link(ctx, idx, location, changes, cx));
        card = card.child(
            col()
                .gap(px(4.0))
                .child(
                    row()
                        .gap(px(8.0))
                        .child(components::title(
                            theme::size::CONVERSATION + ctx.bump,
                            section.title.clone(),
                        ))
                        .when(section.has_witness, |r| {
                            r.child(tag("Tested", Tone::Positive))
                        }),
                )
                .child(ctx.body(section.summary.clone()).max_w(px(720.0)))
                .children(link),
        );
    }
    if narrative.witnesses.is_empty() {
        card = card.child(components::hairline_h()).child(
            row()
                .gap(px(8.0))
                .child(components::icon("flask-conical", 14.0, theme::TERTIARY))
                .child(ctx.meta("No failing-then-passing test evidence yet")),
        );
    } else {
        card = card
            .child(components::hairline_h())
            .child(components::title(
                theme::size::NODE_TITLE + ctx.bump,
                "Test evidence",
            ))
            .children(
                narrative
                    .witnesses
                    .iter()
                    .enumerate()
                    .map(|(idx, witness)| render_witness(ctx, idx, witness)),
            );
    }
    card.into_any_element()
}

fn render_failing_card(
    ctx: &PrContext<'_>,
    summary: &PrChecksSummary,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let names = summary.failed_names.join(", ");
    let blocks = if summary.failed == 1 {
        "blocks"
    } else {
        "block"
    };
    let view_checks = components::secondary_button("pr-overview-view-checks", "View checks");
    components::card()
        .flex_none()
        .p(px(16.0))
        .gap(px(10.0))
        .border_color(theme::DANGER.alpha(0.35))
        .child(
            row()
                .gap(px(10.0))
                .child(components::tone_pill(
                    if summary.failed == 1 {
                        "Failed check"
                    } else {
                        "Failed checks"
                    },
                    Tone::Danger,
                ))
                .when(!names.is_empty(), |r| {
                    r.child(ctx.code(names).min_w_0().truncate())
                }),
        )
        .child(
            row()
                .gap(px(12.0))
                .child(
                    ctx.meta(format!(
                        "{} {blocks} landing · {} of {} passed",
                        plural(summary.failed, "failing check", "failing checks"),
                        summary.passed,
                        summary.total
                    ))
                    .flex_1()
                    .min_w_0(),
                )
                .child(open_tab_button(ctx, view_checks, PrSubTab::Checks, cx)),
        )
        .into_any_element()
}

fn render_open_threads(
    ctx: &PrContext<'_>,
    pr: &v1::PullRequest,
    threads: &[&v1::ReviewThread],
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let open: Vec<&v1::ReviewThread> = threads.iter().copied().filter(|t| !t.resolved).collect();
    if open.is_empty() {
        let copy = if pr.unresolved_count == 0 {
            "No unresolved review threads".to_owned()
        } else {
            plural(
                pr.unresolved_count as usize,
                "unresolved review thread",
                "unresolved review threads",
            )
        };
        let view = components::ghost_button("pr-overview-view-threads", "View threads");
        return row()
            .flex_none()
            .pl(px(16.0))
            .gap(px(8.0))
            .child(components::icon("message-square", 14.0, theme::TERTIARY))
            .child(ctx.meta(copy))
            .child(open_tab_button(ctx, view, PrSubTab::Threads, cx))
            .into_any_element();
    }
    let rows: Vec<AnyElement> = open
        .iter()
        .enumerate()
        .map(|(idx, thread)| {
            let loc = thread
                .quote
                .as_ref()
                .and_then(quote_location)
                .or_else(|| thread.r#ref.as_ref().map(|r| r.id.clone()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Review thread".to_owned());
            let comments = plural(thread.comment_count as usize, "comment", "comments");
            let line = menu_row(("pr-overview-thread", idx), false)
                .child(ctx.code(loc).flex_1().min_w_0().truncate())
                .child(ctx.meta(comments).flex_none())
                .child(components::icon("chevron-right", 12.0, theme::TERTIARY));
            open_tab_button(ctx, line, PrSubTab::Threads, cx).into_any_element()
        })
        .collect();
    col()
        .flex_none()
        .gap(px(8.0))
        .child(
            row()
                .gap(px(8.0))
                .child(components::title(
                    theme::size::NODE_TITLE + ctx.bump,
                    "Unresolved threads",
                ))
                .child(components::count_pill(open.len(), Tone::Neutral)),
        )
        .child(menu_card(rows))
        .into_any_element()
}

pub(super) fn render_review_guide(
    ctx: &PrContext<'_>,
    checks: &[&v1::PrCheck],
    threads: &[&v1::ReviewThread],
    changes: &[&v1::ChangedFile],
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let Some(pr) = ctx.pr else {
        return components::empty_state(
            "git-pull-request",
            "No pull requests yet",
            "Pull requests opened from this thread show up here with their checks and review.",
        )
        .into_any_element();
    };
    let mut parts = vec![render_guide_card(ctx, changes, cx)];
    let summary = summarize_pr_checks(checks);
    if summary.failed > 0 {
        parts.push(render_failing_card(ctx, &summary, cx));
    }
    parts.push(render_open_threads(ctx, pr, threads, cx));
    page("pr-overview-scroll", parts)
}
