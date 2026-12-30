//! History imports that run in the background after setup opened the workspaces, one source at a time.

use std::collections::{BTreeMap, VecDeque};

use akort_client::AkortStore;
use gpui::Context;

use super::{DesktopSession, WorkspaceImportOp, execute_workspace_import_op};
use crate::v1;

const PROJECTS_UNREAD: &str = "Couldn't refresh the project list";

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
    op: WorkspaceImportOp,
    /// A retry: the manifest may have moved on since `op` was made.
    is_retry: bool,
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
            op,
            is_retry: false,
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

    fn is_source_active(&self, id: &str) -> bool {
        self.sources
            .iter()
            .any(|source| source.id == id && source.is_active())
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

    fn is_cleanup(&self) -> bool {
        matches!(self, Self::CancelUnselectedManifest { .. })
    }

    fn with_manifest_ref(mut self, current: v1::Ref) -> Self {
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
    is_retry: bool,
    /// Not a listed source: a cancel that only shows up when it fails.
    is_cleanup: bool,
}

/// What is left to do for `op` now that its manifest is in this state; `None` when it is imported already.
fn current_op(
    op: WorkspaceImportOp,
    manifest: &v1::ImportManifest,
) -> Result<Option<WorkspaceImportOp>, String> {
    let status = manifest
        .status
        .and_then(|raw| v1::ImportStatus::try_from(raw).ok());
    let current = || {
        let current = manifest.r#ref.clone();
        current.ok_or_else(|| "the import has no reference any more".to_owned())
    };
    match (status, op) {
        (Some(v1::ImportStatus::Committed), _) => Ok(None),
        (
            Some(v1::ImportStatus::Staged),
            WorkspaceImportOp::StageAndCommit { label, .. }
            | WorkspaceImportOp::CommitStaged { label, .. },
        ) => Ok(Some(WorkspaceImportOp::CommitStaged {
            label,
            manifest_ref: current()?,
        })),
        (Some(v1::ImportStatus::Previewed | v1::ImportStatus::Staged), op) => {
            Ok(Some(op.with_manifest_ref(current()?)))
        }
        (Some(v1::ImportStatus::Cancelled), _) => {
            Err("this import was cancelled; scan the source again to import it".to_owned())
        }
        (Some(v1::ImportStatus::Removed), _) => {
            Err("this import was removed; scan the source again to import it".to_owned())
        }
        (status, _) => Err(format!("the import is in an unexpected state: {status:?}")),
    }
}

/// Reads the manifest again before a retry.
async fn retried_op(
    store: &AkortStore,
    id: &str,
    op: WorkspaceImportOp,
) -> Result<Option<WorkspaceImportOp>, String> {
    let listed = store
        .refresh_imports()
        .await
        .map_err(|error| format!("the import could not be read again: {error}"))?;
    match store.snapshot().import_manifests.get(id) {
        Some(manifest) => current_op(op, manifest),
        None if listed.complete => {
            Err("this import no longer exists; scan the source again to import it".to_owned())
        }
        None => Err("the list of imports ended early and does not show this one".to_owned()),
    }
}

async fn execute_history_work(
    store: &AkortStore,
    env_id: &str,
    work: &HistoryWork,
    touched: &mut Vec<v1::Ref>,
) -> Result<(), String> {
    let mut op = work.op.clone();
    if work.is_retry {
        match retried_op(store, &work.id, op).await? {
            Some(current) => op = current,
            None => {
                tracing::info!(manifest_id = %work.id, "retried history was imported already");
                return Ok(());
            }
        }
    }
    execute_workspace_import_op(store, env_id, op, touched).await
}

/// Reads back what imports changed; only the project list decides the result, the rest is logged.
pub(super) async fn refresh_imported(
    store: AkortStore,
    touched: Vec<v1::Ref>,
) -> Result<(), String> {
    if let Err(error) = store.refresh_imports().await {
        tracing::warn!(%error, "imports could not be read back");
    }
    let touched: BTreeMap<String, v1::Ref> =
        touched.into_iter().map(|r| (r.id.clone(), r)).collect();
    for (manifest_id, manifest_ref) in touched {
        if let Err(error) = store.import_items(manifest_ref).await {
            tracing::warn!(%error, %manifest_id, "import items could not be read back");
        }
    }
    store.refresh_projects().await.map(|_| ()).map_err(|error| {
        tracing::warn!(%error, "projects could not be read back after an import");
        error.to_string()
    })
}

impl DesktopSession {
    /// True while workspaces are being opened or history is still being imported.
    pub fn is_workspace_import_busy(&self) -> bool {
        self.onboarding_workspaces_batch.phase == super::OnboardingBatchPhase::Running
            || self.history_import.is_active()
    }

    /// Adds `ops` to the running history, or starts a new run with them.
    pub(super) fn queue_history_imports(
        &mut self,
        ops: Vec<WorkspaceImportOp>,
        cx: &mut Context<Self>,
    ) {
        if self.history_runner.live.is_none() {
            self.history_import = HistoryImportState::default();
        }
        for op in ops {
            let Some(id) = op.manifest_ref().map(|r| r.id.clone()) else {
                tracing::error!(label = op.label(), "a history import names no manifest");
                continue;
            };
            if self.history_import.is_source_active(&id) {
                tracing::info!(manifest_id = %id, "history of this manifest is already queued or running");
            } else if op.is_cleanup() {
                if !self.history_runner.has_cleanup(&id) {
                    self.history_runner.cleanups.push_back((id, op));
                }
            } else {
                self.history_runner.drop_cleanup(&id);
                self.history_import.put(HistoryImportSource::new(id, op));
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
        source.is_retry = true;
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
            is_retry: source.is_retry,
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
        match self.history_import.source_mut(&work.id) {
            Some(source) => {
                source.phase = phase;
                source.error = error.clone();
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
            while let Ok(Some(work)) =
                this.update(cx, |session, cx| session.next_history_work(run, cx))
            {
                let (op_store, op_env, op_work) = (store.clone(), env_id.clone(), work.clone());
                let ended = rt.spawn(async move {
                    // A failed op can have moved its manifest too.
                    let mut touched = Vec::from_iter(op_work.op.manifest_ref().cloned());
                    let result =
                        execute_history_work(&op_store, &op_env, &op_work, &mut touched).await;
                    (result, touched)
                });
                let (result, touched) = match ended.await {
                    Ok(ended) => ended,
                    Err(join) => (Err(format!("the import task failed: {join}")), Vec::new()),
                };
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
        let mut sources = self.history_import.sources.iter_mut();
        if let Some(source) = sources.find(|source| source.phase == HistoryImportPhase::Queued) {
            source.phase = HistoryImportPhase::Running;
            cx.notify();
            return Some(HistoryWork {
                id: source.id.clone(),
                op: source.op.clone(),
                is_retry: source.is_retry,
                is_cleanup: false,
            });
        }
        if let Some((id, op)) = self.history_runner.cleanups.pop_front() {
            self.history_runner.cleaning = Some(id.clone());
            return Some(HistoryWork {
                id,
                op,
                is_retry: false,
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
            if self.history_import.is_source_active(id) {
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
        let summary = self.history_import.summary();
        if summary.total == 0 || summary.succeeded != summary.total {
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
