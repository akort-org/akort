//! What proves the outcome of a command about an import, and what follows. Every path that sends or looks up one goes through here.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use akort_client::{ActivityFeed, AkortStore, ClientError, PagedList, Rpc, StoreSnapshot};
use gpui::{BackgroundExecutor, FutureExt as _};
use parking_lot::Mutex;

use super::receipts::BACKGROUND_RPC_TIMEOUT;
use crate::v1;

mod proofs;
mod sent;

pub(super) use proofs::CommitProofs;
use sent::CalledOff;
pub(super) use sent::{Earlier, Origin, SentCommits};

/// A commit copies at most 250 threads of 8 MB, which takes this long only below about 1 MB/s.
pub(super) const COMMAND_LIMIT: Duration = Duration::from_secs(30 * 60);

pub(super) const COMMIT_LABEL: &str = "commit import";

fn lost(reason: String) -> ClientError {
    ClientError::Transport(reason)
}

/// Whether the host's journal tells that it committed this manifest.
pub(super) fn is_commit_recorded(journal: &ActivityFeed, manifest_id: &str) -> bool {
    recorded_commits(journal).any(|id| id == manifest_id)
}

fn recorded_commits(journal: &ActivityFeed) -> impl Iterator<Item = &str> {
    let committed = Some(v1::ActivityKind::ImportCommitted as i32);
    let rows = journal
        .rows
        .values()
        .filter(move |row| row.kind == committed);
    rows.filter_map(|row| Some(row.subject.as_ref()?.id.as_str()))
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
        // The list can leave it out; what is there is then for a read of its items to say.
        _ if is_proven => CommitState::Committed,
        _ => CommitState::Never,
    }
}

/// How a command ended, as far as anybody can tell.
#[derive(Debug, Clone)]
pub(super) enum Outcome {
    /// The host's own receipt, whatever it says.
    Answered(Box<v1::Receipt>),
    /// No receipt says so, but the journal or the manifest itself shows that it is done.
    Proven,
}

impl Outcome {
    pub(super) fn is_done(&self) -> bool {
        match self {
            Self::Answered(receipt) => receipt.phase == Some(v1::ReceiptPhase::Completed as i32),
            Self::Proven => true,
        }
    }

    fn is_accepted(&self) -> bool {
        matches!(self, Self::Answered(receipt) if receipt.phase == Some(v1::ReceiptPhase::Accepted as i32))
    }
}

#[derive(Debug)]
pub(super) enum CommandError {
    Call(ClientError),
    /// Nothing was sent, because of an earlier commit from the same source.
    Earlier(Earlier),
    /// There was no answer, and the manifest is cancelled since, so that nothing can come of it any more.
    CalledOff,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Call(error) => error.fmt(f),
            Self::Earlier(earlier) => earlier.fmt(f),
            Self::CalledOff => {
                f.write_str("the host did not answer, so the import was called off; try again")
            }
        }
    }
}

pub(super) type CommandEnd = Result<Outcome, CommandError>;
pub(super) type Command = Pin<Box<dyn Future<Output = CommandEnd> + Send>>;

/// True when the outcome of a command is still unknown.
pub(super) fn is_open(end: &CommandEnd) -> bool {
    match end {
        Ok(settled) => settled.is_accepted(),
        Err(CommandError::Call(error)) => error.is_transport(),
        Err(CommandError::Earlier(earlier)) => *earlier == Earlier::Open,
        Err(CommandError::CalledOff) => false,
    }
}

/// What a command wants its manifest to become.
#[derive(Clone, Copy)]
enum Goal {
    Commit,
    Cancel,
}

impl Goal {
    fn is_reached(self, sent: &v1::Ref, found: Option<&v1::ImportManifest>) -> bool {
        let state = commit_state(found, false);
        let revision = found.and_then(|m| m.r#ref.as_ref()).map(|r| r.revision);
        match self {
            // The commit is the one step after the stage, so any other revision is not of this selection.
            Self::Commit => {
                state == CommitState::Committed && revision == Some(sent.revision.saturating_add(1))
            }
            Self::Cancel => match found.map(status_of) {
                None => true,
                Some(status) => matches!(
                    status,
                    Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed)
                ),
            },
        }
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
    sent: SentCommits,
}

impl ImportHost {
    pub(super) fn new(store: AkortStore, clock: BackgroundExecutor, sent: SentCommits) -> Self {
        Self { store, clock, sent }
    }

