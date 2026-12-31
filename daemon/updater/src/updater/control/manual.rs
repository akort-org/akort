//! Manual downloads: they have no saved attempt, so the runtime knows each one from its admission to its commit.

use std::path::Path;
use std::sync::Arc;

use super::ownership::{Download, Party, Subject, may_touch};
use super::{CancelledDownload, CommitProof, StageAttempt, UpdaterRuntime, runtime_for};
use crate::storage::Tx;

/// One `StageUpdate` command that is under way; a cancel can end it in every stage of its work.
#[doc(hidden)]
pub struct ManualDownload {
    runtime: Arc<UpdaterRuntime>,
    pub(super) id: u64,
}

pub(super) struct ManualEntry {
    version: String,
    cancel: Option<CommitProof>,
    /// It took back the saved `staged` it repairs, which was the only thing that named its candidate.
    keeps_reference: bool,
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
            cancel: None,
            keeps_reference: false,
        };
        inner.manual_downloads.insert(id, entry);
        drop(inner);
        Arc::new(Self { runtime, id })
    }

    /// The last cancel meant for it, which may still roll back; ask the proof.
    #[doc(hidden)]
    pub fn cancel(&self) -> Option<CommitProof> {
        let inner = self.runtime.inner.lock();
        let entry = inner.manual_downloads.get(&self.id);
        entry.and_then(|entry| entry.cancel.clone())
    }

    /// In a host transaction no other one is open, so every cancel it can meet has ended.
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel().is_some_and(|cancel| cancel.has_committed())
    }

    pub(super) fn keep_reference(&self) {
        let mut inner = self.runtime.inner.lock();
        if let Some(entry) = inner.manual_downloads.get_mut(&self.id) {
            entry.keeps_reference = true;
        }
    }

    pub(super) fn keeps_reference(&self) -> bool {
        let inner = self.runtime.inner.lock();
        let entry = inner.manual_downloads.get(&self.id);
        entry.is_some_and(|entry| entry.keeps_reference)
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

/// Marks every download that a cancel of `requested` ends, with a proof that counts only once its transaction commits.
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
    let proof = CommitProof::of(tx);
    let is_free =
        |cancel: &Option<CommitProof>| !cancel.as_ref().is_some_and(|c| c.has_committed());
    let rt = runtime_for(state_dir);
    let mut guard = rt.inner.lock();
    let inner = &mut *guard;
    let mut ends_manual = false;
    for entry in inner.manual_downloads.values_mut() {
        let download = Download {
            version: &entry.version,
            ..Default::default()
        };
        if is_free(&entry.cancel) && is_ended(download) {
            entry.cancel = Some(proof.clone());
            ends_manual = true;
        }
    }
    let has_holder = inner.active_stage.is_some();
    let holder = inner.active_stage.as_mut();
    let holder = holder.filter(|h| is_ended(Download::of_holder(h.id, &h.by, &h.identity)));
    let holder = holder.map(|holder| {
        if is_free(&holder.cancel) {
            holder.cancel = Some(proof);
        }
        (holder.id, holder.identity.version.clone())
    });
    drop(guard);
    let (holder_id, holder_version) = holder.unzip();
    Ended {
        download: CancelledDownload {
            attempt_id: attempt.map(|attempt| attempt.attempt_id.clone()),
            holder_id,
        },
        is_any: holder_id.is_some() || attempt.is_some() || ends_manual,
        spares_holder: has_holder && holder_id.is_none(),
        holder_version,
    }
}
