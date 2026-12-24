//! One failing-then-passing test run.

use super::ui::{PrContext, code_block, col, row, tag};
use super::*;
use akort_ui_kit::components::Tone;

struct Run<'a> {
    label: &'static str,
    tone: Tone,
    sha: &'a str,
    exit_code: i32,
    digest: &'a str,
    excerpt: &'a str,
}

fn render_run(ctx: &PrContext<'_>, id: SharedString, run: &Run<'_>) -> AnyElement {
    let short: String = run.sha.chars().take(7).collect();
    let mut side = col()
        .id(id)
        .flex_1()
        .gap(px(8.0))
        .tooltip(components::text_tooltip(format!(
            "Commit {} · output digest {}",
            run.sha, run.digest
        )))
        .child(
            row()
                .gap(px(8.0))
                .child(components::tone_pill(run.label, run.tone))
                .child(ctx.code_meta(format!("{short} · exit {}", run.exit_code))),
        );
    if !run.excerpt.trim().is_empty() {
        side = side.child(code_block(ctx, run.excerpt.to_owned()));
    }
    side.into_any_element()
}

pub(super) fn render_witness(
    ctx: &PrContext<'_>,
    idx: usize,
    witness: &RedBeforeGreenEvidenceView,
) -> AnyElement {
    let verified = if witness.verified {
        tag("Verified", Tone::Positive)
    } else {
        tag("Not verified", Tone::Warn)
    };
    let failing = Run {
        label: "Failed before",
        tone: Tone::Danger,
        sha: &witness.red_at_sha,
        exit_code: witness.red_exit_code,
        digest: &witness.red_output_digest,
        excerpt: &witness.red_excerpt,
    };
    let passing = Run {
        label: "Passes now",
        tone: Tone::Positive,
        sha: &witness.green_at_sha,
        exit_code: witness.green_exit_code,
        digest: &witness.green_output_digest,
        excerpt: &witness.green_excerpt,
    };
    let mut card = components::sub_card()
        .id(("pr-witness", idx))
        .flex_none()
        .p(px(12.0))
        .gap(px(10.0))
        .child(
            row()
                .gap(px(8.0))
                .child(
                    components::title(
                        theme::size::NODE_TITLE + ctx.bump,
                        witness.source_title.clone(),
                    )
                    .min_w_0()
                    .truncate(),
                )
                .child(verified)
                .when(!witness.matches_pr_head, |r| {
                    r.child(tag("From another commit", Tone::Warn))
                }),
        )
        .child(ctx.code(witness.test_command.clone()));
    if !witness.test_ids.is_empty() {
        card = card.child(ctx.code_meta(witness.test_ids.join(" · ")));
    }
    card = card.child(
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(12.0))
            .child(render_run(
                ctx,
                format!("pr-witness-red-{idx}").into(),
                &failing,
            ))
            .child(render_run(
                ctx,
                format!("pr-witness-green-{idx}").into(),
                &passing,
            )),
    );
    let mut stats = Vec::new();
    if let (Some(passed), Some(failed)) = (witness.tests_passed, witness.tests_failed) {
        stats.push(format!("{passed} passed · {failed} failed"));
    }
    stats.extend(witness.diffstat.clone());
    if !stats.is_empty() {
        card = card.child(ctx.meta(stats.join(" · ")));
    }
    card.into_any_element()
}
