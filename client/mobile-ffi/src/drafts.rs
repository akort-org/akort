//! Messages the user writes: each one is stored under its request id before it is sent, and leaves the outbox once.

use std::collections::BTreeSet;
use std::sync::Arc;

use akort_client::{AkortStore, DeviceScope, PendingPhase};
use uuid::Uuid;

use crate::outbox::{MobileDeviceStorage, OutboxClaim, StoredOutboxEntry};
use crate::records::{
    MobileError, MobileOutboxEntry, MobileReceipt, MobileReceiptPhase, project_receipt,
};
use crate::session::MobileSession;

/// A request id for one message; the apps make it at the tap and keep it until the message settles.
#[uniffi::export]
pub fn new_request_id() -> String {
    Uuid::now_v7().to_string()
}

fn require_request_id(id: &str) -> Result<(), MobileError> {
    match Uuid::parse_str(id) {
        Ok(parsed) if parsed.get_version_num() == 7 => Ok(()),
        _ => Err(MobileError::InvalidArgument {
            message: format!("client_request_id `{id}` is not a UUIDv7"),
        }),
    }
}

/// Settles all it can: a draft that fails holds back only the later drafts of its thread, and the snapshot shows why.
pub(crate) async fn flush_outbox_async(
    store: &AkortStore,
    scope: &DeviceScope,
    storage: &Arc<MobileDeviceStorage>,
) -> Result<Vec<MobileReceipt>, MobileError> {
    let turn = storage.flush_turn(scope);
    let _turn = turn.lock().await;
    let flushed: Result<Vec<MobileReceipt>, MobileError> = async {
        let mut receipts = flush_drafts(store, scope, storage, None).await?;
        receipts.extend(settle_requests(store, scope, storage).await?);
        Ok(receipts)
    }
    .await;
    let stopped = flushed.as_ref().err().map(MobileError::to_string);
    storage.note_flush_error(scope, stopped);
    flushed
}

/// Sends the queued drafts, of one thread or of all, in the order they were written; the caller holds the flush turn.
async fn flush_drafts(
    store: &AkortStore,
    scope: &DeviceScope,
    storage: &Arc<MobileDeviceStorage>,
    thread_id: Option<&str>,
) -> Result<Vec<MobileReceipt>, MobileError> {
    let mut receipts = Vec::new();
    let mut held_threads = BTreeSet::new();
    for draft in storage.list_offline_queue(scope)? {
        let is_wanted = thread_id.is_none_or(|wanted| wanted == draft.thread_id);
        if !is_wanted || held_threads.contains(&draft.thread_id) {
            continue;
        }
        // The claim pins the draft's latest body until the send settles; edit and cancel refuse it meanwhile.
        let Some(claim) = OutboxClaim::take(storage, scope, &draft.client_request_id)? else {
            continue;
        };
        match send_draft(store, claim.entry()).await {
            Ok(receipt) => {
                claim.settle(&receipt)?;
                receipts.push(receipt);
            }
            Err(error) => {
                let error = Some(error.to_string());
                storage.note_send_error(scope, &draft.client_request_id, error);
                held_threads.insert(draft.thread_id);
            }
        }
    }
    Ok(receipts)
}

/// The store looks for an earlier receipt or recorded command of this id before it sends anything.
async fn send_draft(
    store: &AkortStore,
    draft: &StoredOutboxEntry,
) -> Result<MobileReceipt, MobileError> {
    let receipt = store
        .queue_message_fenced(
            &draft.thread_id,
            &draft.body,
            Some(draft.client_request_id.clone()),
            draft.expected_revision,
            draft.owner_epoch,
        )
        .await?;
    project_receipt(&receipt)
}

/// Follows every other request whose outcome was never read; one that stays unknown is kept with its error.
async fn settle_requests(
    store: &AkortStore,
    scope: &DeviceScope,
    storage: &MobileDeviceStorage,
) -> Result<Vec<MobileReceipt>, MobileError> {
    let mut receipts = Vec::new();
    for id in storage.unresolved_requests(scope)? {
        let snapshot = store.snapshot();
        let pending = snapshot.pending.get(&id);
        if pending.is_some_and(|pending| pending.phase == PendingPhase::Sending) {
            continue;
        }
        let reconciled = store.reconcile_request(&id).await;
        let error = match reconciled
            .map_err(MobileError::from)
            .and_then(|receipt| project_receipt(&receipt))
        {
            Ok(receipt) => {
                receipts.push(receipt);
                None
            }
            Err(error) => Some(error.to_string()),
        };
        storage.note_send_error(scope, &id, error);
    }
    Ok(receipts)
}

#[uniffi::export]
impl MobileSession {
    /// Sends a message now; `environment_id` is the host it was written for, and any other host refuses it.
    pub fn send_message(
        &self,
        environment_id: String,
        thread_id: String,
        text: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_online("send_message")?;
        self.ensure_host(&environment_id)?;
        let receipt = self
            .runtime
            .block_on(self.store.send_message(&thread_id, &text))?;
        project_receipt(&receipt)
    }

