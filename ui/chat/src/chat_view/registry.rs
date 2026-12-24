//! The open conversations: those on screen and the ones visited last.

use std::collections::{HashMap, HashSet};

use gpui::{App, AppContext as _, Entity, Global, SharedString, WindowId};

use super::view::{ChatView, RowGap};
use crate::agent_chat;
use crate::agent_chat::selectable_text::ActiveAssistantSelection;
use akort_ui_session::open_chats::OpenChats;

/// Conversations kept after they leave the screen.
const RECENT_LIMIT: usize = 16;

/// A place in a window that shows one conversation at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[doc(hidden)]
pub enum Surface {
    Coordinator,
    InlineAgent,
    Popout,
}

/// Every window of the app has an ID; only a chat rendered by itself in a test does not.
type Slot = (Surface, Option<WindowId>);

struct Entry {
    slot: Slot,
    thread_id: SharedString,
    view: Entity<ChatView>,
}

#[derive(Default)]
struct ChatViews {
    /// Opened last first.
    entries: Vec<Entry>,
    shown: HashMap<Slot, SharedString>,
}

impl Global for ChatViews {}

impl ChatViews {
    fn position(&self, slot: Slot, thread_id: &str) -> Option<usize> {
        let mut entries = self.entries.iter();
        entries.position(|entry| entry.slot == slot && entry.thread_id == *thread_id)
    }

    /// Keeps what is on screen and the most recent others; only scroll and selection are lost.
    fn evict(&mut self) {
        let mut recent = 0;
        let shown = &self.shown;
        self.entries.retain(|entry| {
            let is_shown = shown.get(&entry.slot) == Some(&entry.thread_id);
            recent += usize::from(!is_shown);
            let is_kept = is_shown || recent <= RECENT_LIMIT;
            if !is_kept {
                tracing::debug!(thread = %entry.thread_id, "conversation view evicted with its scroll position");
            }
            is_kept
        });
    }

    /// The view that leaves the screen when `slot` shows `next` instead.
    fn leaving(&self, slot: Slot, next: Option<&str>) -> Option<Entity<ChatView>> {
        let shown = self
            .shown
            .get(&slot)
            .filter(|id| Some(id.as_ref()) != next)?;
        Some(self.entries[self.position(slot, shown)?].view.clone())
    }

    fn drop_closed_windows(&mut self, open: &HashSet<WindowId>) {
        let is_open = |slot: &Slot| slot.1.is_none_or(|window| open.contains(&window));
        self.entries.retain(|entry| is_open(&entry.slot));
        self.shown.retain(|slot, _| is_open(slot));
    }
}

/// The view of `thread_id` on this surface, which now shows it instead of any other thread.
#[doc(hidden)]
pub fn open(
    surface: Surface,
    window_id: impl Into<Option<WindowId>>,
    thread_id: &str,
    gap: RowGap,
    cx: &mut App,
) -> Entity<ChatView> {
    let slot = (surface, window_id.into());
    let views = cx.default_global::<ChatViews>();
    if let Some(first) = views.entries.first()
        && first.slot == slot
        && first.thread_id == *thread_id
        && views.shown.get(&slot) == Some(&first.thread_id)
    {
        return first.view.clone();
    }
    let left = views.leaving(slot, Some(thread_id));
    let entry = match views.position(slot, thread_id) {
        Some(position) => views.entries.remove(position),
        None => {
            if slot.1.is_none() {
                tracing::warn!(
                    ?surface,
                    thread = thread_id,
                    "conversation without a window; another one of this thread would share its scroll and selection"
                );
            }
            if !cx.has_global::<OpenChats>() {
                cx.set_global(OpenChats {
                    redraw,
                    show_latest: agent_chat::show_latest,
                });
            }
            Entry {
                slot,
                thread_id: SharedString::from(thread_id.to_owned()),
                view: cx.new(|_| ChatView::new(surface, gap)),
            }
        }
    };
    let mut open: HashSet<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    open.extend(slot.1);
    let view = entry.view.clone();
    let views = cx.default_global::<ChatViews>();
    views.drop_closed_windows(&open);
    views.shown.insert(slot, entry.thread_id.clone());
    views.entries.insert(0, entry);
    views.evict();
    end_search(left, cx);
    view
}

/// A search belongs to the conversation on screen.
fn end_search(left: Option<Entity<ChatView>>, cx: &mut App) {
    if let Some(left) = left {
        left.update(cx, |left, _| left.search = None);
    }
}

/// The surface shows no conversation now; the last one stays among the recent ones.
#[doc(hidden)]
pub fn close(surface: Surface, window_id: impl Into<Option<WindowId>>, cx: &mut App) {
    let slot = (surface, window_id.into());
    let views = cx.default_global::<ChatViews>();
    let left = views.leaving(slot, None);
    if views.shown.remove(&slot).is_some() {
        views.evict();
    }
    end_search(left, cx);
}

/// Every conversation kept, on screen or not.
pub(super) fn views(cx: &App) -> Vec<Entity<ChatView>> {
    let entries = cx.try_global::<ChatViews>().map(|views| &views.entries);
    let entries = entries.into_iter().flatten();
    entries.map(|entry| entry.view.clone()).collect()
}

/// Whether any surface shows this thread now.
pub(crate) fn is_shown(thread_id: &str, cx: &App) -> bool {
    let views = cx.try_global::<ChatViews>();
    views.is_some_and(|views| views.shown.values().any(|id| *id == *thread_id))
}

/// Every open view of a thread, on any surface.
#[doc(hidden)]
pub fn views_of(thread_id: &str, cx: &App) -> Vec<Entity<ChatView>> {
    let entries = cx.try_global::<ChatViews>().map(|views| &views.entries);
    let of_thread = entries
        .into_iter()
        .flatten()
        .filter(|e| e.thread_id == *thread_id);
    of_thread.map(|entry| entry.view.clone()).collect()
}

fn redraw(thread_id: &str, cx: &mut App) {
    for view in views_of(thread_id, cx) {
        view.update(cx, |_, cx| cx.notify());
    }
}

/// Selects text in `view` and nowhere else, so copy and quote have one source.
pub(crate) fn select(
    view: &Entity<ChatView>,
    selection: Option<ActiveAssistantSelection>,
    cx: &mut App,
) {
    if selection.is_some()
        && let Some((held, _)) = active_selection(cx)
        && held != *view
    {
        held.update(cx, |held, cx| held.set_selection(None, cx));
    }
    view.update(cx, |view, cx| view.set_selection(selection, cx));
}

/// The one selection there is, and the view that holds it.
#[doc(hidden)]
pub fn active_selection(cx: &App) -> Option<(Entity<ChatView>, ActiveAssistantSelection)> {
    cx.try_global::<ChatViews>()?
        .entries
        .iter()
        .find_map(|entry| {
            let selection = entry.view.read(cx).selection()?.clone();
            Some((entry.view.clone(), selection))
        })
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
