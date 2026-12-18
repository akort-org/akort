use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_client::{
    AppliedCursor, ClientError, DeviceScope, DeviceStorage, LocalBatch, LocalState, PendingIntent,
    Rpc,
};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::records::{MobileError, MobileOutboxEntry};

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
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ScopedBlob {
    cursors: BTreeMap<String, StoredCursor>,
    intents: BTreeMap<String, StoredIntent>,
    offline_queue: Vec<MobileOutboxEntry>,
}

impl ScopedBlob {
    fn to_local_state(&self) -> LocalState {
        LocalState {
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
    claims: BTreeMap<String, ClaimKind>,
}

/// Why a flush holds a queued entry; both kinds refuse edit and cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimKind {
    /// Held across `restore_outbox`: a settled intent retires the row in the same write.
    Reconciling,
    /// Held across `submit`: the flush settles the row itself, so a definitive rejection keeps it.
    Submitting,
}

type Claims = BTreeMap<String, ClaimKind>;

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

    fn scope_file(dir: &Path, scope: &DeviceScope) -> PathBuf {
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
        if !path.exists() {
            return Ok(ScopedBlob::default());
        }
        let raw = fs::read(&path).map_err(|e| MobileError::Storage {
            message: format!("read {}: {e}", path.display()),
        })?;
        serde_json::from_slice(&raw).map_err(|e| MobileError::Storage {
            message: format!("decode {}: {e}", path.display()),
        })
    }

    fn read_blob<T>(
        &self,
        scope: &DeviceScope,
        f: impl FnOnce(&ScopedBlob) -> T,
    ) -> Result<T, MobileError> {
        let lock = self.scope_lock(scope);
        let mut slot = lock.lock();
        if slot.blob.is_none() {
            slot.blob = Some(self.read_scope_from_disk(scope)?);
        }
        let blob = slot.blob.as_ref().ok_or_else(|| MobileError::Internal {
            message: "scope slot unexpectedly empty".to_owned(),
        })?;
        Ok(f(blob))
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
        let tmp = dir.join(format!(".tmp-{}.json", Uuid::now_v7()));
        let encoded = serde_json::to_vec(blob).map_err(|e| MobileError::Storage {
            message: format!("encode outbox: {e}"),
        })?;
        if let Err(e) = fs::write(&tmp, encoded) {
            let _ = fs::remove_file(&tmp);
            return Err(MobileError::Storage {
                message: format!("write {}: {e}", tmp.display()),
            });
        }
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(MobileError::Storage {
                message: format!("rename to {}: {e}", path.display()),
            });
        }
        Ok(())
    }

    pub fn enqueue_offline_queue(
        &self,
        scope: &DeviceScope,
        thread_id: &str,
        body: &str,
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
        let entry = MobileOutboxEntry {
            client_request_id: Uuid::now_v7().to_string(),
            thread_id: thread_id.to_owned(),
            body: body.to_owned(),
            created_at_ms: Utc::now().timestamp_millis(),
            environment_id: scope.environment_id.clone(),
            device_id: scope.device_id.clone(),
        };
        self.update_blob(scope, |blob| {
            blob.offline_queue.push(entry.clone());
            (true, entry)
        })
    }

    pub fn list_offline_queue(
        &self,
        scope: &DeviceScope,
    ) -> Result<Vec<MobileOutboxEntry>, MobileError> {
        self.read_blob(scope, |blob| blob.offline_queue.clone())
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

    /// Rewrites a queued message's body in place; refused while a send owns or awaits the request.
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
                    Some(entry) => {
                        entry.body = body.to_owned();
                        (true, Some(entry.clone()))
                    }
                    None => (false, None),
                },
            )
        })
    }

    /// Drops a queued message that was never sent; refused while a send owns or awaits the request.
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

    /// Queued messages whose earlier send left a persisted intent for the SDK to reconcile.
    pub fn queued_with_intents(&self, scope: &DeviceScope) -> Result<Vec<String>, MobileError> {
        self.read_blob(scope, |blob| {
            blob.offline_queue
                .iter()
                .filter(|entry| blob.intents.contains_key(&entry.client_request_id))
                .map(|entry| entry.client_request_id.clone())
                .collect()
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
                    blob.intents.insert(
                        intent.client_request_id.clone(),
                        StoredIntent {
                            client_request_id: intent.client_request_id,
                            method: intent.method,
                            payload: intent.payload,
                        },
                    );
                }
                for id in batch.remove_intents {
                    // A cleared intent retires its queued message in the same write, unless a submit owns it.
                    if blob.intents.remove(&id).is_some()
                        && claims.get(&id) != Some(&ClaimKind::Submitting)
                    {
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

fn ensure_unsent(
    blob: &ScopedBlob,
    claims: &Claims,
    client_request_id: &str,
) -> Result<(), MobileError> {
    if claims.contains_key(client_request_id) {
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

/// Exclusive ownership of one queued entry for a send; dropping it without `complete` leaves the entry queued.
pub(crate) struct OutboxClaim {
    storage: Arc<MobileDeviceStorage>,
    scope: DeviceScope,
    entry: MobileOutboxEntry,
}

impl OutboxClaim {
    /// Claims the entry's latest row, or `None` when it is gone or another flush already owns it.
    pub(crate) fn take(
        storage: &Arc<MobileDeviceStorage>,
        scope: &DeviceScope,
        client_request_id: &str,
        kind: ClaimKind,
    ) -> Result<Option<Self>, MobileError> {
        let entry = storage.update_slot(scope, |blob, claims| {
            if claims.contains_key(client_request_id) {
                return Ok((false, None));
            }
            let entry = blob
                .offline_queue
                .iter()
                .find(|entry| entry.client_request_id == client_request_id)
                .cloned();
            if entry.is_some() {
                claims.insert(client_request_id.to_owned(), kind);
            }
            Ok((false, entry))
        })?;
        Ok(entry.map(|entry| Self {
            storage: storage.clone(),
            scope: scope.clone(),
            entry,
        }))
    }

    pub(crate) fn entry(&self) -> &MobileOutboxEntry {
        &self.entry
    }

    /// The send settled with a receipt: drop the queued row, then release the claim.
    pub(crate) fn complete(self) -> Result<(), MobileError> {
        self.storage
            .remove_offline_queue(&self.scope, &self.entry.client_request_id)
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
