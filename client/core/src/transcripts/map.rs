//! The windows of all resident threads.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use super::trie::hash_id;
use super::{ThreadWindow, TranscriptItemMut, counters};
use crate::v1::TranscriptItem;

/// Loaded transcript rows by thread, with the surface of a map from row id to row.
///
/// A row id belongs to one thread. Iteration runs in (thread id, ordinal, row id) order and reads every row:
/// use `thread` wherever one thread is enough. An emptied window stays only while it says something
/// about its thread, such as that older messages exist.
#[derive(Default)]
pub struct Transcripts {
    windows: BTreeMap<Arc<str>, Arc<ThreadWindow>>,
    /// Threads whose window changed, came or went since `take_touched`.
    touched: BTreeSet<Arc<str>>,
}

impl Transcripts {
    /// The window of a resident thread.
    pub fn thread(&self, thread_id: &str) -> Option<&Arc<ThreadWindow>> {
        self.windows.get(thread_id)
    }

    /// The resident threads in id order.
    pub fn threads(
        &self,
    ) -> impl DoubleEndedIterator<Item = (&str, &Arc<ThreadWindow>)> + ExactSizeIterator {
        self.windows.iter().map(|(id, window)| (&**id, window))
    }

    pub fn get(&self, id: &str) -> Option<&TranscriptItem> {
        self.held(id).map(|(_, row)| &**row)
    }

    pub fn contains_key(&self, id: &str) -> bool {
        self.owner(id).is_some()
    }

