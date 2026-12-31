//! Import manifests: listing, previewing, staging, committing and removing them.

use std::sync::Arc;

use akort_client::{ActivityFeed, AkortStore, Command, PendingCommand, PendingPhase, Rpc};
use gpui::Context;

use super::receipts::BackgroundCall;
use super::{
    DesktopSession, DeviceLogEntry, ErrorOwner, Failure, ReceiptOutcome, classify_receipt,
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

/// The manifest of a wizard commit that failed; a history import has Retry and stays until its source succeeds.
fn failed_commit(entry: &DeviceLogEntry) -> Option<&str> {
    let is_history = entry.action.is_some();
    entry.manifest_id.as_deref().filter(|_| !is_history)
}

/// Whether the host's journal tells that it committed this manifest.
fn is_commit_recorded(journal: &ActivityFeed, manifest_id: &str) -> bool {
    let committed = Some(v1::ActivityKind::ImportCommitted as i32);
    journal.rows.values().any(|row| {
        let subject = row.subject.as_ref();
        row.kind == committed && subject.is_some_and(|subject| subject.id == manifest_id)
    })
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

    /// True while a preview of this folder runs or its outcome is unknown: it can still make a manifest.
    pub(super) fn has_open_preview(&self, source_ref: &v1::Ref) -> bool {
        let folder = |r: &v1::Ref| std::path::PathBuf::from(&r.id);
        let mut open = self.open_previews.values();
        open.any(|sent| sent.kind == source_ref.kind && folder(sent) == folder(source_ref))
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
        let request = preview.meta().map(|meta| meta.client_request_id.clone());
        if let Some((id, source)) = request.clone().zip(source.cloned()) {
            self.open_previews.insert(id, source);
        }
        let on_ended = move |s: &mut Self, end: PreviewEnd, cx: &mut Context<Self>| {
            if let Some(id) = request.filter(|_| end != PreviewEnd::Unanswered) {
                s.open_previews.remove(&id);
            }
            on_ended(s, end, cx);
        };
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
            s.read_back_import(label, manifest_ref, receipt, cx);
        });
    }

    fn read_back_import(
        &mut self,
        label: &'static str,
        manifest_ref: Option<v1::Ref>,
        receipt: v1::Receipt,
        cx: &mut Context<Self>,
    ) {
        self.refresh_imports(cx);
        let refresh_ref = manifest_ref.or_else(|| receipt_manifest(receipt));
        if let Some(manifest_ref) = refresh_ref {
            self.refresh_import_items(manifest_ref, cx);
        }
        if matches!(label, "commit import" | "remove import") {
            self.refresh_projects(cx);
            crate::mcp_servers::invalidate_mcp_cache(cx.entity_id());
        }
    }

    /// Runs with every applied snapshot; does nothing while the journal is the same.
    pub(super) fn follow_import_journal(&mut self, cx: &mut Context<Self>) {
        let journal = &self.snapshot.activity;
        let followed = self.followed_journal.as_ref();
        if !followed.is_some_and(|followed| Arc::ptr_eq(followed, journal)) {
            self.followed_journal = Some(journal.clone());
            self.drop_recorded_commit_failures(cx);
        }
    }

    /// The host's row about a wizard commit replaces what this device said when that commit failed here; it changes nothing else.
    fn drop_recorded_commit_failures(&mut self, cx: &mut Context<Self>) {
        let journal = self.snapshot.activity.clone();
        self.remove_log_entries(
            |entry| failed_commit(entry).is_some_and(|id| is_commit_recorded(&journal, id)),
            cx,
        );
        let shown = self.last_error.failed_commit();
        if shown.is_some_and(|id| is_commit_recorded(&journal, id)) {
            self.clear_last_error();
            cx.notify();
        }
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
        let label = "commit import";
        let rpc = self.store.commit_import(manifest_ref.clone());
        let manifest_id = manifest_ref.id.clone();
        let make_failure = move |message| {
            Failure::action(message, None)
                .with_manifest(manifest_id.as_str())
                .with_owner(ErrorOwner::ImportCommit { manifest_id })
        };
        self.run_receipt_with_result(label, rpc, make_failure, cx, move |s, result, cx| {
            match result {
                Ok(receipt) => s.read_back_import(label, Some(manifest_ref), receipt, cx),
                // The row can be there before the failure.
                Err(_) => s.drop_recorded_commit_failures(cx),
            }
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
