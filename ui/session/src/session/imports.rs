//! Import manifests and the workspace import batch.

use std::collections::HashMap;

use akort_client::{AkortStore, Command, PendingCommand, PendingPhase, Rpc};
use gpui::Context;

use super::receipts::BackgroundCall;
use super::{
    DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingBatchState, OnboardingStep,
    ReceiptOutcome, WorkspaceImportOp, classify_receipt, execute_workspace_import_op,
    sorted_import_manifests,
};
use crate::v1;

/// How a preview request ended, as far as the host said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewEnd {
    /// The host made a manifest.
    Imported,
    /// The host made none and never will for this request.
    Refused,
    /// No receipt came, so a manifest may exist or still appear.
    Unanswered,
}

impl PreviewEnd {
    fn of(receipt: Option<&v1::Receipt>) -> Self {
        match receipt.map(|receipt| classify_receipt("preview import", receipt)) {
            Some(ReceiptOutcome::Accepted | ReceiptOutcome::Completed) => Self::Imported,
            Some(ReceiptOutcome::Rejected(_) | ReceiptOutcome::Failed(_)) => Self::Refused,
            None => Self::Unanswered,
        }
    }
}

/// A source kind no host knows: a preview of it is refused and its request ID is spent.
const WITHDRAWN: &str = "withdrawn";

/// Spends the request ID of `row`: the host then refuses the original request if it still arrives.
fn withdrawal(store: &AkortStore, row: PendingCommand) -> Result<Command, String> {
    let meta = v1::CommandMeta {
        client_request_id: row.client_request_id,
        target: row.target,
        expected_revision: 0,
        device_id: store.scope().device_id.clone(),
    };
    let nothing = v1::Ref {
        kind: WITHDRAWN.to_owned(),
        id: WITHDRAWN.to_owned(),
        ..Default::default()
    };
    Command::preview_import(Some(meta), nothing).map_err(|error| error.to_string())
}

/// The manifest a receipt names, if it names one.
fn receipt_manifest(receipt: v1::Receipt) -> Option<v1::Ref> {
    receipt
        .result
        .filter(|r| r.kind == "imports" && !r.id.is_empty())
}

fn previewed_manifest(label: &str, receipt: v1::Receipt) -> Result<v1::Ref, String> {
    match classify_receipt(label, &receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => receipt_manifest(receipt)
            .ok_or_else(|| format!("{label}: the receipt names no import manifest")),
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(message),
    }
}

impl DesktopSession {
    pub fn import_manifests(&self) -> Vec<&v1::ImportManifest> {
        sorted_import_manifests(&self.snapshot)
    }

    pub fn import_manifest(&self, manifest_id: &str) -> Option<&v1::ImportManifest> {
        self.snapshot.import_manifests.get(manifest_id)
    }

    pub fn import_items(&self, manifest_id: &str) -> Vec<&v1::ImportItem> {
        self.snapshot.import_items_for_manifest(manifest_id)
    }

