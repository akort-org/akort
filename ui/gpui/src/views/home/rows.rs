//! The rows of Home and their scroll position. Only the rows in and near the viewport are built.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AnyElement, App, Entity, FocusHandle, IntoElement, ListAlignment, ListOffset, ListState,
    ParentElement, Pixels, RenderOnce, Styled, Window, canvas, div, list, px,
};

use akort_ui_session::session::DesktopSession;

use super::cards::Cards;
use super::{HomePage, col};

/// Rows this far outside the viewport are measured ahead of scrolling.
const OVERDRAW: f32 = 300.0;
/// A guess for the cards not drawn yet, so the end can be scrolled to.
const USUAL_CARD_H: f32 = 320.0;

/// A block above the cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Head {
    Top,
    Outcomes,
    Composer,
    Needs,
    Background,
    Threads,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Row<'a> {
    Head(Head),
    /// Positions of the projects in this row. `half` keeps a lone last card in its column.
    Cards {
        projects: &'a [usize],
        half: bool,
    },
    End,
}

/// What stays the same when a row moves.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Part<'a> {
    Head(Head),
    Project(&'a str),
    End,
}

type RowKey<'a> = [Option<Part<'a>>; 2];

/// Everything that decides which rows there are and how high the cards are.
#[derive(Clone)]
pub(super) struct Rows {
    pub(super) heads: Vec<Head>,
    pub(super) cards: Rc<Cards>,
    pub(super) two_column: bool,
    pub(super) expanded: Rc<HashSet<String>>,
    pub(super) bump: f32,
}

impl Rows {
    /// The first card takes the whole width; the others pair up when there are at least two.
    fn columns(&self) -> usize {
        if self.two_column && self.cards.projects().len() > 2 {
            2
        } else {
            1
        }
    }

    pub(super) fn len(&self) -> usize {
        let cards = self.cards.projects().len();
        let card_rows = match cards {
            0 => 0,
            _ => 1 + (cards - 1).div_ceil(self.columns()),
        };
        self.heads.len() + card_rows + 1
    }

    pub(super) fn at(&self, ix: usize) -> Row<'_> {
        if let Some(head) = self.heads.get(ix) {
            return Row::Head(*head);
        }
        let (cards, columns) = (self.cards.projects(), self.columns());
        let range = match ix - self.heads.len() {
            0 => 0..1,
            row => {
                let start = 1 + (row - 1) * columns;
                start..start + columns
            }
        };
        if range.start >= cards.len() {
            return Row::End;
        }
        Row::Cards {
            half: range.end > cards.len(),
            projects: &cards[range.start..range.end.min(cards.len())],
        }
    }

    fn key(&self, ix: usize) -> RowKey<'_> {
        match self.at(ix) {
            Row::Head(head) => [Some(Part::Head(head)), None],
            Row::End => [Some(Part::End), None],
            Row::Cards { projects, .. } => {
                let part = |at: usize| {
                    let project = self.cards.project(*projects.get(at)?);
                    Some(Part::Project(&project.project.id))
                };
                [part(0), part(1)]
            }
        }
    }

    fn keys(&self) -> Vec<RowKey<'_>> {
        (0..self.len()).map(|ix| self.key(ix)).collect()
    }

    fn same_cards(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.cards, &other.cards) && self.two_column == other.two_column
    }

    fn same_heights(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.expanded, &other.expanded) && self.bump == other.bump
    }
}

/// The row of the first card, the project with the most threads.
fn front_of(keys: &[RowKey]) -> Option<usize> {
    let is_front = |key: &RowKey| !matches!(key[0], Some(Part::Head(_)));
    keys.iter().position(is_front)
}

/// The row to put at the top after a change that replaced the one that was there.
fn new_top(
    old: &[RowKey],
    new: &[RowKey],
    replaced_end: usize,
    top: ListOffset,
) -> Option<ListOffset> {
    let (old_front, new_front) = (front_of(old), front_of(new));
    if old_front == Some(top.item_ix) {
        let item_ix = new_front?;
        return Some(ListOffset { item_ix, ..top });
    }
    // The project that becomes the busiest jumps to the front; what the reader sees must not follow it.
    let positions: HashMap<Part, usize> = new
        .iter()
        .enumerate()
        .filter(|(ix, _)| Some(*ix) != new_front)
        .flat_map(|(ix, key)| key.iter().flatten().map(move |part| (*part, ix)))
        .collect();
    let (old_ix, item_ix) = (top.item_ix..replaced_end).find_map(|ix| {
        let mut parts = old[ix].iter().flatten();
        Some((ix, *parts.find_map(|part| positions.get(part))?))
    })?;
    Some(ListOffset {
        item_ix,
        offset_in_item: if old_ix == top.item_ix {
            top.offset_in_item
        } else {
            px(0.0)
        },
    })
}

