//! Active threads: one card per project, one line per thread.

use std::rc::Rc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use crate::views::sidebar::{host_label, resolve_project_favicon};
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::project_icon::render_project_icon;
use akort_ui_kit::theme::{self, AgentState, Token, radius};
use akort_ui_session::session::DesktopSession;

use super::cards::ThreadLine;
use super::rows::Rows;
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

pub(super) fn render_threads_header(count: usize) -> AnyElement {
    row()
        .h(px(24.0))
        .gap(px(8.0))
        .child(components::section_label("ACTIVE THREADS"))
        .child(components::count_pill(count, Tone::Neutral))
        .into_any_element()
}

/// One card, or two beside each other; `half` leaves the second column empty.
pub(super) fn render_card_row(
    session: &DesktopSession,
    rows: &Rows,
    projects: &[usize],
    half: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut line = div().flex().flex_row().items_start().gap(px(GAP));
    for position in projects {
        let card = render_project(session, rows, *position, cx);
        line = line.child(col().flex_1().child(card));
    }
    line.children(half.then(|| div().flex_1()))
        .into_any_element()
}

fn render_project(
    session: &DesktopSession,
    rows: &Rows,
    position: usize,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    akort_ui_kit::scale_counters::built(akort_ui_kit::scale_counters::Surface::Home);
    let (cards, bump) = (&rows.cards, rows.bump);
    let project = &cards.project(position).project;
    let favicon = resolve_project_favicon(project, session, cx);
    let lines = cards.lines(position);
    let env_id = cards.env_id(position, session);
    let count = lines.len();
    let local = env_id.is_empty() || env_id == session.snapshot.environment_id;
    let mut header = row()
        .h(px(44.0))
        .px(px(16.0))
        .gap(px(8.0))
        .rounded_t(px(radius::CARD - 1.0))
        .bg(theme::RAISED)
        .child(render_project_icon(
            &project.name,
            project.settings.as_ref(),
            favicon,
            20.0,
        ))
        .child(
            components::title(theme::size::NODE_TITLE + bump, project.name.clone())
                .min_w_0()
                .truncate(),
        );
    if !local {
        header = header.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                format!("on {}", host_label(session, env_id)),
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

    let expanded = rows.expanded.contains(&project.id);
    let limit = if expanded {
        count
    } else {
        MAX_THREADS_PER_PROJECT
    };
    let mut card = components::card().child(header);
    for (index, line) in lines.iter().take(limit).enumerate() {
        let mission = cards.index.mission(&line.id);
        let mut thread = render_thread(line, mission, bump, cx);
        if index + 1 == count && count <= MAX_THREADS_PER_PROJECT {
            thread = thread.rounded_b(px(radius::CARD - 1.0));
        }
        card = card.child(thread);
    }
    if count > MAX_THREADS_PER_PROJECT {
        let project_id = project.id.clone();
        let id = SharedString::from(format!("home-threads-more-{}", project.id));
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
                    let open = Rc::make_mut(&mut state(cx).expanded_projects);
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
    line: &ThreadLine,
    mission: Option<&v1::Mission>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    #[cfg(test)]
    akort_ui_kit::scale_counters::built(akort_ui_kit::scale_counters::Surface::Home);
    let ThreadLine { state, id } = line;
    let (state, id) = (*state, id.clone());
    let (fg, fill) = state.colors();
    let title = mission.map_or("", |mission| mission.title.as_str());
    let title = if title.trim().is_empty() {
        "Untitled thread".to_owned()
    } else {
        title.to_owned()
    };
    let counts = mission.and_then(|mission| mission.counts.as_ref());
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
