//! Rows whose images or design cards are still loading, measured again when the load ends.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{App, Global};

use super::registry;
use super::rows::RowId;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Wait {
    /// For the load under this cache key.
    Load(String),
    /// For any load to end, because too many run at once.
    Slot,
}

impl Wait {
    fn ends_with(&self, key: &str) -> bool {
        match self {
            Self::Load(held) => held == key,
            Self::Slot => true,
        }
    }
}

/// What the row being built waits for; `None` between rows.
#[derive(Default)]
struct Asked(Option<Vec<Wait>>);

impl Global for Asked {}

fn note(wait: Wait, cx: &mut App) {
    if let Some(waits) = &mut cx.default_global::<Asked>().0 {
        waits.push(wait);
    }
}

/// The row being built shows a placeholder until the load under `key` ends.
pub(crate) fn waits_for(key: &str, cx: &mut App) {
    note(Wait::Load(key.to_owned()), cx);
}

/// The row being built shows a placeholder until another load ends.
pub(crate) fn waits_for_slot(cx: &mut App) {
    note(Wait::Slot, cx);
}

/// The load under `key` stopped, whatever the outcome. It does not ask for a frame.
pub(crate) fn ended(key: &str, cx: &mut App) {
    let key = key.to_owned();
    // A refusal comes while a list lays out its rows, and that list cannot change yet.
    cx.defer(move |cx| {
        for view in registry::views(cx) {
            view.read(cx).load_ended(&key);
        }
    });
}

/// The waiting rows of one conversation; never more than its loaded rows.
#[derive(Clone, Default)]
pub(super) struct LateRows(Rc<RefCell<HashMap<RowId, Vec<Wait>>>>);

impl LateRows {
    /// Builds a row and notes what it waits for.
    pub(super) fn build<R>(
        &self,
        row: &RowId,
        cx: &mut App,
        build: impl FnOnce(&mut App) -> R,
    ) -> R {
        cx.default_global::<Asked>().0 = Some(Vec::new());
        let built = build(cx);
        let waits = cx.default_global::<Asked>().0.take();
        let mut rows = self.0.borrow_mut();
        match waits.filter(|waits| !waits.is_empty()) {
            Some(waits) => rows.insert(row.clone(), waits),
            None => rows.remove(row),
        };
        built
    }

    /// Takes out the rows that waited for `key`; one that still waits comes back when it is built.
    pub(super) fn take(&self, key: &str) -> Vec<RowId> {
        let mut rows = self.0.borrow_mut();
        let ended = rows.extract_if(|_, waits| waits.iter().any(|wait| wait.ends_with(key)));
        ended.map(|(row, _)| row).collect()
    }

    pub(super) fn retain(&self, is_shown: impl Fn(&RowId) -> bool) {
        self.0.borrow_mut().retain(|row, _| is_shown(row));
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.borrow().len()
    }
}

#[cfg(test)]
#[path = "late_tests.rs"]
mod tests;
