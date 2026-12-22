//! Active threads: one card per project, one row per thread.

use std::cmp::Reverse;
use std::collections::HashSet;

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use crate::components::{self, Tone};
use crate::project_icon::render_project_icon;
use crate::session::DesktopSession;
use crate::theme::{self, AgentState, Token, radius};
use crate::v1;
use crate::views::sidebar::{ProjectGroup, resolve_project_favicon};

use super::{GAP, col, row, state};

pub const MAX_THREADS_PER_PROJECT: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThreadState {
    NeedsYou,
    Failed,
    Running,
    Waiting,
    Queued,
    Paused,
    Done,
    Idle,
}

impl ThreadState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NeedsYou => "Needs you",
            Self::Failed => "Failed",
            Self::Running => "Running",
            Self::Waiting => "Waiting",
            Self::Queued => "Queued",
            Self::Paused => "Paused",
            Self::Done => "Done",
            Self::Idle => "Idle",
        }
    }

    const fn colors(self) -> (Token, Token) {
        let state = match self {
            Self::NeedsYou => AgentState::NeedsYou,
            Self::Failed => AgentState::Failed,
            Self::Running => AgentState::Running,
            Self::Waiting => AgentState::Waiting,
            Self::Queued => AgentState::Queued,
            Self::Done => AgentState::Done,
            Self::Paused | Self::Idle => return (Tone::Neutral.fg(), Tone::Neutral.fill()),
        };
        (state.color(), state.fill())
    }
}

/// `needs_you` comes from the open requests, so a row never contradicts the triage section.
pub fn thread_state(mission: &v1::Mission, needs_you: bool) -> ThreadState {
    if needs_you {
        return ThreadState::NeedsYou;
    }
    let paused = mission
        .pause_phase
        .and_then(|p| v1::PausePhase::try_from(p).ok())
        .is_some_and(|p| matches!(p, v1::PausePhase::Paused | v1::PausePhase::PausePending));
    if paused {
        return ThreadState::Paused;
    }
    let Some(c) = mission.counts.as_ref() else {
        return ThreadState::Idle;
    };
    if c.running > 0 {
        ThreadState::Running
    } else if c.waiting + c.needs_you > 0 {
        ThreadState::Waiting
    } else if c.queued > 0 {
        ThreadState::Queued
    } else if c.failed > 0 {
        ThreadState::Failed
    } else if c.done > 0 {
        ThreadState::Done
    } else {
        ThreadState::Idle
    }
}

/// Agent counts as a sentence; `None` when the thread reports no agents.
pub fn thread_summary(counts: Option<&v1::AgentCounts>, needs_you: bool) -> Option<String> {
    let c = counts?;
    let asking = if needs_you { c.needs_you } else { 0 };
    let parts: Vec<(u64, &str)> = [
        (c.running, "working"),
        (c.waiting + c.needs_you - asking, "waiting"),
        (c.queued, "queued"),
        (c.failed, "failed"),
        (asking, "waiting for you"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .collect();
    let noun = |n: u64| if n == 1 { "agent" } else { "agents" };
    if let Some(((first, verb), rest)) = parts.split_first() {
        let mut out = format!("{first} {} {verb}", noun(*first));
        for (n, verb) in rest {
            out.push_str(&format!(", {n} {verb}"));
        }
        return Some(out);
    }
    match (c.done, c.stopped) {
        (0, 0) => None,
        (0, stopped) => Some(format!("{stopped} {} stopped", noun(stopped))),
        (done, _) => Some(format!("{done} {} finished", noun(done))),
    }
}

/// Projects with threads, narrowed to `project_id` when a filter is on.
pub fn filter_groups(groups: &[ProjectGroup], project_id: Option<&str>) -> Vec<ProjectGroup> {
    groups
        .iter()
        .filter(|g| !g.archived && !g.missions.is_empty())
        .filter(|g| project_id.is_none_or(|id| g.id == id))
        .cloned()
        .collect()
}

/// Moves the project with the most threads first; the others keep their order.
pub fn order_groups(mut groups: Vec<ProjectGroup>) -> Vec<ProjectGroup> {
    groups.sort_by_key(|g| Reverse(g.missions.len()));
    if groups.len() > 1 {
        groups[1..].sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    }
    groups
}

pub(super) fn render_threads(
    session: &DesktopSession,
    groups: Vec<ProjectGroup>,
    asking: &HashSet<&str>,
    two_column: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let total = groups.iter().map(|g| g.missions.len()).sum();
    let header = row()
        .h(px(24.0))
        .gap(px(8.0))
        .child(components::section_label("ACTIVE THREADS"))
        .child(components::count_pill(total, Tone::Neutral));

    let mut cards = order_groups(groups)
        .into_iter()
        .map(|group| render_project(session, group, asking, bump, cx))
        .collect::<Vec<_>>()
        .into_iter();
    let section = col().gap(px(GAP)).child(header).children(cards.next());
    if !two_column || cards.len() < 2 {
        return section.children(cards).into_any_element();
    }
    let (mut left, mut right) = (Vec::new(), Vec::new());
    for (index, card) in cards.enumerate() {
        if index % 2 == 0 {
            left.push(card);
        } else {
            right.push(card);
        }
    }
    section
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(GAP))
                .child(col().flex_1().gap(px(GAP)).children(left))
                .child(col().flex_1().gap(px(GAP)).children(right)),
        )
        .into_any_element()
}