    /// Stores a message in the outbox, fenced on the mission's current owner; a call that fails stored nothing. The apps make these calls one at a time, in the order of the taps.
    pub fn queue_draft(
        &self,
        environment_id: String,
        thread_id: String,
        text: String,
        client_request_id: String,
    ) -> Result<(), MobileError> {
        self.ensure_open()?;
        self.ensure_host(&environment_id)?;
        require_request_id(&client_request_id)?;
        let owner_epoch = self.owner_epoch(&thread_id)?;
        self.storage.enqueue_draft(
            &self.scope,
            &client_request_id,
            &thread_id,
            &text,
            0,
            owner_epoch,
        )?;
        self.notify_local_change();
        Ok(())
    }

    /// Sends the drafts of this one's thread up to now, in order, and says what became of this one; an error never means that a stored text is gone.
    pub fn deliver_draft(
        &self,
        environment_id: String,
        client_request_id: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_open()?;
        if environment_id != self.scope.environment_id {
            return Err(MobileError::Conflict {
                message: format!(
                    "the message waits in the outbox of host `{environment_id}`, because `{}` is connected",
                    self.scope.environment_id
                ),
            });
        }
        let receipt = self.runtime.block_on(self.deliver(&client_request_id));
        self.notify_local_change();
        receipt
    }

    /// Sends what the outbox holds and returns the receipts; what stays behind carries its error in the snapshot.
    pub fn flush_outbox(&self) -> Result<Vec<MobileReceipt>, MobileError> {
        self.ensure_online("flush_outbox")?;
        let flushed =
            self.runtime
                .block_on(flush_outbox_async(&self.store, &self.scope, &self.storage));
        self.notify_local_change();
        flushed
    }
}

impl MobileSession {
    fn ensure_host(&self, environment_id: &str) -> Result<(), MobileError> {
        if environment_id == self.scope.environment_id {
            return Ok(());
        }
        Err(MobileError::Conflict {
            message: format!(
                "the message was written for host `{environment_id}`, but `{}` is connected",
                self.scope.environment_id
            ),
        })
    }

    /// The owner a draft is fenced on: the one the host shows, else the one it showed last.
    fn owner_epoch(&self, thread_id: &str) -> Result<u64, MobileError> {
        let snapshot = self.store.snapshot();
        let shown = snapshot.thread_mission(thread_id).map(|m| m.owner_epoch);
        if let Some(epoch) = shown.filter(|epoch| *epoch != 0) {
            return Ok(epoch);
        }
        let Some(stored) = self.storage.thread_mission(&self.scope, thread_id)? else {
            return Err(MobileError::NotFound {
                message: format!(
                    "the mission of thread {thread_id} is not loaded and was never seen on this device, so the message was not queued"
                ),
            });
        };
        let mission = snapshot.missions.get(&stored.mission_id);
        let loaded = mission.map(|m| m.owner_epoch).filter(|epoch| *epoch != 0);
        let owner_epoch = loaded.unwrap_or(stored.owner_epoch);
        tracing::warn!(
            thread_id,
            mission_id = %stored.mission_id,
            owner_epoch,
            is_mission_loaded = loaded.is_some(),
            "the agents of this thread are not loaded; its draft is fenced on the stored mission"
        );
        Ok(owner_epoch)
    }

    fn stored_draft(&self, id: &str) -> Result<Option<MobileOutboxEntry>, MobileError> {
        let drafts = self.storage.list_offline_queue(&self.scope)?;
        Ok(drafts.into_iter().find(|d| d.client_request_id == id))
    }

    async fn deliver(&self, id: &str) -> Result<MobileReceipt, MobileError> {
        let turn = self.storage.flush_turn(&self.scope);
        let _turn = turn.lock().await;
        let note = |error: String| self.storage.note_flush_error(&self.scope, Some(error));
        if let Some(draft) = self.stored_draft(id)?
            && !self.is_offline()
        {
            let thread_id = Some(draft.thread_id.as_str());
            match flush_drafts(&self.store, &self.scope, &self.storage, thread_id).await {
                Ok(receipts) => {
                    let mut receipts = receipts.into_iter();
                    if let Some(receipt) = receipts.find(|receipt| receipt.client_request_id == id)
                    {
                        return Ok(receipt);
                    }
                }
                Err(error) => note(error.to_string()),
            }
        }
        let pending = receipt_of(id.to_owned(), MobileReceiptPhase::PendingOffline);
        if let Some(draft) = self.stored_draft(id)? {
            return Ok(match draft.refused_code {
                None => pending,
                refused_code => MobileReceipt {
                    phase: MobileReceiptPhase::Rejected,
                    issue_code: refused_code,
                    ..pending
                },
            });
        }
        // Another call settled this draft first, or the user discarded it.
        match self.store.find_receipt(id).await {
            Ok(Some(receipt)) => project_receipt(&receipt),
            Ok(None) => Err(MobileError::NotFound {
                message: format!("message {id} was discarded before it was sent"),
            }),
            Err(error) => {
                note(format!(
                    "the outcome of message {id} could not be read: {error}"
                ));
                Ok(pending)
            }
        }
    }
}

fn receipt_of(client_request_id: String, phase: MobileReceiptPhase) -> MobileReceipt {
    MobileReceipt {
        client_request_id,
        phase,
        revision: 0,
        result_id: None,
        issue_code: None,
    }
}