    pub fn len(&self) -> usize {
        self.windows.values().map(|window| window.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.values().all(|window| window.is_empty())
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&String, &TranscriptItem)> {
        self.windows
            .values()
            .flat_map(|window| window.entries())
            .map(|(id, row)| (&**id, &**row))
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &String> {
        self.windows.values().flat_map(|window| window.ids())
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &TranscriptItem> {
        self.iter().map(|(_, row)| row)
    }

    /// Adds or replaces a row in the thread it names, taking it from any other thread that held its id.
    pub fn insert(&mut self, id: String, item: TranscriptItem) -> Option<Arc<TranscriptItem>> {
        self.put(Arc::new(id), Arc::new(item))
    }

    pub fn remove(&mut self, id: &str) -> Option<Arc<TranscriptItem>> {
        let owner = Arc::clone(self.owner(id)?);
        self.take(&owner, id)
    }

    /// Access to change a row in place; the row is put back when the guard drops.
    pub fn get_mut(&mut self, id: &str) -> Option<TranscriptItemMut<'_>> {
        let hash = hash_id(id);
        let (key, row) = self
            .windows
            .values()
            .find_map(|window| window.entry_hashed(hash, id))?;
        let (id, item) = (Arc::clone(&key.id), Arc::clone(row));
        Some(TranscriptItemMut {
            map: self,
            id,
            item,
            touched: false,
        })
    }

    /// Keeps the rows `keep` accepts; a window that loses none is left as it is.
    pub fn retain(&mut self, mut keep: impl FnMut(&String, &TranscriptItem) -> bool) {
        let touched = &mut self.touched;
        self.windows.retain(|thread_id, window| {
            let dropped: Vec<Arc<String>> = window
                .entries()
                .filter(|(id, row)| !keep(id, row))
                .map(|(id, _)| Arc::clone(id))
                .collect();
            if dropped.is_empty() {
                return true;
            }
            touched.insert(Arc::clone(thread_id));
            let window = Arc::make_mut(window);
            window.remove_all(dropped.iter().map(|id| id.as_str()));
            !window.is_blank()
        });
    }

    /// `insert` for a row that is shared already; an equal row leaves its window untouched.
    pub(crate) fn put(
        &mut self,
        id: Arc<String>,
        item: Arc<TranscriptItem>,
    ) -> Option<Arc<TranscriptItem>> {
        let hash = hash_id(&id);
        let held = self.windows.iter().find_map(|(thread_id, window)| {
            let (_, row) = window.entry_hashed(hash, &id)?;
            Some((thread_id, row))
        });
        let moved = match held {
            Some((_, row)) if *row == item => return Some(Arc::clone(row)),
            Some((owner, _)) if **owner != *item.thread_id => {
                let owner = Arc::clone(owner);
                self.take(&owner, &id)
            }
            _ => None,
        };
        self.touch(&item.thread_id);
        let replaced = match self.windows.get_mut(item.thread_id.as_str()) {
            Some(window) => Arc::make_mut(window).upsert(id, item),
            None => {
                let thread_id = Arc::from(item.thread_id.as_str());
                let window = ThreadWindow::from_rows([(id, item)]);
                self.windows.insert(thread_id, Arc::new(window));
                None
            }
        };
        moved.or(replaced)
    }

    fn take(&mut self, thread_id: &str, id: &str) -> Option<Arc<TranscriptItem>> {
        self.touch(thread_id);
        let window = Arc::make_mut(self.windows.get_mut(thread_id)?);
        let removed = window.remove(id);
        if window.is_blank() {
            self.windows.remove(thread_id);
        }
        removed
    }

    /// A loaded row and the thread that holds it.
    pub(crate) fn held(&self, id: &str) -> Option<(&str, &Arc<TranscriptItem>)> {
        let hash = hash_id(id);
        self.windows.iter().find_map(|(thread_id, window)| {
            let (_, row) = window.entry_hashed(hash, id)?;
            Some((&**thread_id, row))
        })
    }

    /// The thread whose window holds the row; the id is hashed once for all windows.
    fn owner(&self, id: &str) -> Option<&Arc<str>> {
        let hash = hash_id(id);
        self.windows
            .iter()
            .find(|(_, window)| window.ordinals.get_hashed(hash, id).is_some())
            .map(|(thread_id, _)| thread_id)
    }
}

impl Transcripts {
    /// Changes the window of a resident thread; `None` when the thread is not resident.
    ///
    /// Rows put in here must name this thread and must not be held by another one.
    pub(crate) fn change_thread<R>(
        &mut self,
        thread_id: &str,
        change: impl FnOnce(&mut ThreadWindow) -> R,
    ) -> Option<R> {
        self.touch(thread_id);
        self.windows
            .get_mut(thread_id)
            .map(|window| change(Arc::make_mut(window)))
    }

    /// Makes a thread resident with this window and returns the one it replaces.
    pub(crate) fn insert_thread(
        &mut self,
        thread_id: &str,
        window: Arc<ThreadWindow>,
    ) -> Option<Arc<ThreadWindow>> {
        self.touch(thread_id);
        self.windows.insert(Arc::from(thread_id), window)
    }

    pub(crate) fn remove_thread(&mut self, thread_id: &str) -> Option<Arc<ThreadWindow>> {
        self.touch(thread_id);
        self.windows.remove(thread_id)
    }

    pub(crate) fn has_touched(&self) -> bool {
        !self.touched.is_empty()
    }

    pub(crate) fn take_touched(&mut self) -> BTreeSet<Arc<str>> {
        std::mem::take(&mut self.touched)
    }

    fn touch(&mut self, thread_id: &str) {
        if !self.touched.contains(thread_id) {
            self.touched.insert(Arc::from(thread_id));
        }
    }
}

impl Clone for Transcripts {
    fn clone(&self) -> Self {
        counters::spine_pointers_cloned(self.windows.len());
        Self {
            windows: self.windows.clone(),
            touched: self.touched.clone(),
        }
    }
}

impl fmt::Debug for Transcripts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(&self.windows).finish()
    }
}

impl PartialEq for Transcripts {
    fn eq(&self, other: &Self) -> bool {
        self.windows.len() == other.windows.len()
            && self.threads().zip(other.threads()).all(
                |((id, window), (other_id, other_window))| {
                    id == other_id && (Arc::ptr_eq(window, other_window) || window == other_window)
                },
            )
    }
}

impl From<BTreeMap<String, TranscriptItem>> for Transcripts {
    fn from(items: BTreeMap<String, TranscriptItem>) -> Self {
        let mut threads: BTreeMap<Arc<str>, Vec<_>> = BTreeMap::new();
        for (id, item) in items {
            let row = (Arc::new(id), Arc::new(item));
            match threads.get_mut(row.1.thread_id.as_str()) {
                Some(rows) => rows.push(row),
                None => {
                    threads.insert(Arc::from(row.1.thread_id.as_str()), vec![row]);
                }
            }
        }
        let windows = threads
            .into_iter()
            .map(|(id, rows)| (id, Arc::new(ThreadWindow::from_rows(rows))))
            .collect::<BTreeMap<_, _>>();
        let touched = windows.keys().cloned().collect();
        Self { windows, touched }
    }
}

impl FromIterator<(String, TranscriptItem)> for Transcripts {
    fn from_iter<I: IntoIterator<Item = (String, TranscriptItem)>>(items: I) -> Self {
        BTreeMap::from_iter(items).into()
    }
}
