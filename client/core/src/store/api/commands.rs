use std::sync::Arc;

use crate::client::Rpc;
use crate::command::Command;
use crate::store::bounded::{rid, rrev};
use crate::store::listing::with_page;
use crate::store::replay::receipt_phase;
use crate::store::submit::ShownCommand;
use crate::store::{
    AkortStore, Inner, MAX_STAGE_CHUNK, PendingCommand, PendingPhase, PendingPreview,
};
use crate::{ClientError, staging, v1};

impl AkortStore {
    pub fn receipt(&self, query: v1::ReceiptQuery) -> Rpc<v1::ReceiptLookup> {
        self.inner.client.get_receipt(query)
    }

    /// The outcome a receipt names; an error when it names none, which settles nothing.
    pub fn receipt_phase(receipt: &v1::Receipt) -> Result<v1::ReceiptPhase, ClientError> {
        receipt_phase(receipt)
    }

    /// Submits any receipt-returning write through the outbox; its pending row is published before this returns.
    pub fn submit(&self, command: Command) -> Rpc<v1::Receipt> {
        Inner::submit(self.inner.clone(), command, PendingPreview::None)
    }

    /// Follows one recorded request to its receipt; it is sent again only if the host never got it and that is safe.
    pub fn reconcile_request(&self, id: &str) -> Rpc<v1::Receipt> {
        Inner::reconcile(self.inner.clone(), id.to_owned())
    }

    /// The host's receipt of this device's request; `None` only when the host says that it has none.
    pub fn find_receipt(&self, id: &str) -> Rpc<Option<v1::Receipt>> {
        let (inner, id) = (self.inner.clone(), id.to_owned());
        Box::pin(async move { inner.find_receipt(&id).await })
    }

