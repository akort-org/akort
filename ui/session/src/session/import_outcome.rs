//! What proves the outcome of a command about an import, and what follows. Every path that sends or looks up one goes through here.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use akort_client::{ActivityFeed, AkortStore, ClientError, PagedList, Rpc, StoreSnapshot};
use gpui::{BackgroundExecutor, Context, FutureExt as _};
use parking_lot::Mutex;

use super::failures::inline_text;
use super::receipts::BACKGROUND_RPC_TIMEOUT;
use super::{DesktopSession, DeviceLogEntry, ReceiptOutcome, classify_receipt};
use crate::v1;

/// A commit copies at most 250 threads of 8 MB, which takes this long only below about 1 MB/s.
pub(super) const COMMAND_LIMIT: Duration = Duration::from_secs(30 * 60);

pub(super) const COMMIT_LABEL: &str = "commit import";

fn lost(reason: String) -> ClientError {
    ClientError::Transport(reason)
}

/// Whether the host's journal tells that it committed this manifest.
pub(super) fn is_commit_recorded(journal: &ActivityFeed, manifest_id: &str) -> bool {
    let committed = Some(v1::ActivityKind::ImportCommitted as i32);
    journal.rows.values().any(|row| {
        let subject = row.subject.as_ref();
        row.kind == committed && subject.is_some_and(|subject| subject.id == manifest_id)
    })
}

/// Tells once for each new journal; holding the last one keeps its address from being reused.
#[derive(Default)]
struct JournalWatch(Option<Arc<ActivityFeed>>);

impl JournalWatch {
    fn has_changed(&mut self, journal: &Arc<ActivityFeed>) -> bool {
        let is_known = self
            .0
            .as_ref()
            .is_some_and(|seen| Arc::ptr_eq(seen, journal));
        if !is_known {
            self.0 = Some(journal.clone());
        }
        !is_known
    }
}

/// What became of a commit that may have been sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitState {
    /// The manifest is staged and waits for its commit.
    Open,
    Committed,
    /// It was committed, and somebody has removed the import since.
    Removed,
    Never,
}

pub(super) fn status_of(manifest: &v1::ImportManifest) -> Option<v1::ImportStatus> {
    let raw = manifest.status?;
    v1::ImportStatus::try_from(raw).ok()
}

/// `is_proven` says that the commit is known to have happened, whatever the host lists now.
pub(super) fn commit_state(manifest: Option<&v1::ImportManifest>, is_proven: bool) -> CommitState {
    match manifest.and_then(status_of) {
        Some(v1::ImportStatus::Committed) => CommitState::Committed,
        Some(v1::ImportStatus::Removed) => CommitState::Removed,
        Some(v1::ImportStatus::Staged) => CommitState::Open,
        _ if is_proven => CommitState::Removed,
        _ => CommitState::Never,
    }
}

/// The manifests one listing showed; rows the store had before prove nothing.
pub(super) struct Manifests {
    rows: HashMap<String, v1::ImportManifest>,
    is_complete: bool,
}