fn render_project(
    session: &DesktopSession,
    group: ProjectGroup,
    asking: &HashSet<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    crate::views::scale_counters::built(crate::views::scale_counters::Surface::Home);
    let favicon = resolve_project_favicon(&group, session, cx);
    let count = group.missions.len();
    let local = group.env_id.is_empty() || group.env_id == session.snapshot.environment_id;
    let mut header = row()
        .h(px(44.0))
        .px(px(16.0))
        .gap(px(8.0))
        .rounded_t(px(radius::CARD - 1.0))
        .bg(theme::RAISED)
        .child(render_project_icon(
            &group.name,
            group.settings.as_ref(),
            favicon,
            20.0,
        ))
        .child(
            components::title(theme::size::NODE_TITLE + bump, group.name.clone())
                .min_w_0()
                .truncate(),
        );
    if !local {
        header = header.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                format!("on {}", group.host),
            )
            .flex_none(),
        );
    }
    header = header.child(div().flex_1()).child(
        components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            format!("{count} {}", if count == 1 { "thread" } else { "threads" }),
        )
        .flex_none(),
    );

    let mut rows: Vec<(ThreadState, String, String)> = group
        .missions
        .into_iter()
        .map(|(id, title)| {
            let state = session
                .snapshot
                .missions
                .get(&id)
                .map_or(ThreadState::Idle, |m| {
                    thread_state(m, asking.contains(id.as_str()))
                });
            (state, id, title)
        })
        .collect();
    rows.sort_by_key(|(state, _, _)| *state);

    let expanded = state(cx).expanded_projects.contains(&group.id);
    let limit = if expanded {
        count
    } else {
        MAX_THREADS_PER_PROJECT
    };
    let mut card = components::card().child(header);
    for (index, (state, id, title)) in rows.into_iter().take(limit).enumerate() {
        let mut thread = render_thread(session, state, id, title, bump, cx);
        if index + 1 == count && count <= MAX_THREADS_PER_PROJECT {
            thread = thread.rounded_b(px(radius::CARD - 1.0));
        }
        card = card.child(thread);
    }
    if count > MAX_THREADS_PER_PROJECT {
        let project_id = group.id.clone();
        let id = SharedString::from(format!("home-threads-more-{}", group.id));
        let selector = id.to_string();
        card = card.child(
            row()
                .id(id)
                .debug_selector(move || selector)
                .h(px(40.0))
                .rounded_b(px(radius::CARD - 1.0))
                .px(px(16.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .cursor_pointer()
                .hover(|s| s.bg(theme::RAISED))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    if expanded {
                        "Show fewer".to_owned()
                    } else {
                        format!("Show all {count} threads")
                    },
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    let open = &mut state(cx).expanded_projects;
                    if !open.remove(&project_id) {
                        open.insert(project_id.clone());
                    }
                    cx.notify();
                })),
        );
    }
    card.into_any_element()
}

fn render_thread(
    session: &DesktopSession,
    state: ThreadState,
    id: String,
    title: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    #[cfg(test)]
    crate::views::scale_counters::built(crate::views::scale_counters::Surface::Home);
    let counts = session
        .snapshot
        .missions
        .get(&id)
        .and_then(|m| m.counts.as_ref());
    let (fg, fill) = state.colors();
    let title = if title.trim().is_empty() {
        "Untitled thread".to_owned()
    } else {
        title
    };
    let element_id = SharedString::from(format!("home-thread-{id}"));
    let selector = element_id.to_string();
    let mut text = col()
        .flex_1()
        .gap(px(2.0))
        .child(components::title(theme::size::NODE_TITLE + bump, title).truncate());
    if let Some(summary) = thread_summary(counts, state == ThreadState::NeedsYou) {
        text = text.child(
            components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, summary).truncate(),
        );
    }
    row()
        .id(element_id)
        .debug_selector(move || selector)
        .min_h(px(52.0))
        .px(px(16.0))
        .py(px(8.0))
        .gap(px(12.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .child(div().flex_none().size(px(8.0)).rounded_full().bg(fg))
        .child(text)
        .child(components::state_pill(state.label(), fg, fill))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.select_mission(id.clone(), cx)))
}