    /// Reconciles every intent whose outcome is unknown; one that stays unknown does not hold up the others, and the first error is returned.
    pub fn reconcile_pending(&self) -> Rpc<Vec<v1::Receipt>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let ids: Vec<String> = {
                let state = inner.state.lock();
                state
                    .view
                    .pending
                    .values()
                    .filter(|p| p.phase == PendingPhase::Unknown)
                    .map(|p| p.client_request_id.clone())
                    .collect()
            };
            let mut out = Vec::new();
            let mut first_error = None;
            for id in ids {
                match Inner::reconcile(inner.clone(), id.clone()).await {
                    Ok(receipt) => out.push(receipt),
                    Err(error) => {
                        tracing::warn!(%error, client_request_id = %id, "a command stays unresolved");
                        first_error.get_or_insert(error);
                    }
                }
            }
            first_error.map_or(Ok(out), Err)
        })
    }

    /// Restores persisted intents after restart and reconciles each one by receipt before any resend.
    pub fn restore_outbox(&self) -> Rpc<Vec<v1::Receipt>> {
        let inner = self.inner.clone();
        let store = self.clone();
        Box::pin(async move {
            let local = inner.storage.load(inner.scope.clone()).await?;
            inner.setup.fill(local.setup_skipped);
            inner
                .marks
                .fill(local.activity_marks, local.activity_marks_refused);
            {
                let mut state = inner.state.lock();
                for intent in local.intents.values() {
                    let Some(command) = Command::decode(&intent.method, &intent.payload) else {
                        tracing::error!(
                            method = %intent.method,
                            client_request_id = %intent.client_request_id,
                            "a stored command cannot be read; it stays on the device and is not sent"
                        );
                        continue;
                    };
                    let pending = PendingCommand {
                        client_request_id: intent.client_request_id.clone(),
                        method: command.method(),
                        target: command.meta().and_then(|m| m.target.clone()),
                        phase: PendingPhase::Unknown,
                        preview: PendingPreview::None,
                    };
                    Arc::make_mut(&mut state.view.pending)
                        .insert(intent.client_request_id.clone(), pending);
                    state
                        .commands
                        .insert(intent.client_request_id.clone(), command);
                }
                inner.publish(&mut state);
            }
            store.reconcile_pending().await
        })
    }

    pub(in crate::store) fn target(&self) -> v1::Target {
        v1::Target {
            environment_id: self.inner.scope.environment_id.clone(),
            ..Default::default()
        }
    }

    pub(in crate::store) fn meta(
        &self,
        target: v1::Target,
        expected_revision: u64,
    ) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: String::new(),
            target: Some(target),
            expected_revision,
            device_id: self.inner.scope.device_id.clone(),
        })
    }

    /// Seals bytes environment-wide; prefer `stage_for` with the consuming command's target.
    pub fn stage(&self, purpose: v1::StagePurpose, bytes: Vec<u8>) -> Rpc<v1::Ref> {
        self.stage_for(purpose, self.target(), bytes)
    }

    /// Seals bytes through `StageBatch` chunks consumable only by this principal's commands for `target`.
    pub fn stage_for(
        &self,
        purpose: v1::StagePurpose,
        target: v1::Target,
        bytes: Vec<u8>,
    ) -> Rpc<v1::Ref> {
        let store = self.clone();
        Box::pin(async move {
            let batch_id = akort_proto::new_request_id();
            let digest = staging::digest(&bytes);
            let chunks: Vec<&[u8]> = if bytes.is_empty() {
                vec![&[][..]]
            } else {
                bytes.chunks(MAX_STAGE_CHUNK).collect()
            };
            let last = chunks.len() - 1;
            let mut sealed = None;
            for (ordinal, chunk) in chunks.into_iter().enumerate() {
                let request = v1::StageBatchRequest {
                    meta: store.meta(target.clone(), 0),
                    batch_id: batch_id.clone(),
                    purpose: Some(purpose as i32),
                    ordinal: ordinal as u64,
                    digest: digest.clone(),
                    chunk: chunk.to_vec(),
                    final_chunk: ordinal == last,
                };
                let receipt = store.submit(Command::StageBatch(request)).await?;
                if receipt.phase == Some(v1::ReceiptPhase::Rejected as i32) {
                    return Err(ClientError::InvalidArgument(format!(
                        "staging rejected: {:?}",
                        receipt.issue
                    )));
                }
                sealed = receipt.result;
            }
            sealed
                .ok_or_else(|| ClientError::InvalidArgument("staging returned no reference".into()))
        })
    }

    pub(super) fn thread_target(&self, thread_id: &str) -> v1::Target {
        let snapshot = self.snapshot();
        let entity_id = snapshot
            .agent_by_thread(thread_id)
            .map(|a| rid(&a.r#ref).to_owned());
        let mission_id = entity_id
            .as_deref()
            .and_then(|id| snapshot.agent_mission(id));
        v1::Target {
            mission_id,
            thread_id: Some(thread_id.to_owned()),
            entity_id,
            ..self.target()
        }
    }

    /// Publishes the pending row of a command whose content must be staged before it can be recorded.
    pub(super) fn show(
        &self,
        meta: &mut Option<v1::CommandMeta>,
        method: &'static str,
        preview: PendingPreview,
    ) -> ShownCommand {
        let meta = meta.get_or_insert_default();
        if meta.client_request_id.is_empty() {
            meta.client_request_id = akort_proto::new_request_id();
        }
        let row = PendingCommand {
            client_request_id: meta.client_request_id.clone(),
            method,
            target: meta.target.clone(),
            phase: PendingPhase::Sending,
            preview,
        };
        ShownCommand::publish(self.inner.clone(), row)
    }

    pub(in crate::store) fn window(&self) -> v1::Window {
        v1::Window {
            target: Some(self.target()),
            ..Default::default()
        }
    }

    /// Submits a validated command; a builder error fails the RPC before anything reaches the outbox.
    pub(super) fn submit_built(&self, built: Result<Command, ClientError>) -> Rpc<v1::Receipt> {
        match built {
            Ok(command) => self.submit(command),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    pub(super) fn request_target(&self, request_id: &str) -> (v1::Target, u64) {
        let revision = self
            .snapshot()
            .requests
            .get(request_id)
            .map_or(0, |r| rrev(&r.r#ref));
        let target = v1::Target {
            entity_id: Some(request_id.to_owned()),
            ..self.target()
        };
        (target, revision)
    }

    pub(super) fn list_window(&self) -> impl Fn(String, u32) -> v1::Window + Send + 'static {
        let window = self.window();
        move |token, page_size| {
            with_page(Some(window.clone()), token, page_size).unwrap_or_default()
        }
    }
}
