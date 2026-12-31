//! Where each row of a conversation stands, computed from sparse marks and never from an entry per message.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use akort_client::ThreadWindow;
use gpui::{ElementId, SharedString};

use super::replies::Replies;

/// Identity of a row that survives any change of its position or content.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[doc(hidden)]
pub enum RowId {
    /// A message, by its key in the thread's window.
    Item(SharedString),
    Batch(SharedString),
    Worker(SharedString),
    /// Workers left out of the group under this batch, or out of the group that has none.
    MoreWorkers(Option<SharedString>),
    /// A route switch that no message records.
    RouteSwitch(SharedString),
    /// A sent message without a host row, by request ID.
    Outgoing(SharedString),
    /// Loads older messages, or says why that failed.
    Older,
    Verification(SharedString),
}

impl RowId {
    pub(crate) fn element_id(&self) -> ElementId {
        let (kind, id) = match self {
            Self::Item(id) => ("item", id.as_ref()),
            Self::Batch(id) => ("batch", id.as_ref()),
            Self::Worker(id) => ("worker", id.as_ref()),
            Self::MoreWorkers(batch) => ("more-workers", batch.as_deref().unwrap_or_default()),
            Self::RouteSwitch(id) => ("route-switch", id.as_ref()),
            Self::Outgoing(id) => ("outgoing", id.as_ref()),
            Self::Older => ("older", ""),
            Self::Verification(id) => ("verification", id.as_ref()),
        };
        SharedString::from(format!("chat-row-{kind}-{id}")).into()
    }
}

/// One row as the renderers get it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) id: RowId,
    /// Window index of the message behind the row; for an announced worker, its spawn notice.
    pub(crate) item: Option<usize>,
    /// How many workers a `MoreWorkers` row stands for.
    pub(crate) hidden_workers: usize,
}

/// A row that is not a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Extra {
    pub(super) id: RowId,
    pub(super) hidden_workers: usize,
}

impl From<RowId> for Extra {
    fn from(id: RowId) -> Self {
        Self {
            id,
            hidden_workers: 0,
        }
    }
}

impl Extra {
    fn row(&self) -> Row {
        Row {
            id: self.id.clone(),
            item: None,
            hidden_workers: self.hidden_workers,
        }
    }
}

/// How a marked message shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ItemRow {
    #[default]
    Shown,
    /// Another row stands in its place.
    As(RowId),
    Hidden,
}

/// A message with rows before it, or one that does not show as itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Mark {
    pub(super) before: Vec<Extra>,
    pub(super) item: ItemRow,
}

impl Mark {
    fn rows(&self) -> usize {
        self.before.len() + self.shown()
    }

    fn shown(&self) -> usize {
        usize::from(self.item != ItemRow::Hidden)
    }
}

/// Sums over the marks before a point.
#[derive(Clone, Copy, Debug, Default)]
struct Sums {
    marks: usize,
    extras: usize,
    shown: usize,
}

#[derive(Debug)]
struct Placed {
    /// Counts messages from a fixed one, so older pages and new messages leave it as it is.
    key: i64,
    sums: Sums,
    mark: Mark,
}

#[derive(Clone, Copy, Debug)]
enum Place {
    Before(i64, usize),
    Item(i64),
    End(usize),
}

/// Everything about a conversation that is not one plain row per message.
#[derive(Debug)]
pub(super) struct Sparse {
    /// Whether an unmarked message shows.
    shows_unmarked: bool,
    marks: Vec<Placed>,
    total: Sums,
    /// Rows after the last message.
    end: Vec<Extra>,
    places: HashMap<RowId, Place>,
}

impl Default for Sparse {
    fn default() -> Self {
        Self::new(true, [], Vec::new())
    }
}

