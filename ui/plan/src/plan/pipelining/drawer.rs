//! The selected node's pipelining panel.

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use super::super::labels::plan_node_title_by_id;
use super::super::ui_state::plan_ui_state;
use super::marks::reconcile_button;
use super::{node, state};
use crate::v1;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::form::notice;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn column(gap: f32) -> Div {
    div().flex().flex_col().min_w_0().gap(px(gap))
}

fn fact(label: &'static str, value: String, bump: f32) -> Div {
    let small = theme::size::CHROME_SMALL + bump;
    div()
        .flex()
        .flex_row()
        .gap(px(8.0))
        .child(
            components::text(small, theme::TERTIARY, label)
                .flex_none()
                .w(px(84.0)),
        )
        .child(
            components::mono(small, theme::BODY, value)
                .flex_1()
                .min_w_0(),
        )
}

/// The daemon's reason names in plain words; an unknown one is shown as it came.
fn reason_text(reason: &str) -> String {
    match reason {
        "conflict" => "The rebase onto the final commit has conflicts.",
        "contract_bumped" => "A contract this node uses has a newer version.",
        "upstream_not_contained" => "The branch doesn't contain the final commit.",
        "no_safe_base" => "There is no safe commit to rebase from.",
        "final_sha_unavailable" => "The final commit isn't available in this repository.",
        "worktree_unresolved" => "The node's worktree couldn't be found.",
        "worktree_dirty" => "The worktree has uncommitted changes.",
        "worktree_detached" => "The worktree isn't on a branch.",
        "worktree_collision" => "Files in the worktree would be overwritten.",
        "move_interrupted" => "An earlier rebase was interrupted.",
        "remote_worktree" => "The worktree is on another host.",
        "content_filter" => "A Git content filter prevents a safe rebase.",
        "git_unsupported" => "The installed Git version can't do this rebase.",
        "git_failed" => "Git reported an error.",
        "" => "The host gave no reason.",
        other => return format!("Reason: {}.", other.replace('_', " ")),
    }
    .to_owned()
}

fn state_text(upstream: &v1::NodeUpstream) -> (&'static str, Tone) {
    if !upstream.speculative {
        return ("Finished before launch", Tone::Neutral);
    }
    match upstream.state() {
        v1::ReconcileStateKind::Clean => ("Up to date", Tone::Positive),
        v1::ReconcileStateKind::Reconciled => ("Rebased", Tone::Positive),
        v1::ReconcileStateKind::NeedsReconcile => ("Needs reconcile", Tone::Warn),
        v1::ReconcileStateKind::None if upstream.final_sha.is_some() => {
            ("Not rebased yet", Tone::Info)
        }
        v1::ReconcileStateKind::None => ("Not finished yet", Tone::Neutral),
        v1::ReconcileStateKind::Unspecified => ("Unknown state", Tone::Neutral),
    }
}

fn upstream_section(session: &DesktopSession, upstream: &v1::NodeUpstream, bump: f32) -> Div {
    let small = theme::size::CHROME_SMALL + bump;
    let (label, tone) = state_text(upstream);
    let title = plan_node_title_by_id(session, &upstream.prerequisite_id);
    let mut section = components::sub_card()
        .flex_none()
        .p(px(10.0))
        .gap(px(6.0))
        .child(components::title(theme::size::CHROME + bump, title))
        .child(
            div()
                .flex()
                .child(components::state_pill(label, tone.fg(), tone.fill())),
        );
    if !upstream.base_sha.is_empty() {
        section = section.child(fact("Built on", short(&upstream.base_sha), bump));
    }
    if let Some(sha) = &upstream.final_sha {
        section = section.child(fact("Final commit", short(sha), bump));
    }
    if let Some(sha) = &upstream.reconciled_sha {
        section = section.child(fact("Rebased at", short(sha), bump));
    }
    if upstream.state() == v1::ReconcileStateKind::NeedsReconcile {
        section = section.child(components::text(
            small,
            theme::INK,
            reason_text(&upstream.reason),
        ));
    }
    if !upstream.detail.is_empty() {
        section = section.child(components::text(
            small,
            theme::MUTED,
            upstream.detail.clone(),
        ));
    }
    if !upstream.bumped_contracts.is_empty() {
        let bumps = upstream.bumped_contracts.iter().map(|bump_row| {
            let text = format!(
                "{} v{} → v{}",
                bump_row.name, bump_row.consumed, bump_row.published
            );
            components::mono(small, theme::BODY, text)
        });
        section = section.child(
            column(2.0)
                .child(components::text(small, theme::TERTIARY, "Contracts"))
                .children(bumps),
        );
    }
    if !upstream.paths.is_empty() || upstream.paths_total > 0 {
        let listed = upstream.paths.len() as u64;
        let more = upstream.paths_total.saturating_sub(listed);
        let paths = upstream
            .paths
            .iter()
            .map(|path| components::mono(small, theme::BODY, path.clone()));
        let rest =
            (more > 0).then(|| components::text(small, theme::MUTED, format!("and {more} more")));
        section = section.child(
            column(2.0)
                .child(components::text(small, theme::TERTIARY, "Files"))
                .children(paths)
                .children(rest),
        );
    }
    section
}

