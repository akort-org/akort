//! Manual downloads: they have no saved attempt, so the runtime knows each one from its admission to its commit.

use std::path::Path;
use std::sync::Arc;

use super::ownership::{Download, Party, Subject, may_touch};
use super::{CancelledDownload, StageAttempt, UpdaterRuntime, runtime_for};
use crate::storage::Tx;

/// One `StageUpdate` command that is under way; a cancel can end it in every stage of its work.
#[doc(hidden)]
pub struct ManualDownload {
    runtime: Arc<UpdaterRuntime>,
    pub(super) id: u64,
}

pub(super) struct ManualEntry {
    version: String,
    is_cancelled: bool,
}

impl ManualDownload {
    /// Register it before reading the saved state under the projection's lock: a cancel then either finds it or is seen.
    #[doc(hidden)]
    pub fn register(state_dir: &Path, version: &str) -> Arc<Self> {
        let runtime = runtime_for(state_dir);
        let mut inner = runtime.inner.lock();
        inner.next_manual_id += 1;
        let id = inner.next_manual_id;
        let entry = ManualEntry {
            version: version.to_owned(),
            is_cancelled: false,
        };
        inner.manual_downloads.insert(id, entry);
        drop(inner);
        Arc::new(Self { runtime, id })
    }

    #[doc(hidden)]
    pub fn is_cancelled(&self) -> bool {
        let inner = self.runtime.inner.lock();
        let entry = inner.manual_downloads.get(&self.id);
        entry.is_none_or(|entry| entry.is_cancelled)
    }
}

impl Drop for ManualDownload {
    fn drop(&mut self) {
        self.runtime.inner.lock().manual_downloads.remove(&self.id);
    }
}

/// What a cancel ended in the runtime.
pub(super) struct Ended {
    pub(super) download: CancelledDownload,
    /// The version of the holder of the slot, if the cancel is meant for it.
    pub(super) holder_version: Option<String>,
    pub(super) is_any: bool,
    /// Whether a download of another version has the slot and goes on.
    pub(super) spares_holder: bool,
}

/// Marks every download that a cancel of `requested` ends; a rollback of its transaction takes the marks back.
pub(super) fn end_downloads(
    tx: &mut Tx,
    state_dir: &Path,
    requested: Option<&str>,
    attempt: Option<&StageAttempt>,
) -> Ended {
    let cancel = Party::Cancel(requested);
    let is_ended =
        |download: Download<'_>| may_touch(&cancel, &Subject::Download(download)).is_ok();
    let attempt = attempt.filter(|attempt| is_ended(Download::of_attempt(attempt)));
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    let inner = &mut *guard;
    let mut manual_ids = Vec::new();
    for (id, entry) in &mut inner.manual_downloads {
        let download = Download {
            version: &entry.version,
            ..Default::default()
        };
        if !entry.is_cancelled && is_ended(download) {
            entry.is_cancelled = true;
            manual_ids.push(*id);
        }
    }
    let has_holder = inner.active_stage.is_some();
    let holder = inner.active_stage.as_mut();
    let holder = holder.filter(|h| is_ended(Download::of_holder(h.id, &h.by, &h.identity)));
    let was_cancelled = holder.as_ref().is_some_and(|holder| holder.is_cancelled);
    let holder = holder.map(|holder| {
        holder.is_cancelled = true;
        (holder.id, holder.identity.version.clone())
    });
    drop(guard);
    let (holder_id, holder_version) = holder.unzip();
    let ended = Ended {
        download: CancelledDownload {
            attempt_id: attempt.map(|attempt| attempt.attempt_id.clone()),
            holder_id,
        },
        is_any: holder_id.is_some() || attempt.is_some() || !manual_ids.is_empty(),
        spares_holder: has_holder && holder_id.is_none(),
        holder_version,
    };
    tx.on_rollback(move || {
        let mut inner = rt.inner.lock();
        for id in manual_ids {
            if let Some(entry) = inner.manual_downloads.get_mut(&id) {
                entry.is_cancelled = false;
            }
        }
        let holder = inner.active_stage.as_mut();
        if let Some(holder) = holder.filter(|holder| Some(holder.id) == holder_id) {
            holder.is_cancelled = was_cancelled;
        }
    });
    ended
}
