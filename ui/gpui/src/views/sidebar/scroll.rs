//! Scroll state of the sidebar, kept across changes of its rows.

use std::collections::HashMap;

use gpui::{ListAlignment, ListOffset, ListState, px};

use super::rows::{RailContent, RowKey, Shared};

/// Rows this far outside the viewport are measured ahead of scrolling.
const OVERDRAW: f32 = 200.0;
/// Most rows are this high; a guess for the ones not drawn yet, so the end can be scrolled to.
const USUAL_ROW_H: f32 = 33.0;

impl RailContent {
    pub(super) fn keys(&self) -> Vec<RowKey<'_>> {
        match self {
            Self::Rows(rows) => rows.iter().map(|row| row.key()).collect(),
            Self::Tiles(tiles) => tiles
                .iter()
                .map(|tile| (0, tile.project.id.as_str()))
                .collect(),
        }
    }

    /// Rows of the list; a folded sidebar without projects still offers to create one.
    fn len(&self) -> usize {
        match self {
            Self::Rows(rows) => rows.len(),
            Self::Tiles(tiles) => tiles.len().max(1),
        }
    }
}

struct Shown {
    list: ListState,
    content: Shared<RailContent>,
    bump: f32,
}

#[derive(Default)]
pub(crate) struct RailScroll {
    rows: Option<Shown>,
    tiles: Option<Shown>,
}

/// Replaces the smallest range that differs and keeps the row at the top of the viewport where it was.
fn splice_changed(list: &ListState, old: &[RowKey], new: &[RowKey]) {
    let shared = old.len().min(new.len());
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(shared - prefix)
        .take_while(|(a, b)| a == b)
        .count();
    let replaced = prefix..old.len() - suffix;
    let added = prefix..new.len() - suffix;
    if replaced.is_empty() && added.is_empty() {
        return;
    }
    let top = list.logical_scroll_top();
    list.splice(replaced.clone(), added.len());
    let _ = list.clone().with_uniform_item_height(px(USUAL_ROW_H));
    if !replaced.contains(&top.item_ix) {
        return;
    }
    let positions: HashMap<RowKey, usize> = added.clone().map(|ix| (new[ix], ix)).collect();
    let is_reorder = replaced.len() == added.len()
        && old[replaced.clone()]
            .iter()
            .all(|key| positions.contains_key(key));
    // Opening a thread moves it to the top of its project; what the reader sees must not follow it.
    if is_reorder {
        list.scroll_to(top);
        return;
    }
    let survivor = (top.item_ix..replaced.end).find_map(|ix| Some((ix, *positions.get(&old[ix])?)));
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

impl RailScroll {
    /// Brings the list up to date with `content` before it is laid out.
    pub(crate) fn sync(&mut self, content: &Shared<RailContent>, bump: f32) -> ListState {
        let slot = match &*content.0 {
            RailContent::Rows(_) => &mut self.rows,
            RailContent::Tiles(_) => &mut self.tiles,
        };
        let shown = slot.get_or_insert_with(|| Shown {
            list: ListState::new(content.0.len(), ListAlignment::Top, px(OVERDRAW))
                .with_uniform_item_height(px(USUAL_ROW_H)),
            content: content.clone(),
            bump,
        });
        if !std::sync::Arc::ptr_eq(&shown.content.0, &content.0) {
            let (old, new) = (shown.content.0.keys(), content.0.keys());
            if old.is_empty() || new.is_empty() {
                shown
                    .list
                    .splice(0..shown.list.item_count(), content.0.len());
            } else {
                splice_changed(&shown.list, &old, &new);
            }
            shown.content = content.clone();
        }
        if shown.bump != bump {
            shown.bump = bump;
            shown.list.remeasure();
        }
        shown.list.clone()
    }
}