impl Sparse {
    /// `marks` must come in key order, one per key.
    pub(super) fn new(
        shows_unmarked: bool,
        marks: impl IntoIterator<Item = (i64, Mark)>,
        end: Vec<Extra>,
    ) -> Self {
        let mut sums = Sums::default();
        let mut places = HashMap::new();
        let marks: Vec<Placed> = marks
            .into_iter()
            .map(|(key, mark)| {
                for (ix, extra) in mark.before.iter().enumerate() {
                    places.insert(extra.id.clone(), Place::Before(key, ix));
                }
                if let ItemRow::As(id) = &mark.item {
                    places.insert(id.clone(), Place::Item(key));
                }
                let placed = Placed { key, sums, mark };
                sums.marks += 1;
                sums.extras += placed.mark.before.len();
                sums.shown += placed.mark.shown();
                placed
            })
            .collect();
        for (ix, extra) in end.iter().enumerate() {
            places.insert(extra.id.clone(), Place::End(ix));
        }
        #[cfg(test)]
        super::counters::sparse_built(marks.len() + places.len());
        Self {
            shows_unmarked,
            marks,
            total: sums,
            end,
            places,
        }
    }

    /// Ids of the rows that are not messages, in no particular order.
    pub(super) fn extra_ids(&self) -> impl Iterator<Item = &RowId> {
        self.places.keys()
    }
}

/// The order of a conversation's rows: `Older`, the messages with their marks, the end rows, the tail.
#[derive(Clone, Debug, Default)]
pub(super) struct RowMap {
    messages: usize,
    /// The key of the first message.
    origin: i64,
    has_older: bool,
    sparse: Arc<Sparse>,
    /// Sent messages and the verification card; few, and changed more often than the rest.
    tail: Arc<[RowId]>,
}

impl RowMap {
    pub(super) fn new(
        messages: usize,
        origin: i64,
        has_older: bool,
        sparse: Arc<Sparse>,
        tail: Arc<[RowId]>,
    ) -> Self {
        let keys = origin..origin + as_key(messages);
        debug_assert!(sparse.marks.iter().all(|mark| keys.contains(&mark.key)));
        Self {
            messages,
            origin,
            has_older,
            sparse,
            tail,
        }
    }

    pub(super) fn origin(&self) -> i64 {
        self.origin
    }

    pub(super) fn sparse(&self) -> &Arc<Sparse> {
        &self.sparse
    }

    pub(super) fn len(&self) -> usize {
        self.tail_start() + self.tail.len()
    }

    /// Position of the first sent message, or the end.
    pub(super) fn tail_start(&self) -> usize {
        self.cell_start(self.messages) + self.sparse.end.len()
    }

    /// Position of the first row that belongs to message `index`; rows before it included.
    pub(super) fn cell_start(&self, index: usize) -> usize {
        let sums = self.sums_before(index);
        self.lead() + sums.extras + self.shown_among(index, sums)
    }

    /// Messages at `index` and after it that show, as themselves or as another row.
    pub(super) fn shown_from(&self, index: usize) -> usize {
        self.shown_before(self.messages) - self.shown_before(index)
    }

    /// Position of the row that stands for message `index`; `None` when it does not show.
    pub(super) fn position_of_message(&self, index: usize) -> Option<usize> {
        match self.mark(index) {
            Some(mark) if mark.item == ItemRow::Hidden => None,
            Some(mark) => Some(self.cell_start(index) + mark.before.len()),
            None => self.sparse.shows_unmarked.then(|| self.cell_start(index)),
        }
    }

    /// Indices of the marked messages in `range`, in order, with their marks.
    pub(super) fn marks_in(
        &self,
        range: std::ops::Range<usize>,
    ) -> impl Iterator<Item = (usize, &Mark)> {
        let first = self.sums_before(range.start).marks;
        let last = self.sums_before(range.end).marks;
        self.sparse.marks[first..last]
            .iter()
            .map(|placed| (self.index(placed.key), &placed.mark))
    }

    fn lead(&self) -> usize {
        usize::from(self.has_older)
    }

    fn key(&self, index: usize) -> i64 {
        self.origin + as_key(index)
    }

    fn index(&self, key: i64) -> usize {
        usize::try_from(key - self.origin).expect("a mark belongs to a loaded message")
    }

    fn mark(&self, index: usize) -> Option<&Mark> {
        let marks = &self.sparse.marks;
        let at = marks.binary_search_by_key(&self.key(index), |mark| mark.key);
        at.ok().map(|at| &marks[at].mark)
    }

