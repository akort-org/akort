//! Read and dismissed journal row ids; kept beside `setup_skipped` in device storage.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use akort_proto::MAX_ACTIVITY_ROWS;
use parking_lot::Mutex;

use crate::ClientError;
use crate::client::Rpc;
use crate::outbox::LocalBatch;
use crate::store::AkortStore;
use crate::store::activity::is_activity_row_id;

#[cfg(test)]
mod tests;

/// Journal row ids. An id is never used twice, so a mark can never apply to another event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityMarks {
    pub read: BTreeSet<String>,
    pub dismissed: BTreeSet<String>,
}

impl ActivityMarks {
    pub fn is_empty(&self) -> bool {
        self.read.is_empty() && self.dismissed.is_empty()
    }

    /// True iff this exact journal row id is marked read.
    pub fn is_read(&self, id: &str) -> bool {
        self.read.contains(id)
    }

    /// True iff this exact journal row id is marked dismissed.
    pub fn is_dismissed(&self, id: &str) -> bool {
        self.dismissed.contains(id)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_set("read", &self.read)?;
        validate_set("dismissed", &self.dismissed)?;
        Ok(())
    }

    /// Encodes `read` on line 1 and `dismissed` on line 2, space-separated.
    pub fn to_storage_string(&self) -> String {
        let mut out = String::new();
        for (idx, id) in self.read.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            out.push_str(id);
        }
        out.push('\n');
        for (idx, id) in self.dismissed.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            out.push_str(id);
        }
        out
    }

    /// Decodes the two-line space-separated representation, refusing malformed or oversized sets.
    pub fn from_storage_string(raw: &str) -> Result<Self, String> {
        let Some((read_line, dismissed_line)) = raw.split_once('\n') else {
            return Err("activity_marks must have two lines".to_owned());
        };
        if dismissed_line.contains('\n') {
            return Err("activity_marks has more than two lines".to_owned());
        }
        let marks = Self {
            read: parse_id_line("read", read_line)?,
            dismissed: parse_id_line("dismissed", dismissed_line)?,
        };
        marks.validate()?;
        Ok(marks)
    }
}

fn validate_set(name: &str, ids: &BTreeSet<String>) -> Result<(), String> {
    if ids.len() > MAX_ACTIVITY_ROWS {
        return Err(format!(
            "activity_marks.{name} has {} ids (max {MAX_ACTIVITY_ROWS})",
            ids.len()
        ));
    }
    for id in ids {
        if !is_activity_row_id(id) {
            return Err(format!("activity_marks.{name} has malformed id `{id}`"));
        }
    }
    Ok(())
}

fn parse_id_line(name: &str, line: &str) -> Result<BTreeSet<String>, String> {
    let mut set = BTreeSet::new();
    if line.is_empty() {
        return Ok(set);
    }
    for id in line.split(' ') {
        if !is_activity_row_id(id) {
            return Err(format!("activity_marks.{name} has malformed id `{id}`"));
        }
        if !set.insert(id.to_owned()) {
            return Err(format!("activity_marks.{name} has duplicate id `{id}`"));
        }
        if set.len() > MAX_ACTIVITY_ROWS {
            return Err(format!(
                "activity_marks.{name} exceeds max {MAX_ACTIVITY_ROWS} ids"
            ));
        }
    }
    Ok(set)
}

/// Process-wide monotonic sequence for activity marks saves across all `AkortStore` instances.
static NEXT_MARKS_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct CachedMarks {
    marks: Option<ActivityMarks>,
    refused: Option<String>,
    logged_refused: bool,
    seq: u64,
}

#[derive(Default)]
pub(in crate::store) struct MarksState {
    cached: Mutex<CachedMarks>,
    /// Held for a whole commit, so the last write to land carries the newest marks.
    write: tokio::sync::Mutex<()>,
}

impl MarksState {
    /// Takes the stored marks unless the caller already saved newer ones while reading.
    pub(in crate::store) fn fill(&self, stored: ActivityMarks, refused: Option<String>) {
        let (marks, reason) = match refused {
            Some(reason) => (ActivityMarks::default(), Some(reason)),
            None => match stored.validate() {
                Ok(()) => (stored, None),
                Err(reason) => (ActivityMarks::default(), Some(reason)),
            },
        };
        let mut cached = self.cached.lock();
        if cached.marks.is_some() {
            return;
        }
        cached.marks = Some(marks);
        if let Some(reason) = reason {
            if !cached.logged_refused {
                tracing::warn!(
                    %reason,
                    "malformed activity marks refused; starting with empty marks"
                );
                cached.logged_refused = true;
            }
            cached.refused = Some(reason);
        } else {
            cached.refused = None;
        }
    }
}

impl AkortStore {
    /// Read and dismissed journal row ids held in memory; empty until loaded or after refusal.
    pub fn activity_marks(&self) -> ActivityMarks {
        self.inner
            .marks
            .cached
            .lock()
            .marks
            .clone()
            .unwrap_or_default()
    }

    /// Reason stored marks were refused on load; cleared by the next successful save.
    pub fn activity_marks_refused(&self) -> Option<String> {
        self.inner.marks.cached.lock().refused.clone()
    }

    /// Reads stored activity marks on its own, for a store whose outbox was not restored.
    pub fn load_activity_marks(&self) -> Rpc<()> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let local = inner.storage.load(inner.scope.clone()).await?;
            inner
                .marks
                .fill(local.activity_marks, local.activity_marks_refused);
            Ok(())
        })
    }

    /// Updates the in-memory marks at once and persists them to device storage.
    pub fn save_activity_marks(&self, marks: &ActivityMarks) -> Rpc<()> {
        if let Err(reason) = marks.validate() {
            return Box::pin(async move { Err(ClientError::InvalidArgument(reason)) });
        }
        let inner = self.inner.clone();
        let seq = NEXT_MARKS_SEQ.fetch_add(1, Ordering::Relaxed);
        let to_write = marks.clone();
        {
            let mut cached = inner.marks.cached.lock();
            if seq >= cached.seq {
                cached.seq = seq;
                cached.marks = Some(to_write.clone());
            }
        }
        Box::pin(async move {
            let _turn = inner.marks.write.lock().await;
            let mut batch = LocalBatch::new(inner.scope.clone());
            batch.activity_marks = Some(to_write);
            batch.activity_marks_seq = seq;
            inner.storage.commit(batch).await?;
            let mut cached = inner.marks.cached.lock();
            cached.refused = None;
            cached.logged_refused = false;
            Ok(())
        })
    }
}
