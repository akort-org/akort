//! What this device keeps in mind about commits, and what follows once one is proven.

use std::borrow::Cow;
use std::collections::HashSet;

use gpui::Context;

use super::{
    COMMIT_LABEL, ImportHost, JournalWatch, SentCommits, is_commit_recorded, recorded_commits,
    status_of,
};
use crate::session::failures::inline_text;
use crate::session::{DesktopSession, DeviceLogEntry};
use crate::v1;

/// A single commit from the wizard that ended here without proof of success.
struct OpenCommit {
    manifest_ref: v1::Ref,
    inline_error: Option<String>,
}

/// What this device still wants to learn from the journal about commits.
#[derive(Default)]
pub(in crate::session) struct CommitProofs {
    journal: JournalWatch,
    open: Vec<OpenCommit>,
    pub(in crate::session) sent: SentCommits,
    /// Manifests known to be committed, whatever the last list still shows.
    committed: HashSet<String>,
    /// The load of the journal `committed` belongs to; a restored host starts over.
    load: u64,
}

/// The manifest of a single commit that failed; a history import has Retry and stays until its source succeeds.
fn failed_commit(entry: &DeviceLogEntry) -> Option<&str> {
    let is_history = entry.action.is_some();
    entry.manifest_id.as_deref().filter(|_| !is_history)
}

impl DesktopSession {
    pub(in crate::session) fn import_host(&self, cx: &Context<Self>) -> ImportHost {
        let clock = cx.background_executor().clone();
        ImportHost::new(self.store.clone(), clock, self.commit_proofs.sent.clone())
    }

    /// Runs with every applied snapshot; does nothing while the journal is the same.
    pub(in crate::session) fn follow_import_journal(&mut self, cx: &mut Context<Self>) {
        if self
            .commit_proofs
            .journal
            .has_changed(&self.snapshot.activity)
        {
            self.note_recorded_commits();
            self.settle_recorded_commits(cx);
            self.finish_open_imports(cx);
        }
    }

    fn note_recorded_commits(&mut self) {
        let journal = &self.snapshot.activity;
        let proofs = &mut self.commit_proofs;
        if proofs.load != journal.loads {
            proofs.load = journal.loads;
            proofs.committed.clear();
        }
        proofs
            .committed
            .extend(recorded_commits(journal).map(str::to_owned));
    }

    /// A manifest as far as its state is proven; the last list can have left out its commit.
    pub fn proven_manifest<'a>(
        &self,
        manifest: &'a v1::ImportManifest,
    ) -> Cow<'a, v1::ImportManifest> {
        let id = manifest.r#ref.as_ref().map_or("", |r| r.id.as_str());
        let is_outdated = status_of(manifest) == Some(v1::ImportStatus::Staged)
            && self.commit_proofs.committed.contains(id);
        if !is_outdated {
            return Cow::Borrowed(manifest);
        }
        Cow::Owned(v1::ImportManifest {
            status: Some(v1::ImportStatus::Committed as i32),
            ..manifest.clone()
        })
    }

    /// Keeps a wizard commit without proof of success in mind; `told` is the inline error that says so.
    pub(in crate::session) fn note_open_commit(
        &mut self,
        manifest_ref: v1::Ref,
        told: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let open = &mut self.commit_proofs.open;
        open.retain(|known| known.manifest_ref.id != manifest_ref.id);
        open.push(OpenCommit {
            manifest_ref,
            inline_error: told,
        });
        // The row can be there before the failure.
        self.settle_recorded_commits(cx);
    }

    fn settle_recorded_commits(&mut self, cx: &mut Context<Self>) {
        let journal = &self.snapshot.activity;
        let failed = self.commit_proofs.open.iter().map(|f| &f.manifest_ref);
        let proven: Vec<v1::Ref> = failed
            .filter(|manifest| is_commit_recorded(journal, &manifest.id))
            .cloned()
            .collect();
        for manifest_ref in proven {
            self.finish_commit(manifest_ref, cx);
        }
    }

    /// What follows a completed wizard commit, whatever proved it.
    pub(in crate::session) fn finish_commit(
        &mut self,
        manifest_ref: v1::Ref,
        cx: &mut Context<Self>,
    ) {
        let id = manifest_ref.id.as_str();
        self.commit_proofs.committed.insert(id.to_owned());
        let open = &mut self.commit_proofs.open;
        let known = open.iter().position(|known| known.manifest_ref.id == id);
        let told = known.and_then(|at| open.remove(at).inline_error);
        self.retract_failures(|entry| failed_commit(entry) == Some(id), told, cx);
        self.read_back_import(COMMIT_LABEL, Some(manifest_ref), cx);
    }

    /// Removes log entries with their toasts, and the inline error if it is one of theirs or `told`.
    pub(in crate::session) fn retract_failures(
        &mut self,
        is_settled: impl Fn(&DeviceLogEntry) -> bool,
        told: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let text = |entry: &DeviceLogEntry| inline_text(&entry.title, entry.detail.as_deref());
        let shown = self.last_error.clone();
        let settled = self.center.log.iter().filter(|entry| is_settled(entry));
        let is_own =
            shown.is_some() && (told == shown || settled.map(text).any(|t| Some(t) == shown));
        self.remove_log_entries(&is_settled, cx);
        let mut open = self.commit_proofs.open.iter();
        // Another failure can have the same words.
        let is_shared = open.any(|failed| failed.inline_error == shown)
            || self
                .center
                .log
                .iter()
                .any(|entry| Some(text(entry)) == shown);
        if is_own && !is_shared {
            self.clear_last_error();
            cx.notify();
        }
    }
}