/// Lives as long as Home stays on screen, so Home opens at the top.
struct HomeScroll {
    list: ListState,
    rows: Option<Rows>,
    /// The width at which rows not drawn yet got their guessed height.
    guessed_at: Option<Pixels>,
}

impl HomeScroll {
    fn new() -> Self {
        Self {
            list: ListState::new(0, ListAlignment::Top, px(OVERDRAW)),
            rows: None,
            guessed_at: None,
        }
    }

    fn guess_heights(&self) {
        let _ = self.list.clone().with_uniform_item_height(px(USUAL_CARD_H));
    }

    /// Replaces the smallest range that differs and keeps the row at the top where it was.
    fn splice(&self, old: &[RowKey], new: &[RowKey], composer: &FocusHandle) {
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
        let top = self.list.logical_scroll_top();
        // The list keeps drawing the composer off-screen while it holds the focus.
        let handles = new[added]
            .iter()
            .map(|key| (key[0] == Some(Part::Head(Head::Composer))).then(|| composer.clone()));
        self.list.splice_focusable(replaced.clone(), handles);
        self.guess_heights();
        if replaced.contains(&top.item_ix)
            && let Some(top) = new_top(old, new, replaced.end, top)
        {
            self.list.scroll_to(top);
        }
    }

    /// Brings the list up to date with `rows` before it is laid out.
    fn sync(&mut self, rows: &Rows, composer: &FocusHandle) -> ListState {
        let old = self.rows.replace(rows.clone());
        let same_cards = old.as_ref().is_some_and(|old| old.same_cards(rows));
        let same_heads = old.as_ref().is_some_and(|old| old.heads == rows.heads);
        if !same_cards || !same_heads {
            let old_keys = old.as_ref().map(Rows::keys).unwrap_or_default();
            self.splice(&old_keys, &rows.keys(), composer);
        }
        let same_heights = same_cards && old.is_some_and(|old| old.same_heights(rows));
        // Nothing tells when a block above the cards changes height; there are at most six.
        let stale = if same_heights {
            rows.heads.len()
        } else {
            rows.len()
        };
        self.list.remeasure_items(0..stale);
        self.list.clone()
    }
}

/// Home as a virtual list.
#[derive(IntoElement)]
pub(super) struct HomeList {
    pub(super) page: Rc<HomePage>,
    pub(super) composer: FocusHandle,
    pub(super) session: Entity<DesktopSession>,
}

impl RenderOnce for HomeList {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            page,
            composer,
            session,
        } = self;
        let scroll = window.use_keyed_state("home-list", cx, |_, _| HomeScroll::new());
        let state = scroll.update(cx, |scroll, _| scroll.sync(&page.rows, &composer));
        if page.to_top {
            state.scroll_to(ListOffset::default());
        }
        let rows = list(state, move |ix, _, cx| {
            session.update(cx, |session, cx| page.render_row(ix, session, cx))
        });
        // The list drops its guesses at every new width, the first included.
        let guess = canvas(
            move |bounds, _, cx| {
                scroll.update(cx, |scroll, _| {
                    if scroll.guessed_at != Some(bounds.size.width) {
                        scroll.guessed_at = Some(bounds.size.width);
                        scroll.guess_heights();
                    }
                });
            },
            |_, _, _, _| {},
        );
        div()
            .relative()
            .size_full()
            .child(rows.size_full())
            .child(guess.absolute().size_full())
    }
}

/// Centres `child` in the page column, `gap` below the row above.
pub(super) fn page_row(gap: f32, child: AnyElement) -> AnyElement {
    let column = super::page_column().pt(px(gap)).child(child);
    col().w_full().child(column).into_any_element()
}
