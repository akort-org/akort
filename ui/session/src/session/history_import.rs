//! History imports that run in the background after setup opened the workspaces, one source at a time.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use gpui::Context;

use super::history_reconcile::{refresh_imported, run_history_op};
use super::import_ops::ImportProgress;
use super::{DesktopSession, WorkspaceImportOp};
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
    op: WorkspaceImportOp,
    progress: ImportProgress,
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
            op,
            progress: ImportProgress::default(),
        }
    }

    pub fn can_retry(&self) -> bool {
        matches!(
            self.phase,
            HistoryImportPhase::Failed | HistoryImportPhase::Cancelled
        )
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
    sources: Vec<HistoryImportSource>,
}

impl HistoryImportState {
    pub fn sources(&self) -> &[HistoryImportSource] {
        &self.sources
    }

    pub fn summary(&self) -> HistoryImportSummary {
        let mut summary = HistoryImportSummary {
            total: self.sources.len(),
            ..Default::default()
        };
        for source in &self.sources {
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
        self.sources.iter_mut().find(|source| source.id == id)
    }

    fn active_source(&self, id: &str) -> Option<&HistoryImportSource> {
        let mut sources = self.sources.iter();
        sources.find(|source| source.id == id && source.is_active())
    }

    /// Adds `source` in place of an earlier one for the same manifest.
    fn put(&mut self, source: HistoryImportSource) {
        self.sources.retain(|known| known.id != source.id);
        self.sources.push(source);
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
    /// Not a listed source: a cancel that only shows up when it fails.
    is_cleanup: bool,
}

/// The history ops of a plan that go on once its workspaces are open.
pub(super) struct AcceptedHistory {
    ops: Vec<WorkspaceImportOp>,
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

    /// Settles a plan's history against the imports that are queued or running right now.
    pub(super) fn accept_history(
        &mut self,
        ops: Vec<WorkspaceImportOp>,
        cx: &mut Context<Self>,
    ) -> AcceptedHistory {
        let is_idle = self.history_runner.live.is_none();
        let ended_run = is_idle.then_some(self.history_runner.seq);
        for op in ops.iter().filter(|op| !op.is_cleanup()) {
            if let Some(wanted) = op.manifest_ref() {
                self.history_runner.drop_cleanup(&wanted.id);
            }
        }
        let ops = ops
            .into_iter()
            .filter_map(|op| self.settle_with_active(op, cx))
            .collect();
        AcceptedHistory { ops, ended_run }
    }

    /// Returns `op` if no active import of its manifest takes care of it.
    fn settle_with_active(
        &mut self,
        op: WorkspaceImportOp,
        cx: &mut Context<Self>,
    ) -> Option<WorkspaceImportOp> {
        let Some(id) = op.manifest_ref().map(|r| r.id.clone()) else {
            tracing::error!(label = op.label(), "a history import names no manifest");
            return None;
        };
        let Some(active) = self.history_import.active_source(&id) else {
            return Some(op);
        };
        let is_queued = active.can_cancel();
        let is_same = asks_same(&active.op, &op, &self.import_items(&id));
        if is_queued && op.is_cleanup() {
            self.cancel_history_import(&id, cx);
            return Some(op);
        }
        if is_queued {
            tracing::info!(manifest_id = %id, is_same, "a queued history import takes over the newer request");
            if let Some(source) = self.history_import.source_mut(&id) {
                source.op = op;
                if !is_same {
                    source.progress = ImportProgress::default();
                    source.committed_manifest = None;
                }
            }
        } else if is_same {
            tracing::info!(manifest_id = %id, "history of this manifest is already being imported");
        } else {
            let label = op.label();
            tracing::warn!(manifest_id = %id, %label, "a changed selection came too late for a running history import");
            let title = format!("Changed {label} selection not applied");
            let detail = "Its history is already being imported with the earlier selection. Preview the source again afterwards to change it.";
            self.push_info_toast(title, Some(detail.into()), cx);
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
        for op in ops {
            // A retry can have started the same manifest while the workspaces opened.
            let Some(op) = self.settle_with_active(op, cx) else {
                continue;
            };
            let Some(id) = op.manifest_ref().map(|r| r.id.clone()) else {
                continue;
            };
            if !op.is_cleanup() {
                self.history_runner.drop_cleanup(&id);
                let mut source = HistoryImportSource::new(id, op);
                let mut ended = self.history_import.sources.iter().chain(&earlier.sources);
                // Asking again for the same goes on from where that import stopped, like a retry.
                if let Some(known) = ended.find(|known| known.id == source.id)
                    && asks_same(&known.op, &source.op, &self.import_items(&source.id))
                {
                    source.progress = known.progress.clone();
                    source.committed_manifest = known.committed_manifest.clone();
                }
                self.history_import.put(source);
            } else if !self.history_runner.has_cleanup(&id) {
                self.history_runner.cleanups.push_back((id, op));
            }
        }
        self.start_history_runner(cx);
        cx.notify();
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
                source.progress = work.progress.clone();
                source.committed_manifest = work.progress.committed.clone();
            }
            None => {
                tracing::warn!(manifest_id = %work.id, "a finished history import is no longer listed");
            }
        }
        if let Some(reason) = error {
            self.toast_history_failure(&work.op, reason, cx);
        }
        cx.notify();
    }

    fn toast_history_failure(
        &mut self,
        op: &WorkspaceImportOp,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let label = op.label();
        let title = if op.is_cleanup() {
            format!("Couldn't discard unselected {label} history")
        } else {
            format!("Couldn't import {label} history")
        };
        self.push_error_toast(title, Some(reason.into()), cx);
    }

    fn start_history_runner(&mut self, cx: &mut Context<Self>) {
        let has_work = self.history_import.is_active() || !self.history_runner.cleanups.is_empty();
        if self.history_runner.live.is_some() || !has_work {
            return;
        }
        self.history_runner.seq = self.history_runner.seq.wrapping_add(1);
        let run = self.history_runner.seq;
        self.history_runner.live = Some(run);
        let store = self.store.clone();
        let rt = self.rt.clone();
        let env_id = self.snapshot.environment_id.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(Some(mut work)) =
                this.update(cx, |session, cx| session.next_history_work(run, cx))
            {
                let (op_store, op_env) = (store.clone(), env_id.clone());
                let (op, progress) = (work.op.clone(), work.progress.clone());
                let ended =
                    rt.spawn(async move { run_history_op(&op_store, &op_env, op, progress).await });
                let result = match ended.await {
                    Ok((result, progress)) => {
                        work.progress = progress;
                        result
                    }
                    Err(join) => Err(format!("the import task failed: {join}")),
                };
                let touched = std::mem::take(&mut work.progress.touched);
                let refreshed = rt.spawn(refresh_imported(store.clone(), touched));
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
        while let Some(source) = self
            .history_import
            .sources
            .iter_mut()
            .find(|source| source.can_cancel())
        {
            source.phase = HistoryImportPhase::Running;
            let work = HistoryWork {
                id: source.id.clone(),
                op: source.op.clone(),
                progress: source.progress.clone(),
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
                    self.toast_history_failure(&work.op, reason, cx);
                }
                return;
            }
            let source = HistoryImportSource::new(work.id.clone(), work.op.clone());
            self.history_import.put(source);
        }
        self.end_history_import(&work, end, cx);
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