/// `None` for a node without pipelining state.
pub(super) fn render_drawer(
    session: &DesktopSession,
    mission_id: &str,
    node_id: &str,
    (width, max_height): (f32, f32),
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let shown = node(mission_id, node_id, cx)?;
    let refused = state(mission_id, cx)?
        .refused
        .clone()
        .filter(|(refused_id, _)| refused_id == node_id);
    let row = &shown.row;
    let small = theme::size::CHROME_SMALL + bump;

    let close_id = node_id.to_owned();
    let close = components::icon_button("plan-pipelining-close", "x", false)
        .debug_selector(|| "plan-pipelining-close".to_owned())
        .tooltip(components::text_tooltip("Close"))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            plan_ui_state().lock().closed_panel = Some(close_id.clone());
            cx.notify();
        }));
    let header = div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .pl(px(14.0))
        .pr(px(8.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            column(0.0)
                .flex_1()
                .child(components::text(small, theme::TERTIARY, "Pipelining"))
                .child(
                    components::title(
                        theme::size::NODE_TITLE + bump,
                        plan_node_title_by_id(session, node_id),
                    )
                    .truncate(),
                ),
        )
        .child(close);

    let mut body = column(10.0)
        .id("plan-pipelining-scroll")
        .debug_selector(|| "plan-pipelining-scroll".to_owned())
        .min_h_0()
        .overflow_y_scroll()
        .p(px(14.0));
    if row.code_ready {
        let mut mark = column(4.0)
            .flex_none()
            .child(components::section_label("Code ready"))
            .child(fact("Commit", short(&row.code_ready_sha), bump));
        if let Some(branch) = &row.code_ready_branch {
            mark = mark.child(fact("Branch", branch.clone(), bump));
        }
        if let Some(sha) = &row.final_sha {
            mark = mark.child(fact("Final commit", short(sha), bump));
        }
        body = body.child(mark);
    }
    if !row.upstreams.is_empty() {
        body = body.child(components::section_label("Built on").flex_none());
        for upstream in &row.upstreams {
            body = body.child(upstream_section(session, upstream, bump));
        }
    }

    let button = reconcile_button(
        "plan-drawer-reconcile",
        mission_id,
        node_id,
        &shown,
        bump,
        cx,
    );
    let refused = refused.map(|(_, message)| notice(Tone::Danger, message, bump));
    let footer = (button.is_some() || refused.is_some()).then(|| {
        column(8.0)
            .flex_none()
            .p(px(12.0))
            .border_t_1()
            .border_color(theme::HAIRLINE)
            .children(refused)
            .children(button)
    });
    Some(
        components::card()
            .id("plan-pipelining-drawer")
            .debug_selector(|| "plan-pipelining-drawer".to_owned())
            .w(px(width))
            .max_h(px(max_height))
            .shadow_lg()
            .child(header)
            .child(body)
            .children(footer)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_reads_as_words() {
        for reason in ["conflict", "worktree_dirty", "git_failed"] {
            assert!(!reason_text(reason).starts_with("Reason:"), "{reason}");
        }
        assert_eq!(reason_text("new_reason"), "Reason: new reason.");
    }
}
