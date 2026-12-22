//! Scroll state of live conversations: pinned to the tail until the reader scrolls away.

use gpui::{FollowMode, ListAlignment, ListOffset, ListState};

use super::live_index::{LiveIndex, ShownRows};
use super::*;

/// Rows this far outside the viewport are measured ahead of scrolling.
const OVERDRAW: f32 = 400.0;

struct ThreadScroll {
    list: ListState,
    rows: ShownRows,
    bump: f32,
    /// Transcript items the reader has been at the tail for.
    seen_items: usize,
}

pub(super) struct LiveView {
    pub(super) list: ListState,
    pub(super) unread: usize,
    pub(super) at_tail: bool,
}

#[derive(Default)]
pub(super) struct LiveConversations {
    pub(super) index: LiveIndex,
    scrolls: HashMap<String, ThreadScroll>,
    #[cfg(test)]
    pub(super) rows_built: usize,
}

impl Global for LiveConversations {}

/// Whether the last layout, moved by any scroll since, ends at the last row.
fn is_at_tail(list: &ListState) -> bool {
    if list.is_following_tail() {
        return true;
    }
    let Some(last) = list.item_count().checked_sub(1) else {
        return true;
    };
    // `bounds_for_item` leaves the list's top padding out.
    list.bounds_for_item(last).is_some_and(|last| {
        last.bottom() + px(COLUMN_PAD_TOP + COLUMN_PAD_BOTTOM)
            <= list.viewport_bounds().bottom() + px(1.0)
    })
}

/// Replaces only the rows that differ and keeps the row at the top of the viewport where it was.
fn splice_rows(list: &ListState, old: &ShownRows, new: &ShownRows) {
    let shared = old.len().min(new.len());
    let unchanged = if Arc::ptr_eq(&old.indexed, &new.indexed) {
        old.indexed.len()
    } else {
        0
    };
    let both = old.iter().skip(unchanged).zip(new.iter().skip(unchanged));
    let prefix = unchanged + both.take_while(|(a, b)| a == b).count();
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(shared - prefix)
        .take_while(|(a, b)| a == b)
        .count();
    #[cfg(test)]
    crate::views::scale_counters::visited(
        crate::views::scale_counters::Surface::Coordinator,
        prefix - unchanged + suffix,
    );
    let replaced = prefix..old.len() - suffix;
    if replaced.is_empty() && old.len() == new.len() {
        return;
    }
    let top = list.logical_scroll_top();
    list.splice(replaced.clone(), new.len() - suffix - prefix);
    if !replaced.contains(&top.item_ix) {
        return;
    }
    let positions: HashMap<(u8, &str), usize> = new
        .iter()
        .enumerate()
        .skip(unchanged)
        .map(|(ix, row)| (row.id(), ix))
        .collect();
    let survivor = (top.item_ix..old.len()).find_map(|ix| {
        let position = positions.get(&old.get(ix)?.id())?;
        Some((ix, *position))
    });
    if let Some((old_ix, item_ix)) = survivor {
        list.scroll_to(ListOffset {
            item_ix,
            offset_in_item: if old_ix == top.item_ix {
                top.offset_in_item
            } else {
                px(0.0)
            },
        });
    }
}

impl LiveConversations {
    /// Brings the thread's list up to date with `rows` before it is laid out.
    pub(super) fn sync(
        &mut self,
        thread_id: &str,
        rows: &ShownRows,
        item_count: usize,
        bump: f32,
    ) -> LiveView {
        let scroll = self.scrolls.entry(thread_id.to_owned()).or_insert_with(|| {
            let list = ListState::new(rows.len(), ListAlignment::Top, px(OVERDRAW));
            list.set_follow_mode(FollowMode::Tail);
            ThreadScroll {
                list,
                rows: rows.clone(),
                bump,
                seen_items: item_count,
            }
        });
        let is_sent_now = rows
            .outgoing
            .iter()
            .any(|row| !scroll.rows.outgoing.contains(row));
        let at_tail = is_sent_now || is_at_tail(&scroll.list);
        splice_rows(&scroll.list, &scroll.rows, rows);
        // Any row may have changed height, and offscreen heights are cached.
        let changed_from = if Arc::ptr_eq(&scroll.rows.indexed, &rows.indexed) {
            rows.indexed.len()
        } else {
            0
        };
        if changed_from < rows.len() {
            scroll.list.remeasure_items(changed_from..rows.len());
            #[cfg(test)]
            crate::views::scale_counters::visited(
                crate::views::scale_counters::Surface::Coordinator,
                rows.len() - changed_from,
            );
        }
        scroll.rows = rows.clone();
        if scroll.bump != bump {
            scroll.list.remeasure();
            scroll.bump = bump;
        }
        if at_tail {
            scroll.list.set_follow_mode(FollowMode::Tail);
            scroll.seen_items = item_count;
        }
        scroll.seen_items = scroll.seen_items.min(item_count);
        LiveView {
            list: scroll.list.clone(),
            unread: item_count - scroll.seen_items,
            at_tail,
        }
    }
}
