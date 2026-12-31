//! Pages back to a quoted message that is not loaded, and says how that goes.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, Role, SharedString, div, px};

use super::jump::{show_message, take_jump};
use super::registry;
use super::view::ChatView;
use crate::agent_chat::citations::QuotedPlace;
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;
use akort_ui_session::session::older_pages::{OlderStatus, OlderTrigger};

const PAGE_LIMIT: usize = 20;

/// The search of one conversation for one message; it ends with the message on screen or with a `Miss`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Search {
    place: QuotedPlace,
    /// Pages asked for so far.
    pages: usize,
    state: State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// The next page has to be asked for.
    Due,
    /// The last page was asked for.
    Asked,
    Missed(Miss),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Miss {
    NotInThread,
    /// The limit was reached with this many messages loaded.
    NotInSearched(usize),
    /// It is loaded, but the filter leaves it out.
    Hidden,
    Failed,
}

impl Search {
    pub(super) fn new(place: QuotedPlace) -> Self {
        Self {
            place,
            pages: 0,
            state: State::Due,
        }
    }

    fn is_running(&self) -> bool {
        !matches!(self.state, State::Missed(_))
    }

    /// Follows the thread's older state; true when a page has to be asked for now. `loaded` counts messages.
    fn step(&mut self, status: &OlderStatus, loaded: usize) -> bool {
        self.state = match (status, self.state) {
            (_, State::Missed(_))
            | (OlderStatus::Loading | OlderStatus::Waiting | OlderStatus::Unknown, _) => {
                return false;
            }
            (OlderStatus::Start, _) => State::Missed(Miss::NotInThread),
            (OlderStatus::Failed(_), State::Asked) => State::Missed(Miss::Failed),
            (OlderStatus::More | OlderStatus::Failed(_), _) if self.pages == PAGE_LIMIT => {
                State::Missed(Miss::NotInSearched(loaded))
            }
            (OlderStatus::More | OlderStatus::Failed(_), _) => {
                self.pages += 1;
                State::Asked
            }
        };
        self.is_running()
    }
}

impl ChatView {
    /// Ends the search or takes its last word off the screen; a page on its way still arrives.
    pub(crate) fn cancel_search(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = self.search.take() {
            tracing::debug!(?search, "search for a quoted message ended");
            cx.notify();
        }
    }

    fn retry_search(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search {
            search.state = State::Due;
            cx.notify();
        }
    }
}

/// There is one jump at a time, so a new one ends the searches of all conversations.
pub(crate) fn cancel_searches(cx: &mut App) {
    for view in registry::views(cx) {
        view.update(cx, ChatView::cancel_search);
    }
}

/// Performs the jump that waits here, or takes the next step towards a message that is not loaded.
/// True when the list scrolls to it in this frame. Call it after `sync` and before `render_rows`.
pub(crate) fn follow_citation(
    session: &DesktopSession,
    thread_id: &str,
    view: &Entity<ChatView>,
    cx: &mut Context<DesktopSession>,
) -> bool {
    if let Some(place) = take_jump(thread_id, view, cx) {
        view.update(cx, |view, _| view.search = Some(Search::new(place)));
    }
    let running = view.read(cx).search.as_ref();
    let Some(place) = running.filter(|s| s.is_running()).map(|s| s.place.clone()) else {
        return false;
    };
    if show_message(thread_id, view, &place, cx) {
        view.update(cx, |view, _| view.search = None);
        return true;
    }
    let (status, item) = (session.older_status(thread_id), &place.item);
    let is_due = view.update(cx, |view, _| {
        let rows = view.rows();
        let (loaded, is_loaded) = (rows.window().len(), rows.window().index_of(item).is_some());
        let is_hidden = rows.row_showing(item, place.offset).is_some();
        let search = view.search.as_mut()?;
        // A row that waits for the start of its reply shows soon, as text or as plain source.
        let is_waiting = is_loaded && !is_hidden && status != OlderStatus::More;
        let is_due = if is_waiting {
            false
        } else if is_hidden {
            search.state = State::Missed(Miss::Hidden);
            false
        } else {
            search.step(&status, loaded)
        };
        if let State::Missed(miss) = search.state {
            tracing::info!(%thread_id, %item, ?miss, pages = search.pages, "quoted message not shown");
        }
        Some(is_due)
    });
    if is_due == Some(true) {
        tracing::debug!(%thread_id, %item, "a quoted message is not loaded; asking for older ones");
        let (session, thread_id) = (cx.entity(), thread_id.to_owned());
        // A change made while gpui draws would not be drawn.
        cx.defer(move |cx| {
            session.update(cx, |session, cx| {
                session.request_older(&thread_id, OlderTrigger::Citation, cx);
            });
        });
    }
    false
}

/// The progress of the search or how it ended, over the conversation, so that nothing moves.
pub(crate) fn render_search(view: &Entity<ChatView>, bump: f32, cx: &App) -> Option<AnyElement> {
    let search = view.read(cx).search.as_ref()?;
    let (selector, text): (_, SharedString) = match search.state {
        State::Due | State::Asked => {
            let page = search.pages.max(1);
            let text = format!("Looking for the quoted message… page {page} of {PAGE_LIMIT}");
            ("citation-search", text.into())
        }
        State::Missed(Miss::NotInThread) => ("citation-not-found", "Message not found".into()),
        State::Missed(Miss::NotInSearched(loaded)) => (
            "citation-not-in-searched",
            format!("Message not found in the latest {loaded} messages").into(),
        ),
        State::Missed(Miss::Hidden) => (
            "citation-hidden",
            "The quoted message is hidden by this filter".into(),
        ),
        State::Missed(Miss::Failed) => (
            "citation-search-failed",
            "Couldn't load the messages before these".into(),
        ),
    };
    let button =
        |id: &'static str, label: &'static str, act: fn(&mut ChatView, &mut Context<_>)| {
            let view = view.clone();
            components::ghost_button(id, label)
                .debug_selector(move || id.to_owned())
                .role(Role::Button)
                .aria_label(label)
                .h(px(22.0))
                .px(px(8.0))
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .on_click(move |_, _, cx| view.update(cx, act))
        };
    let end = if search.is_running() {
        button("citation-search-cancel", "Cancel", ChatView::cancel_search)
    } else {
        button(
            "citation-search-dismiss",
            "Dismiss",
            ChatView::cancel_search,
        )
    };
    let retry = (search.state == State::Missed(Miss::Failed))
        .then(|| button("citation-search-retry", "Retry", ChatView::retry_search));
    let strip = div()
        .debug_selector(|| selector.to_owned())
        .occlude()
        .flex()
        .items_center()
        .gap(px(4.0))
        .min_w_0()
        .pl(px(12.0))
        .pr(px(4.0))
        .py(px(3.0))
        .rounded_full()
        .bg(theme::MENU)
        .border_1()
        .border_color(theme::LIP)
        .shadow_md()
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::INK, text)
                .min_w_0()
                .truncate(),
        )
        .children(retry)
        .child(end);
    let line = div()
        .absolute()
        .top(px(8.0))
        .left_0()
        .right_0()
        .px(px(16.0))
        .flex()
        .justify_center()
        .child(strip);
    Some(line.into_any_element())
}

#[cfg(test)]
#[path = "older_search_tests.rs"]
mod tests;