    pub(super) fn hydrate_seeded_shadow_imports(&mut self) {
        let Some(shadow) = &self.shadow else {
            return;
        };
        shadow.seed_onboarding_imports();
        if tokio::runtime::Handle::try_current().is_err() {
            let store = self.store.clone();
            self.rt.block_on(async {
                if store.refresh_imports().await.is_ok() {
                    let snap = store.snapshot();
                    for manifest in snap.import_manifests.values() {
                        if let Some(manifest_ref) = manifest.r#ref.clone() {
                            let _ = store.import_items(manifest_ref).await;
                        }
                    }
                }
            });
            self.snapshot = self.store.snapshot();
        }
    }

    // ---- Wave 4 import pipeline ------------------------------------------

    pub fn refresh_imports(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_imports();
        self.run("refresh imports", rpc, cx, |_, _, _| {});
    }

    /// Calls `on_settled` once; `Ok(false)` means the list stopped early, so an absent manifest may still exist.
    pub fn refresh_imports_then(
        &mut self,
        cx: &mut Context<Self>,
        on_settled: impl FnOnce(&mut Self, Result<bool, String>, &mut Context<Self>) + 'static,
    ) {
        let call = BackgroundCall::new("refresh imports", "all manifests");
        let rpc = self.store.refresh_imports();
        self.run_background(call, rpc, cx, |listed| Ok(listed.complete), on_settled);
    }

    pub fn refresh_import_items(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.import_items(manifest_ref);
        self.run("refresh import items", rpc, cx, |_, _, _| {});
    }

    /// Calls `on_settled` once, whether the manifest's items arrived or the read failed.
    pub fn refresh_import_items_then(
        &mut self,
        manifest_ref: v1::Ref,
        cx: &mut Context<Self>,
        on_settled: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let call = BackgroundCall::new("refresh import items", manifest_ref.id.clone());
        let rpc = self.store.import_items(manifest_ref);
        self.run_background(call, rpc, cx, |_| Ok(()), on_settled);
    }

    /// A preview request with its own identity: the host makes at most one manifest of it, however often it is sent.
    pub fn import_preview_command(&self, source_ref: v1::Ref) -> Result<Command, String> {
        let scope = self.store.scope();
        let mut command =
            Command::preview_import(None, source_ref).map_err(|error| error.to_string())?;
        command.bind(&scope.environment_id, &scope.device_id);
        Ok(command)
    }

    /// Previews a source, then reads the manifests and the new one's items. `on_settled` runs once, after the last step, the first failure or the preview's deadline. `on_ended` runs once when the preview itself ends, even after that deadline, told how.
    pub fn preview_import_then(
        &mut self,
        preview: Command,
        cx: &mut Context<Self>,
        on_ended: impl FnOnce(&mut Self, PreviewEnd, &mut Context<Self>) + 'static,
        on_settled: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let source = match &preview {
            Command::PreviewImport(request) => request.source_ref.as_ref(),
            _ => None,
        };
        let subject = source.map(|r| r.id.clone()).unwrap_or_default();
        let call = BackgroundCall::new("preview import", subject);
        let rpc = self.store.submit(preview);
        self.settle_preview(call, rpc, cx, on_ended, on_settled);
    }

    pub(super) fn settle_preview(
        &mut self,
        call: BackgroundCall,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
        on_ended: impl FnOnce(&mut Self, PreviewEnd, &mut Context<Self>) + 'static,
        on_settled: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let label = call.label;
        let accept = move |receipt| previewed_manifest(label, receipt);
        let judges = (PreviewEnd::of, accept);
        self.run_background_command(call, rpc, cx, judges, on_ended, move |s, previewed, cx| {
            let manifest_ref = match previewed {
                Ok(manifest_ref) => manifest_ref,
                Err(error) => return on_settled(s, Err(error), cx),
            };
            s.refresh_imports_then(cx, move |s, refreshed, cx| match refreshed {
                Ok(_) if s.import_manifest(&manifest_ref.id).is_none() => {
                    let error = format!("{label}: the new import is not among the listed ones");
                    on_settled(s, Err(error), cx);
                }
                Ok(_) => s.refresh_import_items_then(manifest_ref, cx, on_settled),
                Err(error) => on_settled(s, Err(error), cx),
            });
        });
    }

    /// Finds out what became of the unanswered previews `ids`; those the host never got are withdrawn, so they cannot import later. `on_settled` runs once, at the end or at the deadline, and `on_ended` once at the end.
    pub fn resolve_previews_then(
        &mut self,
        ids: Vec<String>,
        cx: &mut Context<Self>,
        on_ended: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        on_settled: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let call = BackgroundCall::new("resolve previews", ids.join(", "));
        let store = self.store.clone();
        let rpc: Rpc<()> = Box::pin(async move {
            if let Err(error) = store.reconcile_pending().await {
                tracing::warn!(%error, "some unanswered requests remain unresolved");
            }
            for id in ids {
                let row = store.snapshot().pending.get(&id).cloned();
                let Some(row) = row.filter(|row| row.phase == PendingPhase::Unknown) else {
                    continue;
                };
                tracing::warn!(request = %id, "withdrawing a preview the host has not answered");
                let withdrawn = match withdrawal(&store, row) {
                    Ok(command) => store.submit(command).await.map_err(|e| e.to_string()),
                    Err(error) => Err(error),
                };
                if let Err(error) = withdrawn {
                    tracing::warn!(%error, request = %id, "the preview could not be withdrawn");
                }
            }
            Ok(())
        });
        let judges = (|_: Option<&()>| (), Ok);
        self.run_background_command(
            call,
            rpc,
            cx,
            judges,
            |s, (), cx| on_ended(s, cx),
            |s, _, cx| on_settled(s, cx),
        );
    }

    fn run_import_receipt(
        &mut self,
        label: &'static str,
        manifest_ref: Option<v1::Ref>,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_receipt(label, rpc, cx, move |s, receipt, cx| {
            s.refresh_imports(cx);
            let refresh_ref = manifest_ref.or_else(|| receipt_manifest(receipt));
            if let Some(manifest_ref) = refresh_ref {
                s.refresh_import_items(manifest_ref, cx);
            }
            if matches!(label, "commit import" | "remove import") {
                s.refresh_projects(cx);
                crate::mcp_servers::invalidate_mcp_cache(cx.entity_id());
            }
        });
    }

    pub fn preview_import(&mut self, source_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.preview_import(source_ref);
        self.run_import_receipt("preview import", None, rpc, cx);
    }

    pub fn stage_import(
        &mut self,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .stage_import(manifest_ref.clone(), duplicate_policy);
        self.run_import_receipt("stage import", Some(manifest_ref), rpc, cx);
    }

    pub fn stage_import_selected(
        &mut self,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
        selected_item_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.stage_import_selected(
            manifest_ref.clone(),
            duplicate_policy,
            selected_item_ids,
        );
        self.run_import_receipt("stage import", Some(manifest_ref), rpc, cx);
    }

    pub fn commit_import(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.commit_import(manifest_ref.clone());
        self.run_import_receipt("commit import", Some(manifest_ref), rpc, cx);
    }

    pub fn orchestrate_workspace_imports(
        &mut self,
        plans: Vec<(v1::Ref, Vec<String>, v1::DuplicatePolicy)>,
        cx: &mut Context<Self>,
    ) {
        self.run_workspace_import_step(plans, Vec::new(), cx);
    }

    pub fn run_workspace_import_batch(
        &mut self,
        ops: Vec<WorkspaceImportOp>,
        advance_on_success: Option<OnboardingStep>,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Running {
            return;
        }
        let origin_step = match self.active_management {
            Some(ManagementView::Onboarding(step)) => Some(step),
            _ => None,
        };
        self.onboarding_workspaces_batch_seq = self.onboarding_workspaces_batch_seq.wrapping_add(1);
        let batch_seq = self.onboarding_workspaces_batch_seq;
        if ops.is_empty() {
            self.onboarding_workspaces_batch = OnboardingBatchState {
                phase: OnboardingBatchPhase::Succeeded,
                total: 0,
                completed: 0,
                succeeded: 0,
                failed: 0,
                errors: Vec::new(),
            };
            if let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                && self.active_management == Some(ManagementView::Onboarding(origin))
            {
                self.active_management = Some(ManagementView::Onboarding(step));
            }
            cx.notify();
            return;
        }
        self.onboarding_workspaces_batch = OnboardingBatchState {
            phase: OnboardingBatchPhase::Running,
            total: ops.len(),
            completed: 0,
            succeeded: 0,
            failed: 0,
            errors: Vec::new(),
        };
        cx.notify();

        let store = self.store.clone();
        let rt = self.rt.clone();
        let env_id = self.snapshot.environment_id.clone();
        cx.spawn(async move |this, cx| {
            let mut touched: HashMap<String, v1::Ref> = HashMap::new();
            for op in ops {
                let op_store = store.clone();
                let op_env = env_id.clone();
                let outcome = rt
                    .spawn(async move {
                        let mut op_touched = Vec::new();
                        let res =
                            execute_workspace_import_op(&op_store, &op_env, op, &mut op_touched)
                                .await;
                        (res, op_touched)
                    })
                    .await;
                let step_result = match outcome {
                    Ok((res, op_touched)) => {
                        for r in op_touched {
                            touched.insert(r.id.clone(), r);
                        }
                        res
                    }
                    Err(join) => Err(format!("workspace import task failed: {join}")),
                };
                let alive = this.update(cx, |session, cx| {
                    if session.onboarding_workspaces_batch_seq != batch_seq {
                        return false;
                    }
                    session.onboarding_workspaces_batch.completed += 1;
                    match step_result {
                        Ok(()) => session.onboarding_workspaces_batch.succeeded += 1,
                        Err(reason) => {
                            tracing::warn!(%reason, "onboarding workspace batch op failed");
                            session.onboarding_workspaces_batch.failed += 1;
                            session.onboarding_workspaces_batch.errors.push(reason);
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }

            let refresh_store = store.clone();
            let touched_refs: Vec<v1::Ref> = touched.into_values().collect();
            let _ = rt
                .spawn(async move {
                    if let Err(error) = refresh_store.refresh_imports().await {
                        tracing::warn!(%error, "workspace batch refresh_imports failed");
                    }
                    for manifest_ref in touched_refs {
                        if let Err(error) = refresh_store.import_items(manifest_ref).await {
                            tracing::warn!(%error, "workspace batch import_items refresh failed");
                        }
                    }
                    if let Err(error) = refresh_store.refresh_projects().await {
                        tracing::warn!(%error, "workspace batch refresh_projects failed");
                    }
                })
                .await;

            this.update(cx, |session, cx| {
                if session.onboarding_workspaces_batch_seq != batch_seq {
                    return;
                }
                session.apply_store_snapshot(session.store.snapshot(), cx);
                session.refresh_projects(cx);
                crate::mcp_servers::invalidate_mcp_cache(cx.entity_id());
                let ok = session.onboarding_workspaces_batch.failed == 0;
                session.onboarding_workspaces_batch.phase = if ok {
                    OnboardingBatchPhase::Succeeded
                } else {
                    OnboardingBatchPhase::Failed
                };
                if ok
                    && let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                    && session.active_management == Some(ManagementView::Onboarding(origin))
                {
                    session.active_management = Some(ManagementView::Onboarding(step));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn finish_workspace_imports(&mut self, touched: Vec<v1::Ref>, cx: &mut Context<Self>) {
        if touched.is_empty() {
            return;
        }
        self.refresh_imports(cx);
        for manifest_ref in touched {
            self.refresh_import_items(manifest_ref, cx);
        }
        self.refresh_projects(cx);
        crate::mcp_servers::invalidate_mcp_cache(cx.entity_id());
    }

    fn run_workspace_import_step(
        &mut self,
        mut remaining: Vec<(v1::Ref, Vec<String>, v1::DuplicatePolicy)>,
        mut touched: Vec<v1::Ref>,
        cx: &mut Context<Self>,
    ) {
        if remaining.is_empty() {
            self.finish_workspace_imports(touched, cx);
            return;
        }
        let (manifest_ref, selected_item_ids, duplicate_policy) = remaining.remove(0);
        let stage_rpc = self.store.stage_import_selected(
            manifest_ref.clone(),
            duplicate_policy,
            selected_item_ids,
        );
        self.run_receipt_with_result("stage import", stage_rpc, cx, move |s, res, cx| {
            let Ok(staged) = res else {
                s.finish_workspace_imports(touched, cx);
                return;
            };
            let commit_ref = receipt_manifest(staged).unwrap_or_else(|| v1::Ref {
                revision: manifest_ref.revision.saturating_add(1),
                ..manifest_ref.clone()
            });
            let commit_rpc = s.store.commit_import(commit_ref.clone());
            s.run_receipt_with_result("commit import", commit_rpc, cx, move |s, res, cx| {
                let Ok(committed) = res else {
                    s.finish_workspace_imports(touched, cx);
                    return;
                };
                let final_ref = receipt_manifest(committed).unwrap_or(commit_ref);
                touched.push(final_ref);
                s.run_workspace_import_step(remaining, touched, cx);
            });
        });
    }

    pub fn cancel_import(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.cancel_import(manifest_ref.clone());
        self.run_import_receipt("cancel import", Some(manifest_ref), rpc, cx);
    }

    pub fn remove_import(
        &mut self,
        copy_ref: v1::Ref,
        manifest_revision: u64,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.remove_import(copy_ref, manifest_revision);
        self.run_import_receipt("remove import", None, rpc, cx);
    }
}
