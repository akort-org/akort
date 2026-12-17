//! Native renderers for the T3 history panel surfaces.

use std::{collections::HashMap, sync::Arc};

use gpui::{
    AnyElement, App, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::local_history::{HistorySection, HistoryTreeThread, HistoryWorkspace};
use crate::session::{DesktopSession, PanelTab};
use crate::theme;

pub type ThreadNavigation = Arc<dyn Fn(String, &mut App) + 'static>;

pub fn render(
    workspace: &HistoryWorkspace,
    on_navigate: ThreadNavigation,
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let tab = session.active_tab;
    let canvas = !session.tree_outline_mode;
    let bump = layout.type_bump;
    if tab == PanelTab::Plan {
        return super::t3_plan::render_t3_plan(workspace, session, layout, bump, on_navigate, cx);
    }
    let title = match tab {
        PanelTab::Tree => {
            if canvas {
                "Thread canvas"
            } else {
                "Thread outline"
            }
        }
        PanelTab::Grid => "Thread grid",
        PanelTab::Plan => "Plan",
        PanelTab::Prs => "Pull requests",
        PanelTab::NeedsYou => "Needs you",
        PanelTab::Details => "Thread details",
    };
    let body = match tab {
        PanelTab::Tree => render_tree(workspace, canvas, bump, on_navigate),
        PanelTab::Grid => render_grid(workspace, bump, on_navigate),
        PanelTab::Plan => render_section(
            workspace,
            "plan",
            "Dependencies and status",
            bump,
            on_navigate,
        ),
        PanelTab::Prs => render_section(workspace, "prs", "Pull requests", bump, on_navigate),
        PanelTab::NeedsYou => render_section(
            workspace,
            "needs",
            "Waiting for your input",
            bump,
            on_navigate,
        ),
        PanelTab::Details => render_section(
            workspace,
            "details",
            "Todos and thread metadata",
            bump,
            on_navigate,
        ),
    };
    div()
        .flex()
        .flex_col()
        .size_full()
        .min_h(px(0.0))
        .bg(theme::BG)
        .child(crate::views::toolbar(title, bump))
        .child(body)
        .into_any_element()
}

fn render_tree(
    workspace: &HistoryWorkspace,
    canvas: bool,
    bump: f32,
    on_navigate: ThreadNavigation,
) -> AnyElement {
    let by_id: HashMap<&str, &HistoryTreeThread> = workspace
        .threads
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    if canvas {
        return render_canvas(workspace, &by_id, bump, &on_navigate);
    }
    let mut children_by_parent = HashMap::<Option<&str>, Vec<&HistoryTreeThread>>::new();
    for thread in &workspace.threads {
        let visible_parent = thread
            .parent_id
            .as_deref()
            .filter(|id| by_id.contains_key(id));
        children_by_parent
            .entry(visible_parent)
            .or_default()
            .push(thread);
    }
    let mut stack: Vec<_> = children_by_parent
        .remove(&None)
        .unwrap_or_default()
        .into_iter()
        .rev()
        .map(|t| (t, 0usize))
        .collect();
    let mut children = Vec::new();
    while let Some((thread, depth)) = stack.pop() {
        let branch = if depth == 0 {
            "●".to_owned()
        } else {
            format!("{}└─", "  ".repeat(depth.min(12)))
        };
        children.push(clickable_row(
            &branch,
            &thread.title,
            &thread.status,
            Some(thread.id.clone()),
            bump,
            &on_navigate,
        ));
        if let Some(threads) = children_by_parent.remove(&Some(thread.id.as_str())) {
            stack.extend(threads.into_iter().rev().map(|t| (t, depth + 1)));
        }
    }
    for thread in children_by_parent.into_values().flatten() {
        children.push(clickable_row(
            "●",
            &thread.title,
            &thread.status,
            Some(thread.id.clone()),
            bump,
            &on_navigate,
        ));
    }
    scroll_surface(children)
}

fn render_canvas(
    workspace: &HistoryWorkspace,
    by_id: &HashMap<&str, &HistoryTreeThread>,
    bump: f32,
    navigate: &ThreadNavigation,
) -> AnyElement {
    use crate::perf::{TreeMetrics, TreeNodeInput, edge_curve, layout_tree};
    use gpui::{PathBuilder, canvas, point};

    let nodes: Vec<_> = workspace
        .threads
        .iter()
        .enumerate()
        .map(|(order, thread)| TreeNodeInput {
            id: thread.id.clone(),
            parent_id: thread.parent_id.clone(),
            order: order as u64,
            state: theme::AgentState::Waiting,
        })
        .collect();
    let mut layout = layout_tree(
        &nodes,
        TreeMetrics {
            card_w: 220.0,
            card_h: 90.0,
            column_pitch: 268.0,
            sibling_pitch: 108.0,
        },
    );
    let mut positions: Vec<_> = (0..layout.cards.len()).collect();
    positions.sort_by(|&a, &b| {
        layout.cards[a]
            .depth
            .cmp(&layout.cards[b].depth)
            .then_with(|| layout.cards[a].rect.y.total_cmp(&layout.cards[b].rect.y))
    });
    let mut column_rows = HashMap::<usize, usize>::new();
    let mut height = 0.0_f32;
    for index in positions {
        let card = &mut layout.cards[index];
        let next = column_rows.entry(card.depth).or_default();
        card.rect.y = *next as f32 * layout.metrics.sibling_pitch;
        *next += 1;
        height = height.max(card.rect.bottom());
    }
    let edges: Vec<_> = layout
        .cards
        .iter()
        .filter_map(|child| {
            let parent = child.parent.map(|index| &layout.cards[index])?;
            Some(edge_curve(parent.right_mid(), child.left_mid()))
        })
        .collect();
    let edge_canvas = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let mut path = PathBuilder::stroke(px(1.5));
            let to_point =
                |p: (f32, f32)| point(bounds.origin.x + px(p.0), bounds.origin.y + px(p.1));
            for curve in &edges {
                path.move_to(to_point(curve[0]));
                path.cubic_bezier_to(to_point(curve[3]), to_point(curve[1]), to_point(curve[2]));
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, theme::MUTED);
            }
        },
    )
    .absolute()
    .size_full();
    let board = div()
        .relative()
        .w(px(layout.world.w))
        .h(px(height))
        .child(edge_canvas)
        .children(layout.cards.iter().filter_map(|card| {
            let thread = by_id.get(card.id.as_str())?;
            Some(
                crate::views::placed(card.rect)
                    .child(thread_card(thread, workspace, bump, navigate)),
            )
        }));
    div()
        .id("t3-canvas-scroll")
        .flex_1()
        .min_h(px(0.0))
        .overflow_scroll()
        .child(div().p(px(12.0)).child(board))
        .into_any_element()
}
fn render_grid(
    workspace: &HistoryWorkspace,
    bump: f32,
    on_navigate: ThreadNavigation,
) -> AnyElement {
    scroll_surface(vec![
        div()
            .flex()
            .flex_wrap()
            .gap(px(10.0))
            .items_stretch()
            .children(
                workspace
                    .threads
                    .iter()
                    .map(|thread| thread_card(thread, workspace, bump, &on_navigate)),
            )
            .into_any_element(),
    ])
}