impl Manifests {
    fn of(listed: PagedList<v1::ImportManifest>) -> Self {
        let rows = listed.rows.into_iter();
        let keyed = rows.filter_map(|row| Some((row.r#ref.as_ref()?.id.clone(), row)));
        Self {
            rows: keyed.collect(),
            is_complete: listed.complete,
        }
    }

    /// `None` only if the host has no such manifest; a list that ended early answers only for those it shows.
    pub(super) fn get(&self, id: &str) -> Result<Option<&v1::ImportManifest>, ClientError> {
        match self.rows.get(id) {
            None if !self.is_complete => Err(lost(
                "the list of imports ended early and does not show this one".to_owned(),
            )),
            found => Ok(found),
        }
    }
}

/// The host as imports use it: every call ends, and one that reaches its limit has lost its answer.
#[derive(Clone)]
pub(super) struct ImportHost {
    store: AkortStore,
    clock: BackgroundExecutor,
}

impl ImportHost {
    pub(super) fn new(store: AkortStore, clock: BackgroundExecutor) -> Self {
        Self { store, clock }
    }

    pub(super) fn snapshot(&self) -> Arc<StoreSnapshot> {
        self.store.snapshot()
    }

    async fn within<T>(
        &self,
        limit: Duration,
        call: impl Future<Output = Result<T, ClientError>>,
    ) -> Result<T, ClientError> {
        let ended = Box::pin(call).with_timeout(limit, &self.clock).await;
        ended.unwrap_or_else(|_| Err(lost(format!("the host did not answer within {limit:?}"))))
    }

    /// The command goes on in the store after its limit, which settles it there; nobody here waits for it any more.
    async fn command(
        &self,
        limit: Duration,
        rpc: Rpc<v1::Receipt>,
    ) -> Result<v1::Receipt, ClientError> {
        let sent = tokio::spawn(rpc);
        self.within(limit, async move {
            let stopped = |join| Err(lost(format!("the call stopped: {join}")));
            sent.await.unwrap_or_else(stopped)
        })
        .await
    }

    pub(super) async fn manifests(&self) -> Result<Manifests, ClientError> {
        let listed = self.within(BACKGROUND_RPC_TIMEOUT, self.store.refresh_imports());
        listed.await.map(Manifests::of)
    }

    pub(super) async fn import_items(
        &self,
        manifest_ref: v1::Ref,
    ) -> Result<PagedList<v1::ImportItem>, ClientError> {
        let rpc = self.store.import_items(manifest_ref);
        self.within(BACKGROUND_RPC_TIMEOUT, rpc).await
    }

    pub(super) async fn refresh_projects(&self) -> Result<PagedList<v1::Project>, ClientError> {
        let rpc = self.store.refresh_projects();
        self.within(BACKGROUND_RPC_TIMEOUT, rpc).await
    }

    pub(super) async fn preview_import(&self, source: v1::Ref) -> Result<v1::Receipt, ClientError> {
        self.command(COMMAND_LIMIT, self.store.preview_import(source))
            .await
    }

    pub(super) async fn stage_import(
        &self,
        manifest_ref: v1::Ref,
        policy: v1::DuplicatePolicy,
        item_ids: Vec<String>,
    ) -> Result<v1::Receipt, ClientError> {
        let rpc = self
            .store
            .stage_import_selected(manifest_ref, policy, item_ids);
        self.command(COMMAND_LIMIT, rpc).await
    }

    pub(super) async fn cancel_import(
        &self,
        manifest_ref: v1::Ref,
    ) -> Result<v1::Receipt, ClientError> {
        self.command(COMMAND_LIMIT, self.store.cancel_import(manifest_ref))
            .await
    }

    /// Cancels what a failed import leaves behind; nothing depends on it, so it does not hold up the queue for long.
    pub(super) async fn discard_leftover(
        &self,
        manifest_ref: v1::Ref,
    ) -> Result<v1::Receipt, ClientError> {
        self.command(
            BACKGROUND_RPC_TIMEOUT,
            self.store.cancel_import(manifest_ref),
        )
        .await
    }

    /// Commits a staged manifest. The receipt proves it, and so do the journal's row and the manifest itself, whichever comes first. The request is shown as pending when this returns.
    pub(super) fn commit_import(&self, staged: v1::Ref) -> Rpc<v1::Receipt> {
        let (host, rpc) = (self.clone(), self.store.commit_import(staged.clone()));
        Box::pin(async move {
            let (id, seen) = (staged.id.clone(), Mutex::new(JournalWatch::default()));
            let recorded = host.store.wait_for(move |snapshot| {
                let journal = &snapshot.activity;
                seen.lock().has_changed(journal) && is_commit_recorded(journal, &id)
            });
            let answer = tokio::select! {
                biased;
                answer = host.command(COMMAND_LIMIT, rpc) => answer,
                Ok(_) = recorded => {
                    tracing::info!(manifest_id = %staged.id, "the journal proves a commit without an answer");
                    return Ok(completed(&staged));
                }
            };
            if let Ok(receipt) = &answer
                && matches!(
                    classify_receipt(COMMIT_LABEL, receipt),
                    ReceiptOutcome::Completed
                )
            {
                return answer;
            }
            if is_commit_recorded(&host.snapshot().activity, &staged.id) {
                return Ok(completed(&staged));
            }
            match answer {
                Ok(receipt) if is_conflict(&receipt) => {
                    host.explain_conflict(staged, receipt).await
                }
                answer => answer,
            }
        })
    }

    /// An earlier attempt whose answer was lost can be what a commit conflicts with.
    async fn explain_conflict(
        &self,
        staged: v1::Ref,
        refusal: v1::Receipt,
    ) -> Result<v1::Receipt, ClientError> {
        let listed = self.manifests().await?;
        let found = listed.get(&staged.id)?;
        let revision = found.and_then(|m| m.r#ref.as_ref()).map(|r| r.revision);
        // The commit is the one step after the stage, so any other revision is not of this selection.
        let is_next = revision == Some(staged.revision.saturating_add(1));
        match commit_state(found, false) {
            CommitState::Committed if is_next => Ok(completed(&staged)),
            _ => Ok(refusal),
        }
    }
}

fn is_conflict(receipt: &v1::Receipt) -> bool {
    let code = receipt.issue.as_ref().and_then(|issue| issue.code);
    code == Some(v1::IssueCode::RevisionConflict as i32)
}

/// The receipt of a commit that something else has proven.
fn completed(staged: &v1::Ref) -> v1::Receipt {
    let revision = staged.revision.saturating_add(1);
    v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision,
        result: Some(v1::Ref {
            kind: "imports".to_owned(),
            revision,
            ..staged.clone()
        }),
        ..Default::default()
    }
}

/// A single commit from the wizard that ended here without proof of success.
struct OpenCommit {
    manifest_ref: v1::Ref,
    inline_error: Option<String>,
}

/// What this device still wants to learn from the journal about commits.
#[derive(Default)]
pub(super) struct CommitProofs {
    journal: JournalWatch,
    open: Vec<OpenCommit>,
}

/// The manifest of a single commit that failed; a history import has Retry and stays until its source succeeds.
fn failed_commit(entry: &DeviceLogEntry) -> Option<&str> {
    let is_history = entry.action.is_some();
    entry.manifest_id.as_deref().filter(|_| !is_history)
}

impl DesktopSession {
    pub(super) fn import_host(&self, cx: &Context<Self>) -> ImportHost {
        ImportHost::new(self.store.clone(), cx.background_executor().clone())
    }

    /// Runs with every applied snapshot; does nothing while the journal is the same.
    pub(super) fn follow_import_journal(&mut self, cx: &mut Context<Self>) {
        if self
            .commit_proofs
            .journal
            .has_changed(&self.snapshot.activity)
        {
            self.settle_recorded_commits(cx);
            self.finish_open_imports(cx);
        }
    }

    /// Keeps a wizard commit without proof of success in mind; `told` is the inline error that says so.
    pub(super) fn note_open_commit(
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
    pub(super) fn finish_commit(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let id = manifest_ref.id.as_str();
        let open = &mut self.commit_proofs.open;
        let known = open.iter().position(|known| known.manifest_ref.id == id);
        let told = known.and_then(|at| open.remove(at).inline_error);
        self.retract_failures(|entry| failed_commit(entry) == Some(id), told, cx);
        self.read_back_import(COMMIT_LABEL, Some(manifest_ref), cx);
    }

    /// Removes log entries with their toasts, and the inline error if it is one of theirs or `told`.
    pub(super) fn retract_failures(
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
            self.last_error = None;
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_is_looked_through_once() {
        let mut watch = JournalWatch::default();
        let first = Arc::new(ActivityFeed::default());
        assert!(watch.has_changed(&first));
        assert!(!watch.has_changed(&first.clone()));
        assert!(watch.has_changed(&Arc::new(ActivityFeed::default())));
    }

    #[test]
    fn a_proven_commit_that_is_no_longer_listed_was_removed() {
        let manifest = |status: v1::ImportStatus| v1::ImportManifest {
            status: Some(status as i32),
            ..Default::default()
        };
        let removed = manifest(v1::ImportStatus::Removed);
        let staged = manifest(v1::ImportStatus::Staged);
        for (found, is_proven, expected) in [
            (Some(&removed), false, CommitState::Removed),
            (None, true, CommitState::Removed),
            (None, false, CommitState::Never),
            (Some(&staged), false, CommitState::Open),
        ] {
            assert_eq!(commit_state(found, is_proven), expected);
        }
    }
}
