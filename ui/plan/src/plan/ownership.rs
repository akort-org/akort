//! File locks and worktrees.

use gpui::{
    AnyElement, Context, Div, IntoElement, ParentElement, Styled, div, prelude::FluentBuilder as _,
    px,
};

use super::locks::{collect_ownership_locks, collect_worktree_rows};
use super::page::{page_body, page_scroll, section};
use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState, Token};
use akort_ui_session::session::DesktopSession;

pub(super) fn render_ownership_view(
    session: &DesktopSession,
    bump: f32,
    _cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let locks = collect_ownership_locks(&session.snapshot);
    let worktrees = collect_worktree_rows(&session.snapshot);
    if locks.is_empty() && worktrees.is_empty() {
        return components::empty_state(
            "folder-git-2",
            "No file locks or worktrees",
            "When agents claim files or open worktrees for this plan, they are listed here.",
        )
        .into_any_element();
    }

    let mut lock_rows: Vec<Div> = Vec::with_capacity(locks.len());
    for row in locks {
        let (label, fg) = if row.conflict {
            (row.lock_label, AgentState::Failed.color())
        } else {
            (row.lock_label, theme::TERTIARY)
        };
        lock_rows.push(two_line_row(row.file, row.owner, row.repo, label, fg, bump));
    }
    let worktree_rows = worktrees
        .into_iter()
        .map(|row| {
            two_line_row(
                row.branch,
                row.owner,
                row.repo,
                row.status,
                theme::TERTIARY,
                bump,
            )
        })
        .collect();

    page_scroll("plan-ownership-scroll")
        .child(
            page_body()
                .child(section("File locks").child(table(lock_rows, "No active file locks.", bump)))
                .child(section("Worktrees").child(table(
                    worktree_rows,
                    "No active worktrees.",
                    bump,
                ))),
        )
        .into_any_element()
}

fn table(rows: Vec<Div>, empty: &'static str, bump: f32) -> Div {
    let card = components::card().flex_none();
    if rows.is_empty() {
        return card.p(px(14.0)).child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            empty,
        ));
    }
    let last = rows.len() - 1;
    card.children(rows.into_iter().enumerate().map(|(index, row)| {
        row.when(index < last, |row| {
            row.border_b_1().border_color(theme::HAIRLINE)
        })
    }))
}

fn two_line_row(
    path: String,
    owner: String,
    repo: String,
    status: String,
    status_color: Token,
    bump: f32,
) -> Div {
    let small = theme::size::CHROME_SMALL + bump;
    let meta = [owner, repo]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .min_h(px(48.0))
        .px(px(14.0))
        .py(px(8.0))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(2.0))
                .child(components::mono(small, theme::INK, path).truncate())
                .child(components::text(small, theme::TERTIARY, meta).truncate()),
        )
        .child(components::text(small, status_color, status).flex_none())
}