fn thread_card(
    thread: &HistoryTreeThread,
    workspace: &HistoryWorkspace,
    bump: f32,
    on_navigate: &ThreadNavigation,
) -> AnyElement {
    let title = thread.title.clone();
    let selected = thread.id == workspace.selected_id;
    div()
        .id(SharedString::from(format!("t3-thread-{}", thread.id)))
        .w(px(220.0))
        .min_h(px(90.0))
        .flex()
        .flex_col()
        .gap(px(7.0))
        .p(px(11.0))
        .rounded(px(8.0))
        .bg(if selected {
            theme::RAISED
        } else {
            theme::PANEL
        })
        .border_1()
        .border_color(if selected {
            theme::PRIMARY
        } else {
            theme::CARD_EDGE
        })
        .cursor_pointer()
        .child(components::mono(theme::size::CHROME + bump, theme::INK, title).truncate())
        .child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            thread.status.clone(),
        ))
        .on_click({
            let id = thread.id.clone();
            let cb = on_navigate.clone();
            move |_: &ClickEvent, _, cx| cb(id.clone(), cx)
        })
        .into_any_element()
}

pub(super) fn render_section(
    workspace: &HistoryWorkspace,
    kind: &str,
    label: &str,
    bump: f32,
    on_navigate: ThreadNavigation,
) -> AnyElement {
    let sections: Vec<&HistorySection> = workspace
        .sections
        .iter()
        .filter(|s| s.kind == kind && !s.rows.is_empty())
        .collect();
    let mut rows = Vec::new();
    for section in sections {
        rows.push(
            div()
                .px(px(2.0))
                .pt(px(8.0))
                .pb(px(3.0))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    section.title.clone(),
                ))
                .into_any_element(),
        );
        rows.extend(section.rows.iter().map(|row| {
            clickable_row(
                "",
                &row.title,
                &row.detail,
                row.thread_id.clone(),
                bump,
                &on_navigate,
            )
        }));
    }
    if rows.is_empty() {
        rows.push(
            div()
                .p(px(12.0))
                .child(components::metadata(
                    theme::size::CHROME + bump,
                    format!("No {} recorded for this thread.", label.to_lowercase()),
                ))
                .into_any_element(),
        );
    }
    scroll_surface(rows)
}

fn clickable_row(
    prefix: &str,
    title: &str,
    detail: &str,
    thread_id: Option<String>,
    bump: f32,
    callback: &ThreadNavigation,
) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(9.0))
        .p(px(10.0))
        .rounded(px(6.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE);
    if !prefix.is_empty() {
        row = row.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::PRIMARY,
            prefix.to_owned(),
        ));
    }
    row = row.child(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(3.0))
            .child(components::text(
                theme::size::CHROME + bump,
                theme::INK,
                title.to_owned(),
            ))
            .child(components::metadata(
                theme::size::TRAY_LABEL + bump,
                detail.to_owned(),
            )),
    );
    if let Some(id) = thread_id {
        let cb = callback.clone();
        return row
            .id(SharedString::from(format!("t3-row-{id}-{title}")))
            .cursor_pointer()
            .on_click(move |_: &ClickEvent, _, cx| cb(id.clone(), cx))
            .into_any_element();
    }
    row.into_any_element()
}

fn scroll_surface(rows: Vec<AnyElement>) -> AnyElement {
    let content = div()
        .flex()
        .flex_col()
        .gap(px(7.0))
        .p(px(12.0))
        .children(rows);
    div()
        .id("t3-history-scroll")
        .flex_1()
        .min_h(px(0.0))
        .overflow_y_scroll()
        .child(content)
        .into_any_element()
}
