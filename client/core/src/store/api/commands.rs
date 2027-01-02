use std::collections::BTreeSet;
use std::sync::Arc;

use crate::client::Rpc;
use crate::command::Command;
use crate::store::bounded::{rid, rrev};
use crate::store::listing::with_page;
use crate::store::replay::{held, receipt_phase};
use crate::store::sent::owner::Wish;
use crate::store::submit::ShownCommand;
use crate::store::{
    AkortStore, Inner, MAX_STAGE_CHUNK, PendingCommand, PendingPhase, PendingPreview, SentCommand,
};
use crate::{ClientError, staging, v1};

impl AkortStore {
    /// What the host says of a request; for an open command of this device its owner asks.
    pub fn receipt(&self, query: v1::ReceiptQuery) -> Rpc<v1::ReceiptLookup> {
        use v1::receipt_lookup::Lookup;
        let scope = &self.inner.scope;
        if query.environment_id != scope.environment_id || query.device_id != scope.device_id {
            return self.inner.client.get_receipt(query);
        }
        let client_request_id = query.client_request_id;
        let found = self.find_receipt(&client_request_id);
        Box::pin(async move {
            let absent = || Lookup::Absent(v1::ReceiptAbsent { client_request_id });
            let lookup = Some(found.await?.map_or_else(absent, Lookup::Receipt));
            Ok(v1::ReceiptLookup { lookup })
        })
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
        let (inner, id) = (self.inner.clone(), id.to_owned());
        Box::pin(async move { inner.follow_up(&id, Wish::Outcome).await })
    }

    /// What became of a request this device sent; `None` once its result is in the snapshot or it was dismissed,
    /// and for the oldest of more than 200 refused ones.
    /// After an error this decides: what is `Unknown` may have happened, and only `retry` may repeat it.
    pub fn sent(&self, id: &str) -> Option<SentCommand> {
        self.snapshot().sent.get(id).cloned()
    }

    /// Follows an open command because a person asked for it: if the host never got it, it goes out again under the same id, whatever it does.
    pub fn retry(&self, id: &str) -> Rpc<v1::Receipt> {
        let (store, id) = (self.clone(), id.to_owned());
        Box::pin(async move {
            let snapshot = store.snapshot();
            // Without a digest nobody knows whose receipt it is.
            let is_known = || store.inner.state.lock().digests.contains_key(&id);
            if let Some(receipt) = snapshot.answer(&id).filter(|_| is_known()) {
                return Ok(receipt.clone());
            }
            match snapshot.sent.get(&id) {
                // Refused without a receipt, so it never took effect.
                Some(sent) if sent.phase.is_refused() => {
                    store.submit(Command::clone(&sent.command)).await
                }
                _ => {
                    let receipt = store.inner.follow_up(&id, Wish::Retry).await?;
                    is_known().then_some(receipt).ok_or_else(|| held(&id))
                }
            }
        })
    }

    /// Takes a command off the list. From this call on nothing is sent for it; a call or lookup that already runs is heard out first. The text of a message without an answer stays on the device until `end_send`.
    pub fn dismiss(&self, id: &str) -> Rpc<()> {
        let answer = {
            let mut state = self.inner.state.lock();
            // Without an owner it was only shown, and now it never gets one, or nothing but its record is left.
            let is_shown = state.unrecorded.remove(id).is_some();
            let intent = state.intents.get(id);
            let answer = intent.map(|intent| intent.ask(id, Wish::Dismiss));
            if answer.is_none()
                && state.view.change_sent(id, |row, record| {
                    row.take_if(|_| is_shown);
                    *record = None;
                })
            {
                self.inner.publish(&mut state);
            }
            answer
        };
        Box::pin(async move {
            // Any other error is the command's own, and that is over now.
            if let Some(answer) = answer
                && let Err(error @ ClientError::DeviceStorage(_)) = answer.outcome().await
            {
                return Err(error);
            }
            Ok(())
        })
    }

    /// The host's receipt of this device's request; `None` only when the host says that it has none.
    pub fn find_receipt(&self, id: &str) -> Rpc<Option<v1::Receipt>> {
        let (inner, id) = (self.inner.clone(), id.to_owned());
        Box::pin(async move {
            match inner.ask(&id, Wish::Outcome) {
                Some(answer) => answer.outcome().await,
                None => inner.find_receipt(&id).await,
            }
        })
    }

    /// Reconciles every intent whose outcome is unknown; one that stays unknown does not hold up the others, and the first error is returned.
    pub fn reconcile_pending(&self) -> Rpc<Vec<v1::Receipt>> {
        self.reconcile(BTreeSet::new())
    }

    /// `also`: intents to wait for although no tentative row names them any more, because their result is shown already.
    fn reconcile(&self, also: BTreeSet<String>) -> Rpc<Vec<v1::Receipt>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let mut ids = also;
            ids.extend({
                let state = inner.state.lock();
                let rows = state.view.pending.values();
                let unknown = rows.filter(|p| p.phase == PendingPhase::Unknown);
                unknown
                    .map(|p| p.client_request_id.clone())
                    .collect::<Vec<_>>()
            });
            // All are asked now; waiting for one of them does not hold up the others.
            let answers = ids.into_iter().filter_map(|id| {
                let answer = inner.ask(&id, Wish::Outcome)?;
                Some((id, answer))
            });
            let answers: Vec<_> = answers.collect();
            let mut out = Vec::new();
            let mut first_error = None;
            for (id, answer) in answers {
                match answer.receipt().await {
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
            let mut adopted = BTreeSet::new();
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
                    let id = &intent.client_request_id;
                    let message = local.handed_over.get(id).cloned().map(Arc::new);
                    inner.adopt(&mut state, id, command, message);
                    adopted.insert(id.clone());
                }
                inner.publish(&mut state);
            }
            store.reconcile(adopted).await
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
