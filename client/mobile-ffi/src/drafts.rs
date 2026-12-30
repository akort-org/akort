//! Messages the user writes: each one is stored under its request id before it is sent, and leaves the outbox once.

use std::collections::BTreeSet;
use std::sync::Arc;

use akort_client::{AkortStore, DeviceScope, PendingPhase};
use uuid::Uuid;

use crate::outbox::{MobileDeviceStorage, OutboxClaim, StoredOutboxEntry};
use crate::records::{MobileError, MobileReceipt, MobileReceiptPhase, project_receipt};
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
    Ok(project_receipt(&receipt))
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
        let error = match store.reconcile_request(&id).await {
            Ok(receipt) => {
                receipts.push(project_receipt(&receipt));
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
        Ok(project_receipt(&receipt))
    }

    /// Queues a message fenced on the mission's current owner; after any receipt the outbox or the host has it, an error means that neither does.
    pub fn queue_message_fenced(
        &self,
        environment_id: String,
        thread_id: String,
        text: String,
        client_request_id: String,
    ) -> Result<MobileReceipt, MobileError> {
        self.ensure_open()?;
        self.ensure_host(&environment_id)?;
        require_request_id(&client_request_id)?;
        let owner_epoch = self
            .store
            .snapshot()
            .thread_mission(&thread_id)
            .map(|mission| mission.owner_epoch)
            .filter(|epoch| *epoch != 0)
            .ok_or_else(|| MobileError::NotFound {
                message: format!(
                    "the mission of thread {thread_id} is not loaded, so the message was not queued"
                ),
            })?;
        self.storage.enqueue_draft(
            &self.scope,
            &client_request_id,
            &thread_id,
            &text,
            0,
            owner_epoch,
        )?;
        self.notify_local_change();
        if self.is_offline() {
            return Ok(receipt_of(
                client_request_id,
                MobileReceiptPhase::PendingOffline,
            ));
        }
        let receipt = self
            .runtime
            .block_on(self.deliver(&thread_id, &client_request_id));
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

    /// Sends the thread's drafts up to now and says what became of this one.
    async fn deliver(&self, thread_id: &str, id: &str) -> Result<MobileReceipt, MobileError> {
        let turn = self.storage.flush_turn(&self.scope);
        let _turn = turn.lock().await;
        let note = |error: String| self.storage.note_flush_error(&self.scope, Some(error));
        match flush_drafts(&self.store, &self.scope, &self.storage, Some(thread_id)).await {
            Ok(receipts) => {
                let mut receipts = receipts.into_iter();
                if let Some(receipt) = receipts.find(|receipt| receipt.client_request_id == id) {
                    return Ok(receipt);
                }
            }
            Err(error) => note(error.to_string()),
        }
        let pending = receipt_of(id.to_owned(), MobileReceiptPhase::PendingOffline);
        let drafts = match self.storage.list_offline_queue(&self.scope) {
            Ok(drafts) => drafts,
            Err(error) => {
                note(error.to_string());
                return Ok(pending);
            }
        };
        if let Some(draft) = drafts.into_iter().find(|d| d.client_request_id == id) {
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
            Ok(Some(receipt)) => Ok(project_receipt(&receipt)),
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