    fn sums_before(&self, index: usize) -> Sums {
        let marks = &self.sparse.marks;
        let at = marks.partition_point(|mark| mark.key < self.key(index));
        marks.get(at).map_or(self.sparse.total, |mark| mark.sums)
    }

    fn shown_among(&self, index: usize, sums: Sums) -> usize {
        let unmarked = index - sums.marks;
        sums.shown + usize::from(self.sparse.shows_unmarked) * unmarked
    }

    fn shown_before(&self, index: usize) -> usize {
        self.shown_among(index, self.sums_before(index))
    }

    fn row(&self, position: usize, window: &ThreadWindow) -> Option<Row> {
        let Some(at) = position.checked_sub(self.lead()) else {
            return Some(Extra::from(RowId::Older).row());
        };
        if let Some(after) = position.checked_sub(self.cell_start(self.messages)) {
            let sparse = &self.sparse;
            return match after.checked_sub(sparse.end.len()) {
                None => Some(sparse.end[after].row()),
                Some(sent) => Some(Extra::from(self.tail.get(sent)?.clone()).row()),
            };
        }
        let marks = &self.sparse.marks;
        let start = |placed: &Placed| {
            placed.sums.extras + self.shown_among(self.index(placed.key), placed.sums)
        };
        let next = marks.partition_point(|placed| start(placed) <= at);
        let Some(placed) = next.checked_sub(1).map(|last| &marks[last]) else {
            return message_row(window, at);
        };
        let (offset, mark) = (at - start(placed), &placed.mark);
        if let Some(extra) = mark.before.get(offset) {
            return Some(extra.row());
        }
        let index = self.index(placed.key);
        match offset.checked_sub(mark.rows()) {
            Some(after) => message_row(window, index + 1 + after),
            None => match &mark.item {
                ItemRow::As(id) => Some(Row {
                    id: id.clone(),
                    item: Some(index),
                    hidden_workers: 0,
                }),
                ItemRow::Shown | ItemRow::Hidden => message_row(window, index),
            },
        }
    }

    fn position_of(&self, id: &RowId, window: &ThreadWindow) -> Option<usize> {
        match id {
            RowId::Older => self.has_older.then_some(0),
            RowId::Item(id) => self.position_of_message(window.index_of(id)?),
            RowId::Outgoing(_) | RowId::Verification(_) => {
                let at = self.tail.iter().position(|row| row == id)?;
                Some(self.tail_start() + at)
            }
            RowId::Batch(_) | RowId::Worker(_) | RowId::MoreWorkers(_) | RowId::RouteSwitch(_) => {
                match *self.sparse.places.get(id)? {
                    Place::Before(key, ix) => Some(self.cell_start(self.index(key)) + ix),
                    Place::Item(key) => self.position_of_message(self.index(key)),
                    Place::End(ix) => Some(self.cell_start(self.messages) + ix),
                }
            }
        }
    }
}

fn as_key(index: usize) -> i64 {
    i64::try_from(index).expect("a window has fewer rows than i64 counts")
}

fn message_row(window: &ThreadWindow, index: usize) -> Option<Row> {
    let id = window.id(index)?;
    Some(Row {
        id: RowId::Item(SharedString::from(id.clone())),
        item: Some(index),
        hidden_workers: 0,
    })
}

/// The rows of a conversation at one moment; a clone copies pointers only.
#[derive(Clone, Default)]
#[doc(hidden)]
pub struct ChatRows {
    pub(super) window: Arc<ThreadWindow>,
    pub(super) map: RowMap,
    /// Shared with every copy, so an older one sees the replies of the newest.
    pub(super) replies: Rc<RefCell<Replies>>,
}

impl ChatRows {
    #[doc(hidden)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[doc(hidden)]
    pub fn window(&self) -> &Arc<ThreadWindow> {
        &self.window
    }

    pub(crate) fn row(&self, position: usize) -> Option<Row> {
        self.map.row(position, &self.window)
    }

    /// An announced worker is found by its own ID and by the ID of its spawn notice; a hidden message is not.
    pub(crate) fn position_of(&self, id: &RowId) -> Option<usize> {
        self.map.position_of(id, &self.window)
    }
}

#[cfg(test)]
#[path = "rows_tests.rs"]
mod tests;