    pub(super) fn sent(&self) -> &SentCommits {
        &self.sent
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

    pub(super) fn cancel_import(&self, manifest_ref: v1::Ref) -> Command {
        self.cancel_within(COMMAND_LIMIT, manifest_ref)
    }

    /// Cancels what a failed import leaves behind; it does not hold up the queue for long.
    pub(super) fn discard(&self, manifest_ref: v1::Ref) -> Command {
        self.cancel_within(BACKGROUND_RPC_TIMEOUT, manifest_ref)
    }

    fn cancel_within(&self, limit: Duration, manifest_ref: v1::Ref) -> Command {
        let (host, rpc) = (self.clone(), self.store.cancel_import(manifest_ref.clone()));
        Box::pin(async move {
            let answer = host.command(limit, rpc).await;
            let end = host.judge(Goal::Cancel, &manifest_ref, answer).await;
            if end.as_ref().is_ok_and(Outcome::is_done) {
                host.sent.note_cancelled(&manifest_ref.id);
            }
            end
        })
    }

    /// The source a listed manifest was read from.
    pub(super) fn source_of(&self, manifest_id: &str) -> Option<v1::Ref> {
        let snapshot = self.snapshot();
        let manifest = snapshot.import_manifests.get(manifest_id)?;
        manifest.source_ref.clone()
    }

    /// Records for good that a manifest is committed.
    pub(super) fn note_made(&self, id: &str) {
        self.sent.note_made(id, &self.snapshot());
    }

    /// Commits a staged manifest, once every earlier commit from its source has an outcome. The receipt proves it, and so do the journal's row and the manifest itself, whichever comes first; a replacement that is not proven is called off at once. The request is shown as pending when this returns.
    pub(super) fn commit_import(&self, staged: v1::Ref, origin: Origin) -> Command {
        let (host, rpc) = (self.clone(), self.store.commit_import(staged.clone()));
        Box::pin(async move {
            let is_replacement = origin.replaces.is_some();
            let end = host.commit_in_turn(&staged, origin, rpc).await;
            if !is_replacement || end.as_ref().is_ok_and(Outcome::is_done) {
                return end;
            }
            match host.call_off(staged).await {
                CalledOff::Committed => Ok(Outcome::Proven),
                CalledOff::Gone
                    if is_open(&end) && !matches!(end, Err(CommandError::Earlier(_))) =>
                {
                    Err(CommandError::CalledOff)
                }
                CalledOff::Gone | CalledOff::Unknown => end,
            }
        })
    }

    async fn commit_in_turn(
        &self,
        staged: &v1::Ref,
        origin: Origin,
        rpc: Rpc<v1::Receipt>,
    ) -> CommandEnd {
        let source = origin.source.clone();
        let turn = self.sent.begin(staged, origin);
        let turn = turn.map_err(CommandError::Earlier)?;
        if let Err(earlier) = self.end_earlier(source.as_ref(), &staged.id).await {
            turn.withdraw();
            return Err(CommandError::Earlier(earlier));
        }
        let end = self.send_commit(staged, rpc).await;
        if end.as_ref().is_ok_and(Outcome::is_done) {
            self.note_made(&staged.id);
        } else if is_open(&end) {
            turn.lose();
        } else {
            turn.withdraw();
        }
        end
    }

    async fn send_commit(&self, staged: &v1::Ref, rpc: Rpc<v1::Receipt>) -> CommandEnd {
        let (id, seen) = (staged.id.clone(), Mutex::new(JournalWatch::default()));
        let recorded = self.store.wait_for(move |snapshot| {
            let journal = &snapshot.activity;
            seen.lock().has_changed(journal) && is_commit_recorded(journal, &id)
        });
        let answer = tokio::select! {
            biased;
            answer = self.command(COMMAND_LIMIT, rpc) => answer,
            Ok(_) = recorded => {
                tracing::info!(manifest_id = %staged.id, "the journal proves a commit without an answer");
                return Ok(Outcome::Proven);
            }
        };
        let end = self.judge(Goal::Commit, staged, answer).await;
        let is_done = end.as_ref().is_ok_and(Outcome::is_done);
        if !is_done && is_commit_recorded(&self.snapshot().activity, &staged.id) {
            return Ok(Outcome::Proven);
        }
        end
    }

    /// A conflict only says that the manifest has moved: an earlier attempt without an answer can have done just what this one asks for.
    async fn judge(
        &self,
        goal: Goal,
        sent: &v1::Ref,
        answer: Result<v1::Receipt, ClientError>,
    ) -> CommandEnd {
        let receipt = answer.map_err(CommandError::Call)?;
        if !is_conflict(&receipt) {
            return Ok(Outcome::Answered(Box::new(receipt)));
        }
        let listed = self.manifests().await.map_err(CommandError::Call)?;
        let found = listed.get(&sent.id).map_err(CommandError::Call)?;
        Ok(match goal.is_reached(sent, found) {
            true => Outcome::Proven,
            false => Outcome::Answered(Box::new(receipt)),
        })
    }
}

fn is_conflict(receipt: &v1::Receipt) -> bool {
    let code = receipt.issue.as_ref().and_then(|issue| issue.code);
    code == Some(v1::IssueCode::RevisionConflict as i32)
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
    fn a_proven_commit_needs_no_list() {
        let manifest = |status: v1::ImportStatus| v1::ImportManifest {
            status: Some(status as i32),
            ..Default::default()
        };
        let removed = manifest(v1::ImportStatus::Removed);
        let staged = manifest(v1::ImportStatus::Staged);
        for (found, is_proven, expected) in [
            (Some(&removed), false, CommitState::Removed),
            (Some(&removed), true, CommitState::Removed),
            (None, true, CommitState::Committed),
            (None, false, CommitState::Never),
            (Some(&staged), false, CommitState::Open),
        ] {
            assert_eq!(commit_state(found, is_proven), expected);
        }
    }
}
