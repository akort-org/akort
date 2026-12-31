//! History imports that run in the background after setup opened the workspaces, one source at a time.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{Context, SharedString};

use super::history_reconcile::{everything_previewed, refresh_imported, run_history_op};
use super::import_ops::ImportProgress;
use super::import_outcome::SentCommits;
use super::{DesktopSession, DeviceLogEntry, Failure, WorkspaceImportOp};
use crate::command_center::{Action, ImportKey};
use crate::v1;

const PROJECTS_UNREAD: &str = "Couldn't refresh the project list";
const PREVIEW_OPEN: &str =
    "an earlier preview of this source has no answer yet; refresh the workspaces, then try again";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryImportPhase {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

/// One manifest whose history is imported, was imported or could not be.
#[derive(Debug, Clone)]
pub struct HistoryImportSource {
    /// The manifest's id.
    pub id: String,
    pub label: String,
    pub phase: HistoryImportPhase,
    pub error: Option<String>,
    /// Items imported so far; `None` while the host does not report it, never an estimate.
    pub done: Option<u64>,
    /// Items to import; `None` like `done`.
    pub total: Option<u64>,
    /// The manifest the host committed for this import, also if a later step failed; a restage commits a new one.
    pub committed_manifest: Option<String>,
    /// The manifest whose commit was sent, which the host's journal names; set even if the answer was lost.
    pub sent_manifest: Option<String>,
    title: SharedString,
    /// Tells it from another import of the same manifest, with another selection.
    instance: u64,
    op: WorkspaceImportOp,
    progress: ImportProgress,
    /// The load of the journal that last made it go on by itself.
    resumed_at_load: Option<u64>,
    /// The import this one took the place of while a commit of that was under way; it goes on if the commit was made.
    superseded: Option<Box<HistoryImportSource>>,
}

fn next_instance() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

/// What a running op is called.
fn running_title(op: &WorkspaceImportOp) -> SharedString {
    let label = op.label();
    if op.is_cleanup() {
        format!("Discarding unselected {label} history").into()
    } else {
        format!("Importing {label}").into()
    }
}

impl HistoryImportSource {
    fn new(id: String, op: WorkspaceImportOp) -> Self {
        Self {
            id,
            label: op.label().to_owned(),
            phase: HistoryImportPhase::Queued,
            error: None,
            done: None,
            total: None,
            committed_manifest: None,
            sent_manifest: None,
            title: running_title(&op),
            instance: next_instance(),
            op,
            progress: ImportProgress::default(),
            resumed_at_load: None,
            superseded: None,
        }
    }

    /// What it does while it runs, for example "Importing Codex".
    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    pub fn key(&self) -> ImportKey {
        ImportKey {
            manifest_id: self.id.clone(),
            instance: self.instance,
        }
    }

    /// Whether a button made for `key` still means this import, and may run it again.
    pub fn can_retry_as(&self, key: &ImportKey) -> bool {
        self.id == key.manifest_id && self.instance == key.instance && self.can_retry()
    }

    fn set_op(&mut self, op: WorkspaceImportOp) {
        self.title = running_title(&op);
        self.op = op;
    }

    fn set_progress(&mut self, progress: ImportProgress) {
        self.committed_manifest = progress.committed.clone();
        self.sent_manifest = progress.sent.clone();
        self.progress = progress;
    }

    /// What a new selection has to remember of this import, whose commit may have been made.
    fn superseded(&self) -> Option<Box<Self>> {
        let is_under_way = self.sent_manifest.is_some()
            && (self.progress.unanswered || self.committed_manifest == self.sent_manifest);
        match is_under_way && !self.progress.is_over {
            true => Some(Box::new(self.clone())),
            false => self.superseded.clone(),
        }
    }

    /// Its commit was sent, and the last call after that has no final answer.
    fn is_unfinished(&self) -> bool {
        self.phase == HistoryImportPhase::Failed
            && self.sent_manifest.is_some()
            && self.progress.unanswered
    }

    /// Whether the host is known to have made the commit that was sent.
    fn is_commit_proven(&self, sent: &SentCommits) -> bool {
        let id = self.sent_manifest.as_ref();
        id.is_some_and(|id| sent.is_made(id))
    }

    /// Not when its manifest is gone for good, because a retry could only say so again.
    pub fn can_retry(&self) -> bool {
        let has_stopped = matches!(
            self.phase,
            HistoryImportPhase::Failed | HistoryImportPhase::Cancelled
        );
        has_stopped && !self.progress.is_over
    }

    /// Only while it waits: a running commit cannot be aborted.
    pub fn can_cancel(&self) -> bool {
        self.phase == HistoryImportPhase::Queued
    }

    fn is_active(&self) -> bool {
        matches!(
            self.phase,
            HistoryImportPhase::Queued | HistoryImportPhase::Running
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryImportSummary {
    pub total: usize,
    pub queued: usize,
    pub running: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub cancelled: usize,
}

/// The sources of the latest history run, in the order they were added.
#[derive(Debug, Clone, Default)]
pub struct HistoryImportState {
    /// Replaced with every change, so that caches can compare the pointer.
    sources: Arc<Vec<HistoryImportSource>>,
}

impl HistoryImportState {
    /// True for a copy taken since the last change.
    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.sources, &other.sources)
    }

    pub fn source(&self, id: &str) -> Option<&HistoryImportSource> {
        self.sources.iter().find(|source| source.id == id)
    }

    pub fn sources(&self) -> &[HistoryImportSource] {
        &self.sources
    }

    pub fn summary(&self) -> HistoryImportSummary {
        let mut summary = HistoryImportSummary {
            total: self.sources.len(),
            ..Default::default()
        };
        for source in self.sources.iter() {
            match source.phase {
                HistoryImportPhase::Queued => summary.queued += 1,
                HistoryImportPhase::Running => summary.running += 1,
                HistoryImportPhase::Succeeded => summary.succeeded += 1,
                HistoryImportPhase::Failed => summary.failed += 1,
                HistoryImportPhase::Cancelled => summary.cancelled += 1,
            }
        }
        summary
    }

    /// True while any source is queued or running.
    pub fn is_active(&self) -> bool {
        self.sources.iter().any(HistoryImportSource::is_active)
    }

    /// The source that runs right now.
    pub fn current(&self) -> Option<&HistoryImportSource> {
        self.sources
            .iter()
            .find(|source| source.phase == HistoryImportPhase::Running)
    }

    pub fn failures(&self) -> impl Iterator<Item = &HistoryImportSource> {
        self.sources
            .iter()
            .filter(|source| source.phase == HistoryImportPhase::Failed)
    }

    fn source_mut(&mut self, id: &str) -> Option<&mut HistoryImportSource> {
        let at = self.sources.iter().position(|source| source.id == id)?;
        Arc::make_mut(&mut self.sources).get_mut(at)
    }

    fn active_source(&self, id: &str) -> Option<&HistoryImportSource> {
        let mut sources = self.sources.iter();
        sources.find(|source| source.id == id && source.is_active())
    }

    /// Adds `source` in place of an earlier one for the same manifest.
    fn put(&mut self, source: HistoryImportSource) {
        let sources = Arc::make_mut(&mut self.sources);
        sources.retain(|known| known.id != source.id);
        sources.push(source);
    }

    /// Lists an import that no runner knows of, for captures and tests.
    pub(crate) fn put_staged(
        &mut self,
        id: &str,
        label: &str,
        phase: HistoryImportPhase,
    ) -> &mut HistoryImportSource {
        let op = WorkspaceImportOp::CommitStaged {
            label: label.to_owned(),
            manifest_ref: v1::Ref {
                kind: "imports".to_owned(),
                id: id.to_owned(),
                ..Default::default()
            },
        };
        let mut source = HistoryImportSource::new(id.to_owned(), op);
        source.phase = phase;
        self.put(source);
        Arc::make_mut(&mut self.sources)
            .last_mut()
            .expect("it was just added")
    }

    pub(super) fn remove(&mut self, id: &str) {
        if self.source(id).is_some() {
            Arc::make_mut(&mut self.sources).retain(|source| source.id != id);
        }
    }
}

/// `open` creates the projects before setup goes on; `history` follows in the background.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceImportPlan {
    pub open: Vec<WorkspaceImportOp>,
    pub history: Vec<WorkspaceImportOp>,
}

impl WorkspaceImportOp {
    pub(super) fn label(&self) -> &str {
        match self {
            Self::StageAndCommit { label, .. }
            | Self::CommitStaged { label, .. }
            | Self::RestageAndCommit { label, .. }
            | Self::ImportLocalRepo { label, .. }
            | Self::CancelUnselectedManifest { label, .. } => label,
        }
    }

    /// The manifest it works on; a local folder has none yet.
    pub(super) fn manifest_ref(&self) -> Option<&v1::Ref> {
        match self {
            Self::StageAndCommit { manifest_ref, .. }
            | Self::CommitStaged { manifest_ref, .. }
            | Self::RestageAndCommit { manifest_ref, .. }
            | Self::CancelUnselectedManifest { manifest_ref, .. } => Some(manifest_ref),
            Self::ImportLocalRepo { .. } => None,
        }
    }

    pub(super) fn is_cleanup(&self) -> bool {
        matches!(self, Self::CancelUnselectedManifest { .. })
    }

    pub(super) fn with_manifest_ref(mut self, current: v1::Ref) -> Self {
        match &mut self {
            Self::StageAndCommit { manifest_ref, .. }
            | Self::CommitStaged { manifest_ref, .. }
            | Self::RestageAndCommit { manifest_ref, .. }
            | Self::CancelUnselectedManifest { manifest_ref, .. } => *manifest_ref = current,
            Self::ImportLocalRepo { .. } => {}
        }
        self
    }
}

/// The one task that works through the history, and the cancels it does last.
#[derive(Default)]
pub(super) struct HistoryRunner {
    seq: u64,
    /// The live task; one with another number is outdated and must stop.
    live: Option<u64>,
    cleanups: VecDeque<(String, WorkspaceImportOp)>,
    /// The manifest being cancelled right now.
    cleaning: Option<String>,
    /// A source was imported in this run, so its end is worth a toast.
    has_imported: bool,
}

impl HistoryRunner {
    fn has_cleanup(&self, id: &str) -> bool {
        self.cleaning.as_deref() == Some(id) || self.cleanups.iter().any(|(known, _)| known == id)
    }

    fn drop_cleanup(&mut self, id: &str) {
        self.cleanups.retain(|(known, _)| known != id);
    }
}

enum HistoryImportEnd {
    Succeeded,
    Failed(String),
    Cancelled,
}

/// One op the runner took off the queue.
#[derive(Clone)]
struct HistoryWork {
    id: String,
    op: WorkspaceImportOp,
    progress: ImportProgress,
    instance: u64,
    /// Not a listed source: a cancel that only shows up when it fails.
    is_cleanup: bool,
}

struct AcceptedOp {
    id: String,
    op: WorkspaceImportOp,
    /// Set if an import of the manifest was queued or running: whether it asked for the same.
    met_same: Option<bool>,
    everything: Option<BTreeSet<String>>,
}

/// The history ops of a plan and what they met; nothing changes before its workspaces are open.
pub(super) struct AcceptedHistory {
    ops: Vec<AcceptedOp>,
    /// The last run, when it was over at acceptance: unless another one ran since, its list makes way.
    ended_run: Option<u64>,
}

/// Which items an op asks for, by source path, as far as the snapshot tells.
fn wanted_paths(op: &WorkspaceImportOp, items: &[&v1::ImportItem]) -> Option<BTreeSet<String>> {
    let skipped = Some(v1::ImportItemDisposition::Skipped as i32);
    let path = |item: &&v1::ImportItem| item.source_path.clone();
    let paths = match op {
        WorkspaceImportOp::StageAndCommit {
            selected_item_ids: ids,
            ..
        } if ids.is_empty() => {
            let all = items.iter().filter(|item| item.disposition != skipped);
            all.map(path).collect()
        }
        WorkspaceImportOp::StageAndCommit {
            selected_item_ids: ids,
            ..
        } => {
            let id = |item: &v1::ImportItem| item.r#ref.as_ref().map(|r| r.id.clone());
            let by_id: BTreeMap<_, _> = items
                .iter()
                .filter_map(|item| Some((id(item)?, path(item))))
                .collect();
            return ids.iter().map(|id| by_id.get(id).cloned()).collect();
        }
        WorkspaceImportOp::CommitStaged { .. } => {
            let staged = items.iter().filter(|item| item.selected == Some(true));
            staged.map(path).collect()
        }
        WorkspaceImportOp::RestageAndCommit {
            selected_source_paths,
            ..
        } => selected_source_paths.iter().cloned().collect(),
        WorkspaceImportOp::ImportLocalRepo { .. }
        | WorkspaceImportOp::CancelUnselectedManifest { .. } => return None,
    };
    Some(paths)
}

/// True when two imports of one manifest ask for the same items under the same policy.
fn asks_same(a: &WorkspaceImportOp, b: &WorkspaceImportOp, items: &[&v1::ImportItem]) -> bool {
    use WorkspaceImportOp::{RestageAndCommit, StageAndCommit};
    let policy = |op: &WorkspaceImportOp| match op {
        StageAndCommit { policy, .. } | RestageAndCommit { policy, .. } => Some(*policy),
        _ => None,
    };
    if policy(a).zip(policy(b)).is_some_and(|(a, b)| a != b) {
        return false;
    }
    if let (
        StageAndCommit {
            selected_item_ids: a,
            ..
        },
        StageAndCommit {
            selected_item_ids: b,
            ..
        },
    ) = (a, b)
    {
        return BTreeSet::from_iter(a) == BTreeSet::from_iter(b);
    }
    let (a, b) = (wanted_paths(a, items), wanted_paths(b, items));
    a.is_some() && a == b
}

impl DesktopSession {
    /// True while workspaces are being opened or history is still being imported.
    pub fn is_workspace_import_busy(&self) -> bool {
        self.onboarding_workspaces_batch.phase == super::OnboardingBatchPhase::Running
            || self.history_import.is_active()
    }

    /// Remembers what a plan's history meets now, because a plan that cannot open must leave all of it alone.
    pub(super) fn accept_history(&self, ops: Vec<WorkspaceImportOp>) -> AcceptedHistory {
        let is_idle = self.history_runner.live.is_none();
        let accept = |op: WorkspaceImportOp| {
            let Some(id) = op.manifest_ref().map(|r| r.id.clone()) else {
                tracing::error!(label = op.label(), "a history import names no manifest");
                return None;
            };
            let active = self.history_import.active_source(&id);
            Some(AcceptedOp {
                met_same: active.map(|met| asks_same(&met.op, &op, &self.import_items(&id))),
                everything: everything_previewed(&op, &self.snapshot),
                id,
                op,
            })
        };
        AcceptedHistory {
            ops: ops.into_iter().filter_map(accept).collect(),
            ended_run: is_idle.then_some(self.history_runner.seq),
        }
    }

    /// Returns the op if it still has to be queued after what the import it met has done since.
    fn settle_with_known(
        &mut self,
        accepted: AcceptedOp,
        cx: &mut Context<Self>,
    ) -> Option<AcceptedOp> {
        use HistoryImportPhase::{Cancelled, Failed, Queued, Running, Succeeded};
        let id = accepted.id.as_str();
        let mut sources = self.history_import.sources.iter();
        let Some(known) = sources.find(|known| known.id == id) else {
            return Some(accepted);
        };
        let phase = known.phase;
        // A retry can have started it while the workspaces opened.
        let met_same = accepted.met_same.or_else(|| {
            let is_active = known.is_active();
            is_active.then(|| {
                let items = self.snapshot.import_items_for_manifest(id);
                asks_same(&known.op, &accepted.op, &items)
            })
        });
        let Some(is_same) = met_same else {
            return Some(accepted);
        };
        match phase {
            Queued if accepted.op.is_cleanup() => {
                self.cancel_history_import(id, cx);
                return Some(accepted);
            }
            Queued => {
                tracing::info!(manifest_id = %id, is_same, "a queued history import takes over the newer request");
                if let Some(source) = self.history_import.source_mut(id) {
                    source.set_op(accepted.op);
                    if !is_same {
                        source.superseded = source.superseded();
                        source.instance = next_instance();
                        source.set_progress(ImportProgress {
                            everything: accepted.everything,
                            ..Default::default()
                        });
                    }
                }
            }
            Failed if !is_same && !accepted.op.is_cleanup() => return Some(accepted),
            Running | Succeeded if !is_same && !accepted.op.is_cleanup() => {
                let label = accepted.op.label();
                tracing::warn!(manifest_id = %id, %label, ?phase, "a changed selection came too late for a history import");
                let title = format!("Changed {label} selection not applied");
                let detail = "Its history was already being imported with the earlier selection. Preview the source again afterwards to change it.";
                self.push_info_toast(title, Some(detail.into()), cx);
            }
            Running | Succeeded | Failed | Cancelled => {
                let is_discard = accepted.op.is_cleanup();
                tracing::info!(manifest_id = %id, ?phase, is_discard, "left a history import as it is");
            }
        }
        None
    }

    /// Adds the accepted ops to the running history, or starts a new run with them.
    pub(super) fn queue_history_imports(
        &mut self,
        accepted: AcceptedHistory,
        cx: &mut Context<Self>,
    ) {
        let AcceptedHistory { ops, ended_run } = accepted;
        let runner = &self.history_runner;
        let mut earlier = HistoryImportState::default();
        if runner.live.is_none() && ended_run == Some(runner.seq) {
            earlier = std::mem::take(&mut self.history_import);
        }
        let named: BTreeSet<String> = ops.iter().map(|op| op.id.clone()).collect();
        for accepted in ops {
            // Its original is imported in this plan too, and that import settles it.
            let original = self.commit_proofs.sent.original_of(&accepted.id);
            if !accepted.op.is_cleanup() && original.is_some_and(|id| named.contains(&id)) {
                tracing::info!(manifest_id = %accepted.id, "left a replacement to the import of its original");
                continue;
            }
            let Some(accepted) = self.settle_with_known(accepted, cx) else {
                continue;
            };
            let AcceptedOp {
                id, op, everything, ..
            } = accepted;
            if !op.is_cleanup() {
                self.history_runner.drop_cleanup(&id);
                let mut source = HistoryImportSource::new(id, op);
                source.progress.everything = everything;
                let mut ended = self
                    .history_import
                    .sources
                    .iter()
                    .chain(earlier.sources.iter());
                // Asking again for the same goes on from where that import stopped, like a retry.
                if let Some(known) = ended.find(|known| known.id == source.id) {
                    source.superseded = known.superseded();
                    if !known.progress.is_over
                        && asks_same(&known.op, &source.op, &self.import_items(&source.id))
                    {
                        source.instance = known.instance;
                        source.set_progress(known.progress.clone());
                        source.resumed_at_load = known.resumed_at_load;
                        source.superseded = known.superseded.clone();
                    }
                }
                self.history_import.put(source);
            } else if !self.history_runner.has_cleanup(&id) {
                self.history_runner.cleanups.push_back((id, op));
            }
        }
        self.start_history_runner(cx);
        cx.notify();
    }

    /// Retries the import a logged failure is about; false if that one can no longer be retried, even if another of its manifest can.
    pub(super) fn retry_logged_import(&mut self, key: &ImportKey, cx: &mut Context<Self>) -> bool {
        let source = self.history_import.source(&key.manifest_id);
        source.is_some_and(|source| source.can_retry_as(key))
            && self.retry_history_import(&key.manifest_id, cx)
    }

    /// Queues a failed or cancelled source again; false if there is none with this id.
    pub fn retry_history_import(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let source = self.history_import.source_mut(id);
        let Some(source) = source.filter(|source| source.can_retry()) else {
            tracing::warn!(manifest_id = %id, "no failed or cancelled history import to retry");
            return false;
        };
        source.phase = HistoryImportPhase::Queued;
        source.error = None;
        self.history_runner.drop_cleanup(id);
        self.start_history_runner(cx);
        cx.notify();
        true
    }

    /// Takes a source off the queue; false once it runs, because a commit cannot be aborted.
    pub fn cancel_history_import(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let source = self.history_import.source_mut(id);
        let Some(source) = source.filter(|source| source.can_cancel()) else {
            tracing::info!(manifest_id = %id, "no queued history import to cancel");
            return false;
        };
        let work = HistoryWork {
            id: source.id.clone(),
            op: source.op.clone(),
            progress: source.progress.clone(),
            instance: source.instance,
            is_cleanup: false,
        };
        self.end_history_import(&work, HistoryImportEnd::Cancelled, cx);
        true
    }

    /// The only place where a listed import ends, once per run of it.
    fn end_history_import(
        &mut self,
        work: &HistoryWork,
        end: HistoryImportEnd,
        cx: &mut Context<Self>,
    ) {
        let (phase, error) = match end {
            HistoryImportEnd::Succeeded => (HistoryImportPhase::Succeeded, None),
            HistoryImportEnd::Failed(reason) => (HistoryImportPhase::Failed, Some(reason)),
            HistoryImportEnd::Cancelled => (HistoryImportPhase::Cancelled, None),
        };
        self.history_runner.has_imported |= phase == HistoryImportPhase::Succeeded;
        match self.history_import.source_mut(&work.id) {
            Some(source) => {
                source.phase = phase;
                source.error = error.clone();
                source.set_progress(work.progress.clone());
            }
            None => {
                tracing::warn!(manifest_id = %work.id, "a finished history import is no longer listed");
            }
        }
        if phase == HistoryImportPhase::Succeeded {
            // A newer selection that was refused keeps its message.
            let is_own = |entry: &DeviceLogEntry| {
                let is_newer = matches!(&entry.action, Some(Action::RetryImport(key)) if key.instance > work.instance);
                entry.manifest_id.as_ref() == Some(&work.id) && !is_newer
            };
            self.retract_failures(is_own, None, cx);
        }
        if let Some(reason) = error {
            self.toast_history_failure(work, reason, cx);
            self.restore_superseded(&work.id, cx);
        }
        cx.notify();
    }

    /// Goes on with every import that lost an answer after a commit the host is known to have made, at most once per source and load of the journal.
    pub(super) fn finish_open_imports(&mut self, cx: &mut Context<Self>) {
        let load = Some(self.snapshot.activity.loads);
        let open = self.history_import.sources.iter().filter(|source| {
            source.is_unfinished()
                && source.resumed_at_load != load
                && source.is_commit_proven(&self.commit_proofs.sent)
        });
        let ids: Vec<String> = open.map(|source| source.id.clone()).collect();
        for id in ids {
            tracing::info!(manifest_id = %id, "finishing an import whose last answer was lost");
            if let Some(source) = self.history_import.source_mut(&id) {
                source.resumed_at_load = load;
                source.progress.committed = source.sent_manifest.clone();
                source.committed_manifest = source.sent_manifest.clone();
            }
            self.retry_history_import(&id, cx);
        }
    }

    /// Gives an import its place back when its commit was made after all, so that it finishes its own steps.
    fn restore_superseded(&mut self, id: &str, cx: &mut Context<Self>) {
        let sent = &self.commit_proofs.sent;
        let source = self.history_import.source(id);
        let earlier = source.and_then(|source| source.superseded.as_deref());
        let made = earlier.filter(|earlier| earlier.is_commit_proven(sent));
        if let Some(mut earlier) = made.cloned() {
            earlier.phase = HistoryImportPhase::Failed;
            earlier.progress.committed = earlier.sent_manifest.clone();
            earlier.committed_manifest = earlier.sent_manifest.clone();
            self.history_import.put(earlier);
            self.retry_history_import(id, cx);
        }
    }

    /// The failure of an import keeps one entry, which tells the newest reason.
    fn toast_history_failure(
        &mut self,
        work: &HistoryWork,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let label = work.op.label();
        let title = if work.op.is_cleanup() {
            format!("Couldn't discard unselected {label} history")
        } else {
            format!("Couldn't import {label} history")
        };
        let failure = Failure::action(title, Some(reason))
            .with_manifest(work.id.as_str())
            .with_action(Action::RetryImport(ImportKey {
                manifest_id: work.id.clone(),
                instance: work.instance,
            }));
        self.remove_log_entries(
            |entry| {
                entry.action == failure.action
                    && (&entry.title, &entry.detail) != (&failure.title, &failure.detail)
            },
            cx,
        );
        self.report_failure(failure, cx);
    }

    fn start_history_runner(&mut self, cx: &mut Context<Self>) {
        let has_work = self.history_import.is_active() || !self.history_runner.cleanups.is_empty();
        if self.history_runner.live.is_some() || !has_work {
            return;
        }
        self.history_runner.seq = self.history_runner.seq.wrapping_add(1);
        let run = self.history_runner.seq;
        self.history_runner.live = Some(run);
        let host = self.import_host(cx);
        let rt = self.rt.clone();
        let env_id = self.snapshot.environment_id.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(Some(mut work)) =
                this.update(cx, |session, cx| session.next_history_work(run, cx))
            {
                let (op_host, op_env) = (host.clone(), env_id.clone());
                let (op, progress) = (work.op.clone(), work.progress.clone());
                let ended =
                    rt.spawn(async move { run_history_op(&op_host, &op_env, op, progress).await });
                let result = match ended.await {
                    Ok((result, progress)) => {
                        work.progress = progress;
                        result
                    }
                    Err(join) => Err(format!("the import task failed: {join}")),
                };
                let touched = std::mem::take(&mut work.progress.touched);
                let refreshed = rt.spawn(refresh_imported(host.clone(), touched));
                let projects = match refreshed.await {
                    Ok(projects) => projects,
                    Err(join) => Err(join.to_string()),
                };
                let kept = this.update(cx, |session, cx| {
                    session.finish_history_work(run, work, result, projects, cx);
                });
                if kept.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// Marks the next source as running, then hands out the cancels; `None` ends the run.
    fn next_history_work(&mut self, run: u64, cx: &mut Context<Self>) -> Option<HistoryWork> {
        if self.history_runner.live != Some(run) {
            tracing::warn!(run, "an outdated history import task stopped");
            return None;
        }
        while let Some(at) = self
            .history_import
            .sources
            .iter()
            .position(|source| source.can_cancel())
        {
            let source = &mut Arc::make_mut(&mut self.history_import.sources)[at];
            source.phase = HistoryImportPhase::Running;
            let work = HistoryWork {
                id: source.id.clone(),
                op: source.op.clone(),
                progress: source.progress.clone(),
                instance: source.instance,
                is_cleanup: false,
            };
            cx.notify();
            if let WorkspaceImportOp::RestageAndCommit { source_ref, .. } = &work.op
                && self.has_open_preview(source_ref)
            {
                tracing::warn!(manifest_id = %work.id, "a restage would preview its source twice");
                self.end_history_import(&work, HistoryImportEnd::Failed(PREVIEW_OPEN.into()), cx);
                continue;
            }
            return Some(work);
        }
        if let Some((id, op)) = self.history_runner.cleanups.pop_front() {
            self.history_runner.cleaning = Some(id.clone());
            return Some(HistoryWork {
                id,
                op,
                progress: ImportProgress::default(),
                instance: next_instance(),
                is_cleanup: true,
            });
        }
        self.history_runner.live = None;
        self.announce_imported_history(cx);
        None
    }

    fn finish_history_work(
        &mut self,
        run: u64,
        work: HistoryWork,
        result: Result<(), String>,
        projects: Result<(), String>,
        cx: &mut Context<Self>,
    ) {
        let id = work.id.as_str();
        if self.history_runner.live != Some(run) {
            tracing::warn!(run, manifest_id = %id, "ignored the result of an outdated history import task");
            return;
        }
        self.history_runner.cleaning = None;
        self.receive_store_snapshot(self.store.snapshot(), cx);
        crate::mcp_servers::invalidate_mcp_cache(cx.entity_id());
        self.note_projects_read_back(&projects);
        if let Err(error) = projects
            && !self
                .toasts
                .iter()
                .any(|toast| toast.title == PROJECTS_UNREAD)
        {
            self.push_error_toast(PROJECTS_UNREAD, Some(error.into()), cx);
        }
        cx.notify();
        let end = match result {
            Ok(()) if work.is_cleanup => return,
            Ok(()) => HistoryImportEnd::Succeeded,
            Err(reason) => {
                tracing::warn!(manifest_id = %id, %reason, "history import failed");
                let prefix = format!("{}: ", work.op.label());
                HistoryImportEnd::Failed(reason.strip_prefix(&prefix).unwrap_or(&reason).to_owned())
            }
        };
        if work.is_cleanup {
            // The user chose this manifest again meanwhile, so its own import is still to come.
            if self.history_import.active_source(id).is_some() {
                if let HistoryImportEnd::Failed(reason) = end {
                    self.toast_history_failure(&work, reason, cx);
                }
                return;
            }
            let mut source = HistoryImportSource::new(work.id.clone(), work.op.clone());
            source.instance = work.instance;
            self.history_import.put(source);
        }
        self.end_history_import(&work, end, cx);
        self.finish_open_imports(cx);
    }

    /// One toast at the end of a run whose every source is imported.
    fn announce_imported_history(&mut self, cx: &mut Context<Self>) {
        let has_imported = std::mem::take(&mut self.history_runner.has_imported);
        let summary = self.history_import.summary();
        if !has_imported || summary.succeeded != summary.total {
            return;
        }
        let sources = self.history_import.sources.iter();
        let labels: Vec<&str> = sources.map(|source| source.label.as_str()).collect();
        let labels = labels.join(", ");
        self.push_info_toast("History imported", Some(labels.into()), cx);
    }

    /// Keeps the session's word on its project list true after a read outside `refresh_projects`.
    pub(super) fn note_projects_read_back(&mut self, read: &Result<(), String>) {
        match read {
            Ok(()) => {
                self.projects_loaded = true;
                self.projects_error = None;
            }
            Err(error) => self.projects_error = Some(error.clone()),
        }
    }
}
