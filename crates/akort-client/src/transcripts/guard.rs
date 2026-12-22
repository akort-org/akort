//! In-place access to one row of the map.

use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use super::{Transcripts, counters};
use crate::v1::TranscriptItem;

/// One row being changed; dropping it puts the row back, so order, index and facts follow the change.
pub struct TranscriptItemMut<'a> {
    pub(super) map: &'a mut Transcripts,
    pub(super) id: Arc<String>,
    pub(super) item: Arc<TranscriptItem>,
    pub(super) touched: bool,
}

impl Deref for TranscriptItemMut<'_> {
    type Target = TranscriptItem;

    fn deref(&self) -> &TranscriptItem {
        &self.item
    }
}

impl DerefMut for TranscriptItemMut<'_> {
    fn deref_mut(&mut self) -> &mut TranscriptItem {
        if !self.touched {
            self.touched = true;
            // The map still holds the row, so the first change always copies it.
            counters::bodies_cloned(1);
        }
        Arc::make_mut(&mut self.item)
    }
}

impl Drop for TranscriptItemMut<'_> {
    fn drop(&mut self) {
        if self.touched {
            self.map.put(Arc::clone(&self.id), Arc::clone(&self.item));
        }
    }
}
