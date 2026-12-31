//! Import manifests: listing, previewing, staging, committing and removing them.

use akort_client::{AkortStore, Command, PendingCommand, PendingPhase, Rpc};
use gpui::Context;

use super::import_outcome::{
    COMMIT_LABEL, Command as ImportCommand, CommandError, Origin, Outcome,
};
use super::receipts::BackgroundCall;
use super::{DesktopSession, Failure, ReceiptOutcome, classify_receipt, sorted_import_manifests};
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
            let manifest_ref = manifest_ref.or_else(|| receipt_manifest(receipt));
            s.read_back_import(label, manifest_ref, cx);
        });
    }

    /// Leaves the inline error alone unless a read fails: a read that succeeds says nothing about it.
    pub(super) fn read_back_import(
        &mut self,
        label: &'static str,
        manifest_ref: Option<v1::Ref>,
        cx: &mut Context<Self>,
    ) {
        fn tell<T>(
            s: &mut DesktopSession,
            read: Result<T, String>,
            cx: &mut Context<DesktopSession>,
        ) {
            if let Err(error) = read {
                s.report_failure(Failure::read(error), cx);
            }
        }
        self.refresh_imports_then(cx, move |s, listed, cx| {
            if matches!(listed, Ok(false)) {
                tracing::warn!(
                    label,
                    "the list of imports ended early, so some may show an old state"
                );
            }
            tell(s, listed, cx);
        });
        if let Some(manifest_ref) = manifest_ref {
            self.refresh_import_items_then(manifest_ref, cx, tell);
        }
        if matches!(label, COMMIT_LABEL | "remove import") {
            self.refresh_projects(cx);
            crate::mcp_servers::invalidate_mcp_cache(cx.entity_id());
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
        let source = self.import_manifest(&manifest_ref.id);
        let origin = Origin {
            source: source.and_then(|manifest| manifest.source_ref.clone()),
            replaces: self.commit_proofs.sent.original_of(&manifest_ref.id),
        };
        let command = self
            .import_host(cx)
            .commit_import(manifest_ref.clone(), origin);
        let id = manifest_ref.id.clone();
        let make_failure = |message| Failure::action(message, None).with_manifest(id);
        self.run_import_command(
            COMMIT_LABEL,
            command,
            make_failure,
            cx,
            move |s, end, cx| match end {
                Ok(outcome) if outcome.is_done() => s.finish_commit(manifest_ref, cx),
                Ok(_) => {
                    s.read_back_import(COMMIT_LABEL, Some(manifest_ref.clone()), cx);
                    s.note_open_commit(manifest_ref, None, cx);
                }
                Err(_) => {
                    let told = s.last_error.clone();
                    s.note_open_commit(manifest_ref, told, cx);
                }
            },
        );
    }

    pub fn cancel_import(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let label = "cancel import";
        let command = self.import_host(cx).cancel_import(manifest_ref.clone());
        let make_failure = |message| Failure::action(message, None);
        self.run_import_command(label, command, make_failure, cx, move |s, end, cx| {
            if end.is_ok() {
                s.read_back_import(label, Some(manifest_ref), cx);
            }
        });
    }

    /// Runs a command whose outcome can be proven without a receipt; only a receipt of the host is treated as one.
    fn run_import_command(
        &mut self,
        label: &'static str,
        command: ImportCommand,
        make_failure: impl FnOnce(String) -> Failure + 'static,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Outcome, String>, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(command);
        cx.spawn(async move |this, cx| {
            let ended = handle.await;
            this.update(cx, |s, cx| {
                let end = match ended {
                    Ok(Ok(Outcome::Proven)) => Ok(Outcome::Proven),
                    Ok(Err(error @ (CommandError::Earlier(_) | CommandError::CalledOff))) => {
                        let message = format!("{label}: {error}");
                        s.report_failure(make_failure(message.clone()), cx);
                        Err(message)
                    }
                    Ok(Ok(Outcome::Answered(receipt))) => s
                        .settle_receipt_outcome(label, Ok(Ok(*receipt)), make_failure, cx)
                        .map(|receipt| Outcome::Answered(Box::new(receipt))),
                    Ok(Err(CommandError::Call(error))) => s
                        .settle_receipt_outcome(label, Ok(Err(error)), make_failure, cx)
                        .map(|receipt| Outcome::Answered(Box::new(receipt))),
                    Err(join) => s
                        .settle_receipt_outcome(label, Err(join), make_failure, cx)
                        .map(|receipt| Outcome::Answered(Box::new(receipt))),
                };
                on_done(s, end, cx);
                // It can have found out that an earlier import was made.
                s.finish_open_imports(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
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
