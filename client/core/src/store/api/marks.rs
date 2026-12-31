//! Read and dismissed journal row ids; kept beside `setup_skipped` in device storage.

use std::collections::BTreeSet;

use akort_proto::MAX_ACTIVITY_ROWS;
use parking_lot::Mutex;

use crate::ClientError;
use crate::client::Rpc;
use crate::outbox::LocalBatch;
use crate::store::AkortStore;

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

    pub fn validate(&self) -> Result<(), String> {
        validate_set("read", &self.read)?;
        validate_set("dismissed", &self.dismissed)?;
        Ok(())
    }
}

fn validate_set(name: &str, ids: &BTreeSet<String>) -> Result<(), String> {
    if ids.len() > MAX_ACTIVITY_ROWS {
        return Err(format!(
            "activity_marks.{name} has {} ids (max {MAX_ACTIVITY_ROWS})",
            ids.len()
        ));
    }
    if ids.iter().any(String::is_empty) {
        return Err(format!("activity_marks.{name} contains an empty id"));
    }
    Ok(())
}

#[derive(Default)]
struct CachedMarks {
    marks: Option<ActivityMarks>,
    refused: Option<String>,
    logged_refused: bool,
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
        inner.marks.cached.lock().marks = Some(marks.clone());
        Box::pin(async move {
            let _turn = inner.marks.write.lock().await;
            let mut batch = LocalBatch::new(inner.scope.clone());
            batch.activity_marks = inner.marks.cached.lock().marks.clone();
            inner.storage.commit(batch).await?;
            let mut cached = inner.marks.cached.lock();
            cached.refused = None;
            cached.logged_refused = false;
            Ok(())
        })
    }
}
