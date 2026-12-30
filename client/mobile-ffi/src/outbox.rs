use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_client::{
    AppliedCursor, ClientError, Command, DeviceScope, DeviceStorage, LocalBatch, LocalState,
    PendingIntent, Rpc,
};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::records::{MobileError, MobileOutboxEntry, MobileReceipt, MobileReceiptPhase};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredCursor {
    interest_id: String,
    stream_epoch: String,
    cursor: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredIntent {
    client_request_id: String,
    method: String,
    payload: Vec<u8>,
    expected_revision: u64,
    owner_epoch: u64,
}

/// Where a queued draft stands; a refused one is never sent again and waits for the user to discard it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum OutboxState {
    Queued,
    Refused { issue_code: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredOutboxEntry {
    pub client_request_id: String,
    pub thread_id: String,
    pub body: String,
    pub created_at_ms: i64,
    pub environment_id: String,
    pub device_id: String,
    pub expected_revision: u64,
    pub owner_epoch: u64,
    pub state: OutboxState,
}

impl StoredOutboxEntry {
    pub(crate) fn to_public(&self, send_error: Option<String>) -> MobileOutboxEntry {
        MobileOutboxEntry {
            client_request_id: self.client_request_id.clone(),
            thread_id: self.thread_id.clone(),
            body: self.body.clone(),
            created_at_ms: self.created_at_ms,
            environment_id: self.environment_id.clone(),
            device_id: self.device_id.clone(),
            refused_code: match &self.state {
                OutboxState::Queued => None,
                OutboxState::Refused { issue_code } => Some(issue_code.clone()),
            },
            send_error,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ScopedBlob {
    cursors: BTreeMap<String, StoredCursor>,
    intents: BTreeMap<String, StoredIntent>,
    offline_queue: Vec<StoredOutboxEntry>,
}

impl ScopedBlob {
    fn draft(&self, client_request_id: &str) -> Option<&StoredOutboxEntry> {
        self.offline_queue
            .iter()
            .find(|entry| entry.client_request_id == client_request_id)
    }

    fn to_local_state(&self) -> LocalState {
        LocalState {
            setup_skipped: false,
            cursors: self
                .cursors
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        AppliedCursor {
                            interest_id: v.interest_id.clone(),
                            stream_epoch: v.stream_epoch.clone(),
                            cursor: v.cursor,
                        },
                    )
                })
                .collect(),
            intents: self
                .intents
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        PendingIntent {
                            client_request_id: v.client_request_id.clone(),
                            method: v.method.clone(),
                            payload: v.payload.clone(),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// A scope's cached blob plus its in-flight send claims, guarded together so claim, edit and cancel are atomic.
#[derive(Default)]
struct ScopeSlot {
    blob: Option<ScopedBlob>,
    claims: Claims,
    errors: SendErrors,
    /// Held by a flush from its first draft to its last, so that drafts leave in the order they were written.
    flush_turn: Arc<tokio::sync::Mutex<()>>,
}

/// What the last flush could not do; kept in memory because the next flush finds out again.
#[derive(Default)]
struct SendErrors {
    by_request: BTreeMap<String, String>,
    flush: Option<String>,
}

/// Entries a flush holds across a send or restore: edit and cancel are refused and only the flush settles the row.
type Claims = BTreeSet<String>;

type ScopeLock = Arc<Mutex<ScopeSlot>>;

pub struct MobileDeviceStorage {
    dir: Option<PathBuf>,
    scopes: Mutex<BTreeMap<DeviceScope, ScopeLock>>,
}

impl MobileDeviceStorage {
    pub fn in_memory() -> Self {
        Self {
            dir: None,
            scopes: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn file_backed(dir: PathBuf) -> Result<Self, MobileError> {
        fs::create_dir_all(&dir).map_err(|e| MobileError::Storage {
            message: format!("create storage dir {}: {e}", dir.display()),
        })?;
        Ok(Self {
            dir: Some(dir),
            scopes: Mutex::new(BTreeMap::new()),
        })
    }

    fn scope_lock(&self, scope: &DeviceScope) -> ScopeLock {
        self.scopes
            .lock()
            .entry(scope.clone())
            .or_insert_with(|| Arc::new(Mutex::new(ScopeSlot::default())))
            .clone()
    }

    pub(crate) fn scope_file(dir: &Path, scope: &DeviceScope) -> PathBuf {
        let key = format!(
            "{}__{}__{}",
            sanitize(&scope.environment_id),
            sanitize(&scope.principal_id),
            sanitize(&scope.device_id)
        );
        dir.join(format!("{key}.json"))
    }

    fn read_scope_from_disk(&self, scope: &DeviceScope) -> Result<ScopedBlob, MobileError> {
        let Some(dir) = &self.dir else {
            return Ok(ScopedBlob::default());
        };
        let path = Self::scope_file(dir, scope);
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ScopedBlob::default()),
            Err(e) => {
                return Err(MobileError::Storage {
                    message: format!("read {}: {e}", path.display()),
                });
            }
        };
        serde_json::from_slice(&raw).map_err(|e| MobileError::Storage {
            message: format!("decode {}: {e}", path.display()),
        })
    }

    fn read_blob<T>(
        &self,
        scope: &DeviceScope,
        f: impl FnOnce(&ScopedBlob) -> T,
    ) -> Result<T, MobileError> {
        self.read_slot(scope, |blob, _| f(blob))
    }

    fn read_slot<T>(
        &self,
        scope: &DeviceScope,
        f: impl FnOnce(&ScopedBlob, &SendErrors) -> T,
    ) -> Result<T, MobileError> {
        let lock = self.scope_lock(scope);
        let mut slot = lock.lock();
        if slot.blob.is_none() {
            slot.blob = Some(self.read_scope_from_disk(scope)?);
        }
        let blob = slot.blob.as_ref().ok_or_else(|| MobileError::Internal {
            message: "scope slot unexpectedly empty".to_owned(),
        })?;
        Ok(f(blob, &slot.errors))
    }

    pub(crate) fn flush_turn(&self, scope: &DeviceScope) -> Arc<tokio::sync::Mutex<()>> {
        self.scope_lock(scope).lock().flush_turn.clone()
    }

    /// Records why a request is still unsent or unresolved, or with `None` that it no longer is.
    pub(crate) fn note_send_error(&self, scope: &DeviceScope, id: &str, error: Option<String>) {
        let lock = self.scope_lock(scope);
        let errors = &mut lock.lock().errors.by_request;
        match error {
            Some(error) => errors.insert(id.to_owned(), error),
            None => errors.remove(id),
        };
    }

    /// Records why a whole flush stopped, or with `None` that the last one did not.
    pub(crate) fn note_flush_error(&self, scope: &DeviceScope, error: Option<String>) {
        self.scope_lock(scope).lock().errors.flush = error;
    }

    /// What keeps this scope's outbox from settling apart from the drafts, which carry their own errors.
    pub(crate) fn outbox_error(&self, scope: &DeviceScope) -> Option<String> {
        let lock = self.scope_lock(scope);
        let slot = lock.lock();
        let blob = slot.blob.as_ref()?;
        let unresolved = blob.intents.values().filter_map(|intent| {
            let id = &intent.client_request_id;
            let is_draft = blob.draft(id).is_some();
            let error = slot.errors.by_request.get(id).filter(|_| !is_draft)?;
            Some(format!("{} {id}: {error}", intent.method))
        });
        let messages: Vec<String> = slot
            .errors
            .flush
            .iter()
            .cloned()
            .chain(unresolved)
            .collect();
        (!messages.is_empty()).then(|| messages.join("; "))
    }

    fn update_blob<T>(
        &self,
        scope: &DeviceScope,
        mutate: impl FnOnce(&mut ScopedBlob) -> (bool, T),
    ) -> Result<T, MobileError> {
        self.update_slot(scope, |blob, _| Ok(mutate(blob)))
    }

    /// Mutates the blob with its claims under the scope lock; a refused mutation persists nothing.
    fn update_slot<T>(
        &self,
        scope: &DeviceScope,
        mutate: impl FnOnce(&mut ScopedBlob, &mut Claims) -> Result<(bool, T), MobileError>,
    ) -> Result<T, MobileError> {
        let lock = self.scope_lock(scope);
        let mut slot = lock.lock();
        let mut blob = match slot.blob.as_ref() {
            Some(cached) => cached.clone(),
            None => self.read_scope_from_disk(scope)?,
        };
        let (dirty, output) = mutate(&mut blob, &mut slot.claims)?;
        if dirty {
            self.persist_blob(scope, &blob)?;
        }
        slot.blob = Some(blob);
        Ok(output)
    }

    fn persist_blob(&self, scope: &DeviceScope, blob: &ScopedBlob) -> Result<(), MobileError> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let path = Self::scope_file(dir, scope);
        let encoded = serde_json::to_vec(blob).map_err(|e| MobileError::Storage {
            message: format!("encode outbox: {e}"),
        })?;
        write_atomic_private(&path, &encoded)
    }

    pub fn enqueue_offline_queue_fenced(
        &self,
        scope: &DeviceScope,
        thread_id: &str,
        body: &str,
        expected_revision: u64,
        owner_epoch: u64,
    ) -> Result<MobileOutboxEntry, MobileError> {
        let id = Uuid::now_v7().to_string();
        self.enqueue_draft(scope, &id, thread_id, body, expected_revision, owner_epoch)
    }

    /// Stores a draft under the id its sender chose; the same draft again changes nothing.
    pub(crate) fn enqueue_draft(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
        thread_id: &str,
        body: &str,
        expected_revision: u64,
        owner_epoch: u64,
    ) -> Result<MobileOutboxEntry, MobileError> {
        if thread_id.trim().is_empty() {
            return Err(MobileError::InvalidArgument {
                message: "thread_id must not be empty".to_owned(),
            });
        }
        if body.trim().is_empty() {
            return Err(MobileError::InvalidArgument {
                message: "message body must not be empty".to_owned(),
            });
        }
        let entry = StoredOutboxEntry {
            client_request_id: client_request_id.to_owned(),
            thread_id: thread_id.to_owned(),
            body: body.to_owned(),
            created_at_ms: Utc::now().timestamp_millis(),
            environment_id: scope.environment_id.clone(),
            device_id: scope.device_id.clone(),
            expected_revision,
            owner_epoch,
            state: OutboxState::Queued,
        };
        self.update_slot(scope, |blob, _| {
            if let Some(known) = blob.draft(client_request_id) {
                if known.thread_id != thread_id || known.body != body {
                    return Err(MobileError::Conflict {
                        message: format!(
                            "outbox entry {client_request_id} already holds another message"
                        ),
                    });
                }
                return Ok((false, known.to_public(None)));
            }
            blob.offline_queue.push(entry.clone());
            Ok((true, entry.to_public(None)))
        })
    }

    pub fn outbox_entry_fence(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
    ) -> Result<Option<(u64, u64)>, MobileError> {
        self.read_blob(scope, |blob| {
            blob.draft(client_request_id)
                .map(|entry| (entry.expected_revision, entry.owner_epoch))
        })
    }

    pub fn intent_fence(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
    ) -> Result<Option<(u64, u64)>, MobileError> {
        self.read_blob(scope, |blob| {
            blob.intents
                .get(client_request_id)
                .map(|intent| (intent.expected_revision, intent.owner_epoch))
        })
    }

    pub fn list_offline_queue(
        &self,
        scope: &DeviceScope,
    ) -> Result<Vec<MobileOutboxEntry>, MobileError> {
        self.read_slot(scope, |blob, errors| {
            let public = |entry: &StoredOutboxEntry| {
                entry.to_public(errors.by_request.get(&entry.client_request_id).cloned())
            };
            blob.offline_queue.iter().map(public).collect()
        })
    }

    pub fn remove_offline_queue(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
    ) -> Result<(), MobileError> {
        self.update_blob(scope, |blob| {
            let before = blob.offline_queue.len();
            blob.offline_queue
                .retain(|entry| entry.client_request_id != client_request_id);
            (blob.offline_queue.len() != before, ())
        })
    }

    /// Keeps a message the host refused, with the reason, so no later flush sends it.
    fn refuse_offline_queue(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
        issue_code: String,
    ) -> Result<(), MobileError> {
        self.update_blob(scope, |blob| {
            let entry = blob
                .offline_queue
                .iter_mut()
                .find(|entry| entry.client_request_id == client_request_id);
            let found = entry.is_some();
            if let Some(entry) = entry {
                entry.state = OutboxState::Refused { issue_code };
            }
            (found, ())
        })
    }

    /// Rewrites a queued message's body in place; an error once a send owns, awaits or was refused the request.
    pub fn edit_offline_queue(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
        body: &str,
    ) -> Result<Option<MobileOutboxEntry>, MobileError> {
        if body.trim().is_empty() {
            return Err(MobileError::InvalidArgument {
                message: "message body must not be empty".to_owned(),
            });
        }
        self.update_slot(scope, |blob, claims| {
            ensure_unsent(blob, claims, client_request_id)?;
            Ok(
                match blob
                    .offline_queue
                    .iter_mut()
                    .find(|entry| entry.client_request_id == client_request_id)
                {
                    Some(StoredOutboxEntry {
                        state: OutboxState::Refused { issue_code },
                        ..
                    }) => {
                        return Err(MobileError::Conflict {
                            message: format!(
                                "outbox entry {client_request_id} was refused ({issue_code}); discard it and queue a new message"
                            ),
                        });
                    }
                    Some(entry) => {
                        entry.body = body.to_owned();
                        (true, Some(entry.to_public(None)))
                    }
                    None => (false, None),
                },
            )
        })
    }

    /// Drops a queued message that was never delivered; an error while a send owns or awaits the request.
    pub fn cancel_offline_queue(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
    ) -> Result<bool, MobileError> {
        self.update_slot(scope, |blob, claims| {
            ensure_unsent(blob, claims, client_request_id)?;
            let before = blob.offline_queue.len();
            blob.offline_queue
                .retain(|entry| entry.client_request_id != client_request_id);
            let removed = blob.offline_queue.len() != before;
            Ok((removed, removed))
        })
    }

    /// Requests other than drafts whose outcome was never read, oldest id first.
    pub(crate) fn unresolved_requests(
        &self,
        scope: &DeviceScope,
    ) -> Result<Vec<String>, MobileError> {
        self.read_blob(scope, |blob| {
            let ids = blob.intents.keys();
            ids.filter(|id| blob.draft(id).is_none()).cloned().collect()
        })
    }

    /// Whether a persisted intent for this request still awaits the SDK's reconciliation.
    pub fn has_pending_intent(&self, scope: &DeviceScope, client_request_id: &str) -> bool {
        self.read_blob(scope, |blob| blob.intents.contains_key(client_request_id))
            .unwrap_or(false)
    }

    /// Forgets one request everywhere this scope kept it, in a single write: its queued message and its
    /// persisted intent share a `client_request_id`, and half a discard would resurrect it.
    pub fn discard_request(
        &self,
        scope: &DeviceScope,
        client_request_id: &str,
    ) -> Result<bool, MobileError> {
        self.update_blob(scope, |blob| {
            let queued = blob.offline_queue.len();
            blob.offline_queue
                .retain(|entry| entry.client_request_id != client_request_id);
            let intent = blob.intents.remove(client_request_id).is_some();
            let found = blob.offline_queue.len() != queued || intent;
            (found, found)
        })
    }

    pub fn offline_pending_count(&self, scope: &DeviceScope) -> usize {
        self.read_blob(scope, |blob| blob.offline_queue.len())
            .unwrap_or(0)
    }
}

// Mobile has no first-run setup, so its blob has no room for `setup_skipped`: it reads false and writes are ignored.
impl DeviceStorage for MobileDeviceStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        let result = self
            .read_blob(&scope, ScopedBlob::to_local_state)
            .map_err(|e| ClientError::DeviceStorage(e.to_string()));
        Box::pin(async move { result })
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        let result = self
            .update_slot(&batch.scope, |blob, claims| {
                let dirty = !batch.put_cursors.is_empty()
                    || !batch.put_intents.is_empty()
                    || !batch.remove_intents.is_empty();
                for cursor in batch.put_cursors {
                    blob.cursors.insert(
                        cursor.interest_id.clone(),
                        StoredCursor {
                            interest_id: cursor.interest_id,
                            stream_epoch: cursor.stream_epoch,
                            cursor: cursor.cursor,
                        },
                    );
                }
                for intent in batch.put_intents {
                    let (expected_revision, owner_epoch) =
                        extract_intent_fence(&intent.method, &intent.payload);
                    blob.intents.insert(
                        intent.client_request_id.clone(),
                        StoredIntent {
                            client_request_id: intent.client_request_id,
                            method: intent.method,
                            payload: intent.payload,
                            expected_revision,
                            owner_epoch,
                        },
                    );
                }
                for id in batch.remove_intents {
                    // A cleared intent retires its queued message in the same write, unless a flush owns it.
                    if blob.intents.remove(&id).is_some() && !claims.contains(&id) {
                        blob.offline_queue
                            .retain(|entry| entry.client_request_id != id);
                    }
                }
                Ok((dirty, ()))
            })
            .map_err(|e| ClientError::DeviceStorage(e.to_string()));
        Box::pin(async move { result })
    }
}

fn extract_intent_fence(method: &str, payload: &[u8]) -> (u64, u64) {
    let Some(command) = Command::decode(method, payload) else {
        return (0, 0);
    };
    let Some(meta) = command.meta() else {
        return (0, 0);
    };
    let owner_epoch = meta.target.as_ref().map_or(0, |target| target.owner_epoch);
    (meta.expected_revision, owner_epoch)
}

/// Atomically writes `bytes` to `path` via a `0600` temp file, `sync_all`, rename, and parent dir sync.
pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<(), MobileError> {
    let parent = path.parent().ok_or_else(|| MobileError::Storage {
        message: format!("path {} has no parent directory", path.display()),
    })?;
    let tmp = parent.join(format!(".tmp-{}.json", Uuid::now_v7()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&tmp)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()));
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        return Err(MobileError::Storage {
            message: format!("write {}: {error}", tmp.display()),
        });
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(MobileError::Storage {
            message: format!("rename to {}: {error}", path.display()),
        });
    }
    #[cfg(unix)]
    {
        if let Err(error) = fs::File::open(parent).and_then(|dir| dir.sync_all()) {
            return Err(MobileError::Storage {
                message: format!("sync dir {}: {error}", parent.display()),
            });
        }
    }
    Ok(())
}

fn ensure_unsent(
    blob: &ScopedBlob,
    claims: &Claims,
    client_request_id: &str,
) -> Result<(), MobileError> {
    if claims.contains(client_request_id) {
        return Err(MobileError::Conflict {
            message: format!("outbox entry {client_request_id} is being sent"),
        });
    }
    if blob.intents.contains_key(client_request_id) {
        return Err(MobileError::Conflict {
            message: format!("outbox entry {client_request_id} awaits send reconciliation"),
        });
    }
    Ok(())
}

/// Exclusive ownership of one queued entry for a send; dropping it without `settle` leaves the entry queued.
pub(crate) struct OutboxClaim {
    storage: Arc<MobileDeviceStorage>,
    scope: DeviceScope,
    entry: StoredOutboxEntry,
}

impl OutboxClaim {
    /// Claims the entry's latest row, or `None` when it is gone, refused or owned by another flush.
    pub(crate) fn take(
        storage: &Arc<MobileDeviceStorage>,
        scope: &DeviceScope,
        client_request_id: &str,
    ) -> Result<Option<Self>, MobileError> {
        let entry = storage.update_slot(scope, |blob, claims| {
            if claims.contains(client_request_id) {
                return Ok((false, None));
            }
            let entry = blob
                .draft(client_request_id)
                .filter(|entry| entry.state == OutboxState::Queued)
                .cloned();
            if entry.is_some() {
                claims.insert(client_request_id.to_owned());
            }
            Ok((false, entry))
        })?;
        Ok(entry.map(|entry| Self {
            storage: storage.clone(),
            scope: scope.clone(),
            entry,
        }))
    }

    pub(crate) fn entry(&self) -> &StoredOutboxEntry {
        &self.entry
    }

    /// Records the host's receipt, then releases the claim: a taken message leaves the queue, a refused one stays visible.
    pub(crate) fn settle(self, receipt: &MobileReceipt) -> Result<(), MobileError> {
        let id = &self.entry.client_request_id;
        self.storage.note_send_error(&self.scope, id, None);
        match receipt.phase {
            MobileReceiptPhase::Accepted | MobileReceiptPhase::Completed => {
                self.storage.remove_offline_queue(&self.scope, id)
            }
            MobileReceiptPhase::Rejected | MobileReceiptPhase::Failed => {
                let issue_code = receipt
                    .issue_code
                    .clone()
                    .unwrap_or_else(|| format!("{:?}", receipt.phase));
                self.storage
                    .refuse_offline_queue(&self.scope, id, issue_code)
            }
            MobileReceiptPhase::PendingOffline => Err(MobileError::Internal {
                message: format!("outbox entry {id} settled by a receipt no host issued"),
            }),
        }
    }
}

impl Drop for OutboxClaim {
    fn drop(&mut self) {
        let id = &self.entry.client_request_id;
        self.storage
            .scope_lock(&self.scope)
            .lock()
            .claims
            .remove(id);
    }
}

pub fn reject_offline_action(action: &str) -> MobileError {
    MobileError::OfflineActionForbidden {
        action: action.to_owned(),
    }
}

fn sanitize(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use akort_client::v1;

    use super::*;

    fn test_scope() -> DeviceScope {
        DeviceScope {
            environment_id: "env-local".to_owned(),
            principal_id: "principal-1".to_owned(),
            device_id: "device-1".to_owned(),
        }
    }

    #[test]
    fn atomic_outbox_persists_fences_and_enforces_0600_permissions() {
        let dir = std::env::temp_dir().join(format!("akort-outbox-atomic-{}", Uuid::now_v7()));
        let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
        let scope = test_scope();

        let entry = storage
            .enqueue_offline_queue_fenced(&scope, "thread-1", "fenced message", 7, 3)
            .unwrap();
        assert_eq!(
            storage
                .outbox_entry_fence(&scope, &entry.client_request_id)
                .unwrap(),
            Some((7, 3))
        );

        let cmd = Command::Send(v1::SendRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "req-fenced-1".to_owned(),
                target: Some(v1::Target {
                    environment_id: scope.environment_id.clone(),
                    thread_id: Some("thread-1".to_owned()),
                    owner_epoch: 11,
                    ..Default::default()
                }),
                expected_revision: 19,
                device_id: scope.device_id.clone(),
            }),
            delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
            ..Default::default()
        });
        let mut batch = LocalBatch::new(scope.clone());
        batch.put_intents.push(PendingIntent {
            client_request_id: "req-fenced-1".to_owned(),
            method: cmd.method().to_owned(),
            payload: cmd.encode(),
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(storage.commit(batch)).unwrap();

        let path = MobileDeviceStorage::scope_file(&dir, &scope);
        let raw_json = fs::read_to_string(&path).unwrap();
        assert!(raw_json.contains("\"expected_revision\":7"));
        assert!(raw_json.contains("\"owner_epoch\":3"));
        assert!(raw_json.contains("\"expected_revision\":19"));
        assert!(raw_json.contains("\"owner_epoch\":11"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let entries: Vec<_> = fs::read_dir(&dir).unwrap().map(Result::unwrap).collect();
            assert_eq!(entries.len(), 1, "no temporary files left behind");
            let mode = entries[0].metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
        assert_eq!(
            reloaded
                .outbox_entry_fence(&scope, &entry.client_request_id)
                .unwrap(),
            Some((7, 3))
        );
        assert_eq!(
            reloaded.intent_fence(&scope, "req-fenced-1").unwrap(),
            Some((19, 11))
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_entry_stays_after_a_restart_and_can_only_be_discarded() {
        let dir = std::env::temp_dir().join(format!("akort-outbox-refused-{}", Uuid::now_v7()));
        let storage = Arc::new(MobileDeviceStorage::file_backed(dir.clone()).unwrap());
        let scope = test_scope();
        let id = storage
            .enqueue_offline_queue_fenced(&scope, "thread-1", "keep me", 0, 3)
            .unwrap()
            .client_request_id;
        OutboxClaim::take(&storage, &scope, &id)
            .unwrap()
            .expect("a queued entry can be claimed")
            .settle(&MobileReceipt {
                client_request_id: id.clone(),
                phase: MobileReceiptPhase::Rejected,
                revision: 4,
                result_id: None,
                issue_code: Some("RevisionConflict".to_owned()),
            })
            .unwrap();

        let reopened = Arc::new(MobileDeviceStorage::file_backed(dir.clone()).unwrap());
        let rows = reopened.list_offline_queue(&scope).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].body.as_str(), rows[0].refused_code.as_deref()),
            ("keep me", Some("RevisionConflict"))
        );
        assert!(
            OutboxClaim::take(&reopened, &scope, &id).unwrap().is_none(),
            "no flush may send it again"
        );
        assert!(matches!(
            reopened.edit_offline_queue(&scope, &id, "changed"),
            Err(MobileError::Conflict { .. })
        ));
        assert!(reopened.cancel_offline_queue(&scope, &id).unwrap());
        assert!(reopened.list_offline_queue(&scope).unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn an_outbox_that_cannot_be_read_is_an_error_not_an_empty_queue() {
        let dir = std::env::temp_dir().join(format!("akort-outbox-loop-{}", Uuid::now_v7()));
        let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
        let scope = test_scope();
        assert!(storage.list_offline_queue(&scope).unwrap().is_empty());

        let path = MobileDeviceStorage::scope_file(&dir, &scope);
        std::os::unix::fs::symlink(&path, &path).unwrap();
        let reopened = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
        assert!(matches!(
            reopened.list_offline_queue(&scope),
            Err(MobileError::Storage { .. })
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn outbox_json_missing_a_fence_or_state_is_refused_and_left_untouched() {
        let dir = std::env::temp_dir().join(format!("akort-outbox-unfenced-{}", Uuid::now_v7()));
        fs::create_dir_all(&dir).unwrap();
        let scope = test_scope();
        let path = MobileDeviceStorage::scope_file(&dir, &scope);
        let complete = serde_json::json!({
            "cursors": {},
            "intents": {
                "intent-1": {
                    "client_request_id": "intent-1",
                    "method": "send",
                    "payload": [1, 2, 3],
                    "expected_revision": 19,
                    "owner_epoch": 11
                }
            },
            "offline_queue": [{
                "client_request_id": "req-1",
                "thread_id": "thread-1",
                "body": "queued body",
                "created_at_ms": 123,
                "environment_id": "env-local",
                "device_id": "device-1",
                "expected_revision": 7,
                "owner_epoch": 3,
                "state": "Queued"
            }]
        });
        fs::write(&path, serde_json::to_vec(&complete).unwrap()).unwrap();
        let storage = MobileDeviceStorage::file_backed(dir.clone()).unwrap();
        assert_eq!(storage.list_offline_queue(&scope).unwrap().len(), 1);

        for (entry, fields) in [
            (
                "/intents/intent-1",
                &["expected_revision", "owner_epoch"][..],
            ),
            (
                "/offline_queue/0",
                &["expected_revision", "owner_epoch", "state"][..],
            ),
        ] {
            for &field in fields {
                let mut partial = complete.clone();
                partial
                    .pointer_mut(entry)
                    .and_then(serde_json::Value::as_object_mut)
                    .and_then(|object| object.remove(field))
                    .expect("field was present");
                let bytes = serde_json::to_vec(&partial).unwrap();
                fs::write(&path, &bytes).unwrap();
                let storage = Arc::new(MobileDeviceStorage::file_backed(dir.clone()).unwrap());
                for refused in [
                    storage.list_offline_queue(&scope).map(drop),
                    storage
                        .enqueue_offline_queue_fenced(&scope, "thread-1", "new", 1, 1)
                        .map(drop),
                    crate::session::MobileSession::connect_backend_with(
                        akort_client::BackendMode::Shadow,
                        None,
                        scope.environment_id.clone(),
                        scope.principal_id.clone(),
                        scope.device_id.clone(),
                        storage.clone(),
                    )
                    .map(drop),
                ] {
                    assert!(
                        matches!(&refused, Err(MobileError::Storage { message }) if message.contains(field)),
                        "{entry} without {field}: {refused:?}"
                    );
                }
                assert_eq!(fs::read(&path).unwrap(), bytes);
            }
        }
        let _ = fs::remove_dir_all(dir);
    }
}
