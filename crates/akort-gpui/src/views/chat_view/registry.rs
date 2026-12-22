//! The open conversations: those on screen and the ones visited last.

use std::collections::{HashMap, HashSet};

use gpui::{App, AppContext as _, Entity, Global, SharedString, WindowId};

use super::view::{ChatView, RowGap};
use crate::views::agent_chat::selectable_text::ActiveAssistantSelection;

/// Conversations kept after they leave the screen.
const RECENT_LIMIT: usize = 16;

/// A place in a window that shows one conversation at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Surface {
    Coordinator,
    InlineAgent,
    Popout,
}

type Slot = (Surface, WindowId);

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

    fn drop_closed_windows(&mut self, open: &HashSet<WindowId>) {
        self.entries.retain(|entry| open.contains(&entry.slot.1));
        self.shown.retain(|(_, window), _| open.contains(window));
    }
}

/// The view of `thread_id` on this surface, which now shows it instead of any other thread.
pub(crate) fn open(
    surface: Surface,
    window_id: WindowId,
    thread_id: &str,
    gap: RowGap,
    cx: &mut App,
) -> Entity<ChatView> {
    let slot = (surface, window_id);
    let views = cx.default_global::<ChatViews>();
    if let Some(first) = views.entries.first()
        && first.slot == slot
        && first.thread_id == *thread_id
        && views.shown.get(&slot) == Some(&first.thread_id)
    {
        return first.view.clone();
    }
    let entry = match views.position(slot, thread_id) {
        Some(position) => views.entries.remove(position),
        None => Entry {
            slot,
            thread_id: SharedString::from(thread_id.to_owned()),
            view: cx.new(|_| ChatView::new(surface, gap)),
        },
    };
    let mut open: HashSet<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    open.insert(window_id);
    let view = entry.view.clone();
    let views = cx.default_global::<ChatViews>();
    views.drop_closed_windows(&open);
    views.shown.insert(slot, entry.thread_id.clone());
    views.entries.insert(0, entry);
    views.evict();
    view
}

/// The surface shows no conversation now; the last one stays among the recent ones.
pub(crate) fn close(surface: Surface, window_id: WindowId, cx: &mut App) {
    let views = cx.default_global::<ChatViews>();
    views.shown.remove(&(surface, window_id));
    views.evict();
}

/// Every open view of a thread, on any surface.
pub(crate) fn views_of(thread_id: &str, cx: &App) -> Vec<Entity<ChatView>> {
    let entries = cx.try_global::<ChatViews>().map(|views| &views.entries);
    let of_thread = entries
        .into_iter()
        .flatten()
        .filter(|e| e.thread_id == *thread_id);
    of_thread.map(|entry| entry.view.clone()).collect()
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
pub(crate) fn active_selection(cx: &App) -> Option<(Entity<ChatView>, ActiveAssistantSelection)> {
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
