//! Atomic file-backed `DeviceStorage` (`$STATE_DIR/desktop-device.json`) and private `bridge.token` file helpers.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use akort_client::{
    AppliedCursor, ClientError, DeviceScope, DeviceStorage, LocalBatch, LocalState, PendingIntent,
    Rpc,
};

use crate::handoff::fsutil::{
    atomic_write, open_regular_nofollow, read_bounded, reject_if_symlink,
};
use crate::handoff::json::{Value, escape_string, parse as parse_json};
use crate::supervisor::SESSION_TOKEN_FILE;

pub const DEVICE_STORAGE_FILE: &str = "desktop-device.json";
pub const BRIDGE_TOKEN_FILE: &str = "bridge.token";
pub const BRIDGE_TOKEN_PREFIX: &str = "akort-bridge:";

const STORAGE_SCHEMA_VERSION: u32 = 2;
/// Settled request ids whose first use is remembered, as on mobile; the oldest go first.
const MAX_SETTLED_IDENTITIES: usize = 1024;
const MAX_STORAGE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BRIDGE_TOKEN_BYTES: u64 = 4096;

type PersistedScopes = BTreeMap<DeviceScope, LocalState>;

/// Ensures `dir` exists as a real non-symlink directory, using mode `0700` on Unix when creating it.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err("storage directory path must not be empty".to_owned());
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("{} is a symlink", dir.display()));
        }
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => return Err(format!("{} is not a directory", dir.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(format!("cannot inspect {}: {err}", dir.display())),
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!("{} is a symlink", dir.display())),
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(format!("{} is not a directory", dir.display())),
        Err(err) => Err(format!("cannot inspect {}: {err}", dir.display())),
    }
}

/// Atomically writes `bytes` to `target` with `0600` perms, `sync_all`, rename, and parent dir `sync_all`.
pub fn write_private_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("{} has no parent directory", target.display()))?;
    ensure_private_dir(parent)?;
    reject_if_symlink(target)?;
    atomic_write(target, bytes)
}

/// Validates a `bridge.token` payload matching `akort_browser_host::ipc::BridgeCredential::parse`.
pub fn validate_bridge_token(raw: &str) -> Result<(String, String), String> {
    let bearer = raw.trim();
    let malformed =
        || format!("not a bridge token (expected {BRIDGE_TOKEN_PREFIX}<token_id>:<hex>)");
    let (token_id, secret) = bearer
        .strip_prefix(BRIDGE_TOKEN_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .ok_or_else(malformed)?;
    let token_id_ok = !token_id.is_empty()
        && !token_id
            .chars()
            .any(|c| c == ':' || c.is_whitespace() || c.is_control());
    let secret_ok = !secret.is_empty() && secret.bytes().all(|b| b.is_ascii_hexdigit());
    if !token_id_ok || !secret_ok {
        return Err(malformed());
    }
    Ok((token_id.to_owned(), bearer.to_owned()))
}

/// Lexical check for `--output` in CLI parsing; refuses empty paths and the owner `session.token`.
pub fn validate_bridge_token_output_path_lexical(path: &Path) -> Result<(), String> {
    match path.file_name() {
        None => Err(format!("{}: not a token file path", path.display())),
        Some(name) if name == SESSION_TOKEN_FILE => Err(format!(
            "{} is the owner session token; bridge tokens must not overwrite it",
            path.display()
        )),
        Some(_) => Ok(()),
    }
}

/// Validates a destination path for `bridge.token`, refusing `session.token` and symlinks.
pub fn validate_bridge_token_output_path(path: &Path) -> Result<(), String> {
    validate_bridge_token_output_path_lexical(path)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        reject_if_symlink(parent)?;
    }
    reject_if_symlink(path)
}

/// Reads and validates an existing `bridge.token` regular file, refusing symlinks.
pub fn read_verified_bridge_token(path: &Path) -> Result<(String, String), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        reject_if_symlink(parent)?;
    }
    let file = open_regular_nofollow(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let raw = read_bounded(file, MAX_BRIDGE_TOKEN_BYTES)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| format!("{}: bridge token is not UTF-8", path.display()))?;
    validate_bridge_token(text).map_err(|why| format!("{}: {why}", path.display()))
}

/// True iff `<state_dir>/bridge.token` exists as a regular file containing a valid bridge token.
pub fn has_valid_bridge_token(state_dir: &Path) -> bool {
    read_verified_bridge_token(&state_dir.join(BRIDGE_TOKEN_FILE)).is_ok()
}

/// Verifies `source` holds `expected_token_id` and atomically mirrors it to `destination` when distinct.
pub fn mirror_bridge_token(
    source: &Path,
    destination: &Path,
    expected_token_id: &str,
) -> Result<(), String> {
    validate_bridge_token_output_path(destination)?;
    let (actual_id, bearer) = read_verified_bridge_token(source)?;
    if actual_id != expected_token_id {
        return Err(format!(
            "{} holds token `{actual_id}`, expected `{expected_token_id}`",
            source.display()
        ));
    }
    if source != destination {
        write_private_atomic(destination, bearer.as_bytes())?;
    }
    Ok(())
}

/// Durable atomic JSON file-backed `DeviceStorage` scoped by `(environment_id, principal_id, device_id)`.
#[derive(Debug, Clone)]
pub struct FileDeviceStorage {
    path: PathBuf,
    state: Arc<Mutex<Option<PersistedScopes>>>,
}

impl FileDeviceStorage {
    pub fn in_state_dir(state_dir: &Path) -> Result<Self, String> {
        Self::at_path(state_dir.join(DEVICE_STORAGE_FILE))
    }

    pub fn at_path(path: PathBuf) -> Result<Self, String> {
        if path.file_name().is_none() {
            return Err(format!("{} has no file name", path.display()));
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
        ensure_private_dir(parent)?;
        reject_if_symlink(&path)?;
        Ok(Self {
            path,
            state: Arc::new(Mutex::new(None)),
        })
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_from_disk(&self) -> Result<PersistedScopes, ClientError> {
        let storage_err = |msg: String| ClientError::DeviceStorage(msg);
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            reject_if_symlink(parent).map_err(storage_err)?;
        }
        let file = match open_regular_nofollow(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(err) => {
                return Err(ClientError::DeviceStorage(format!(
                    "open {}: {err}",
                    self.path.display()
                )));
            }
        };
        let raw = read_bounded(file, MAX_STORAGE_BYTES).map_err(|err| {
            ClientError::DeviceStorage(format!("read {}: {err}", self.path.display()))
        })?;
        decode_scopes(&raw).map_err(|err| {
            ClientError::DeviceStorage(format!("decode {}: {err}", self.path.display()))
        })
    }

    fn load_sync(&self, scope: &DeviceScope) -> Result<LocalState, ClientError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| ClientError::DeviceStorage("device storage lock poisoned".to_owned()))?;
        if guard.is_none() {
            *guard = Some(self.load_from_disk()?);
        }
        Ok(guard
            .as_ref()
            .and_then(|scopes| scopes.get(scope))
            .cloned()
            .unwrap_or_default())
    }

    fn commit_sync(&self, batch: LocalBatch) -> Result<(), ClientError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| ClientError::DeviceStorage("device storage lock poisoned".to_owned()))?;
        if guard.is_none() {
            *guard = Some(self.load_from_disk()?);
        }
        let mut next = guard.as_ref().cloned().unwrap_or_default();
        let changed = apply_batch(&mut next, batch);
        if changed {
            let encoded = encode_scopes(&next);
            write_private_atomic(&self.path, &encoded).map_err(ClientError::DeviceStorage)?;
        }
        *guard = Some(next);
        Ok(())
    }
}

impl DeviceStorage for FileDeviceStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        let storage = self.clone();
        Box::pin(async move { run_blocking(move || storage.load_sync(&scope)).await })
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        let storage = self.clone();
        Box::pin(async move { run_blocking(move || storage.commit_sync(batch)).await })
    }
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ClientError> + Send + 'static,
) -> Result<T, ClientError> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle
            .spawn_blocking(work)
            .await
            .map_err(|err| ClientError::DeviceStorage(format!("storage task failed: {err}")))?,
        Err(_) => work(),
    }
}

fn apply_batch(scopes: &mut PersistedScopes, batch: LocalBatch) -> bool {
    let mut changed = false;
    let scope = batch.scope;
    let entry = scopes.entry(scope.clone()).or_default();
    for cursor in batch.put_cursors {
        if entry.cursors.get(&cursor.interest_id) != Some(&cursor) {
            entry.cursors.insert(cursor.interest_id.clone(), cursor);
            changed = true;
        }
    }
    for intent in batch.put_intents {
        if entry.intents.get(&intent.client_request_id) != Some(&intent) {
            entry
                .intents
                .insert(intent.client_request_id.clone(), intent);
            changed = true;
        }
    }
    for (id, identity) in batch.put_identities {
        changed |= entry.identities.get(&id) != Some(&identity);
        entry.identities.insert(id, identity);
    }
    for id in batch.remove_intents {
        changed |= entry.intents.remove(&id).is_some();
        // Without a receipt the host never took it, so the id is free again.
        if !batch.settled.iter().any(|r| r.client_request_id == id) {
            changed |= entry.identities.remove(&id).is_some();
        }
    }
    changed |= drop_oldest_identities(entry);
    if let Some(skipped) = batch.setup_skipped {
        changed |= entry.setup_skipped != skipped;
        entry.setup_skipped = skipped;
    }
    if *entry == LocalState::default() {
        scopes.remove(&scope);
    }
    changed
}

fn drop_oldest_identities(state: &mut LocalState) -> bool {
    let intents = &state.intents;
    let ids = state.identities.keys();
    let settled: Vec<String> = ids
        .filter(|id| !intents.contains_key(*id))
        .cloned()
        .collect();
    let excess = settled.len().saturating_sub(MAX_SETTLED_IDENTITIES);
    for id in &settled[..excess] {
        state.identities.remove(id);
    }
    excess > 0
}

fn encode_scopes(scopes: &PersistedScopes) -> Vec<u8> {
    let mut out = String::from("{\"schema_version\":");
    out.push_str(&STORAGE_SCHEMA_VERSION.to_string());
    out.push_str(",\"scopes\":[");
    for (scope_idx, (scope, state)) in scopes.iter().enumerate() {
        if scope_idx > 0 {
            out.push(',');
        }
        out.push_str("{\"environment_id\":");
        out.push_str(&escape_string(&scope.environment_id));
        out.push_str(",\"principal_id\":");
        out.push_str(&escape_string(&scope.principal_id));
        out.push_str(",\"device_id\":");
        out.push_str(&escape_string(&scope.device_id));
        out.push_str(",\"cursors\":[");
        for (cursor_idx, cursor) in state.cursors.values().enumerate() {
            if cursor_idx > 0 {
                out.push(',');
            }
            out.push_str("{\"interest_id\":");
            out.push_str(&escape_string(&cursor.interest_id));
            out.push_str(",\"stream_epoch\":");
            out.push_str(&escape_string(&cursor.stream_epoch));
            out.push_str(",\"cursor\":");
            out.push_str(&cursor.cursor.to_string());
            out.push('}');
        }
        out.push_str("],\"intents\":[");
        for (intent_idx, intent) in state.intents.values().enumerate() {
            if intent_idx > 0 {
                out.push(',');
            }
            out.push_str("{\"client_request_id\":");
            out.push_str(&escape_string(&intent.client_request_id));
            out.push_str(",\"method\":");
            out.push_str(&escape_string(&intent.method));
            out.push_str(",\"payload_hex\":");
            out.push_str(&escape_string(&encode_hex(&intent.payload)));
            out.push('}');
        }
        out.push_str("],\"identities\":[");
        for (identity_idx, (client_request_id, identity)) in state.identities.iter().enumerate() {
            if identity_idx > 0 {
                out.push(',');
            }
            out.push_str("{\"client_request_id\":");
            out.push_str(&escape_string(client_request_id));
            out.push_str(",\"identity\":");
            out.push_str(&escape_string(identity));
            out.push('}');
        }
        out.push(']');
        if state.setup_skipped {
            out.push_str(",\"setup_skipped\":true");
        }
        out.push('}');
    }
    out.push_str("]}\n");
    out.into_bytes()
}

fn decode_scopes(raw: &[u8]) -> Result<PersistedScopes, String> {
    let mut root = take_object(parse_json(raw)?, "device storage")?;
    let version: u32 = take_u32(&mut root, "schema_version")?;
    if version != STORAGE_SCHEMA_VERSION {
        return Err(format!("unsupported schema_version `{version}`"));
    }
    let scope_values = take_array(&mut root, "scopes")?;
    let mut scopes = BTreeMap::new();
    for item in scope_values {
        let mut obj = take_object(item, "scope entry")?;
        let scope = DeviceScope {
            environment_id: take_string(&mut obj, "environment_id")?,
            principal_id: take_string(&mut obj, "principal_id")?,
            device_id: take_string(&mut obj, "device_id")?,
        };
        let mut state = LocalState {
            setup_skipped: take_optional_bool(&mut obj, "setup_skipped")?,
            ..LocalState::default()
        };
        for cursor_val in take_array(&mut obj, "cursors")? {
            let mut c = take_object(cursor_val, "cursor entry")?;
            let interest_id = take_nonempty_string(&mut c, "interest_id")?;
            let stream_epoch = take_string(&mut c, "stream_epoch")?;
            let cursor = take_u64(&mut c, "cursor")?;
            if state
                .cursors
                .insert(
                    interest_id.clone(),
                    AppliedCursor {
                        interest_id: interest_id.clone(),
                        stream_epoch,
                        cursor,
                    },
                )
                .is_some()
            {
                return Err(format!("duplicate cursor `{interest_id}`"));
            }
        }
        for intent_val in take_array(&mut obj, "intents")? {
            let mut i = take_object(intent_val, "intent entry")?;
            let client_request_id = take_nonempty_string(&mut i, "client_request_id")?;
            let method = take_nonempty_string(&mut i, "method")?;
            let payload_hex = take_string(&mut i, "payload_hex")?;
            let payload = decode_hex(&payload_hex)?;
            if state
                .intents
                .insert(
                    client_request_id.clone(),
                    PendingIntent {
                        client_request_id: client_request_id.clone(),
                        method,
                        payload,
                    },
                )
                .is_some()
            {
                return Err(format!("duplicate intent `{client_request_id}`"));
            }
        }
        for identity_val in take_array(&mut obj, "identities")? {
            let mut i = take_object(identity_val, "identity entry")?;
            let client_request_id = take_nonempty_string(&mut i, "client_request_id")?;
            let identity = take_string(&mut i, "identity")?;
            if state
                .identities
                .insert(client_request_id.clone(), identity)
                .is_some()
            {
                return Err(format!("duplicate identity `{client_request_id}`"));
            }
        }
        if scopes.insert(scope, state).is_some() {
            return Err("duplicate scope entry".to_owned());
        }
    }
    Ok(scopes)
}

fn take_object(value: Value, what: &str) -> Result<Vec<(String, Value)>, String> {
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(format!("{what} is not a JSON object")),
    }
}

fn take_field(fields: &mut Vec<(String, Value)>, key: &str) -> Result<Value, String> {
    let at = fields
        .iter()
        .position(|(k, _)| k == key)
        .ok_or_else(|| format!("missing field `{key}`"))?;
    Ok(fields.remove(at).1)
}

fn take_string(fields: &mut Vec<(String, Value)>, key: &str) -> Result<String, String> {
    match take_field(fields, key)? {
        Value::String(s) => Ok(s),
        _ => Err(format!("field `{key}` is not a string")),
    }
}

fn take_nonempty_string(fields: &mut Vec<(String, Value)>, key: &str) -> Result<String, String> {
    let value = take_string(fields, key)?;
    if value.is_empty() {
        return Err(format!("field `{key}` must not be empty"));
    }
    Ok(value)
}

fn take_array(fields: &mut Vec<(String, Value)>, key: &str) -> Result<Vec<Value>, String> {
    match take_field(fields, key)? {
        Value::Array(items) => Ok(items),
        _ => Err(format!("field `{key}` is not an array")),
    }
}

/// Files written before the field existed read as `false`.
fn take_optional_bool(fields: &mut Vec<(String, Value)>, key: &str) -> Result<bool, String> {
    if !fields.iter().any(|(k, _)| k == key) {
        return Ok(false);
    }
    match take_field(fields, key)? {
        Value::Bool(value) => Ok(value),
        _ => Err(format!("field `{key}` is not a boolean")),
    }
}

fn take_u32(fields: &mut Vec<(String, Value)>, key: &str) -> Result<u32, String> {
    match take_field(fields, key)? {
        Value::Number(n) if !n.contains(['.', 'e', 'E', '-']) => n
            .parse::<u32>()
            .map_err(|_| format!("field `{key}` is out of range")),
        _ => Err(format!("field `{key}` is not an unsigned integer")),
    }
}

fn take_u64(fields: &mut Vec<(String, Value)>, key: &str) -> Result<u64, String> {
    match take_field(fields, key)? {
        Value::Number(n) if !n.contains(['.', 'e', 'E', '-']) => n
            .parse::<u64>()
            .map_err(|_| format!("field `{key}` is out of range")),
        _ => Err(format!("field `{key}` is not an unsigned integer")),
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(raw: &str) -> Result<Vec<u8>, String> {
    let bytes = raw.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("payload_hex has odd length".to_owned());
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err("payload_hex contains non-hex character".to_owned()),
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &[hi, lo] in bytes.as_chunks::<2>().0 {
        out.push((nibble(hi)? << 4) | nibble(lo)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use akort_client::{AkortStore, BackendMode, ScenarioInput, connect, v1};

    use super::*;
    use crate::handoff::tests::TempDir;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn scope(env: &str, device: &str) -> DeviceScope {
        DeviceScope {
            environment_id: env.to_owned(),
            principal_id: "owner".to_owned(),
            device_id: device.to_owned(),
        }
    }

    #[test]
    fn round_trips_cursors_and_intents_across_reopen() {
        let dir = TempDir::new("storage-roundtrip");
        let s1 = scope("env-local", "desktop-1");
        let s2 = scope("env-studio", "desktop-1");
        let payload: Vec<u8> = (0u8..=255).collect();

        let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        assert_eq!(storage.path(), dir.path().join(DEVICE_STORAGE_FILE));
        assert_eq!(
            block_on(storage.load(s1.clone())).unwrap(),
            LocalState::default()
        );

        let mut b1 = LocalBatch::new(s1.clone());
        b1.put_cursors.push(AppliedCursor {
            interest_id: "env".to_owned(),
            stream_epoch: "epoch-7".to_owned(),
            cursor: 42,
        });
        b1.put_intents.push(PendingIntent {
            client_request_id: "req-1".to_owned(),
            method: "send".to_owned(),
            payload: payload.clone(),
        });
        block_on(storage.commit(b1)).unwrap();

        let mut b2 = LocalBatch::new(s2.clone());
        b2.put_cursors.push(AppliedCursor {
            interest_id: "mission-1".to_owned(),
            stream_epoch: "epoch-2".to_owned(),
            cursor: 9,
        });
        block_on(storage.commit(b2)).unwrap();
        drop(storage);

        let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let loaded1 = block_on(reopened.load(s1.clone())).unwrap();
        assert_eq!(loaded1.cursors.len(), 1);
        assert_eq!(loaded1.cursors["env"].cursor, 42);
        assert_eq!(loaded1.cursors["env"].stream_epoch, "epoch-7");
        assert_eq!(loaded1.intents.len(), 1);
        assert_eq!(loaded1.intents["req-1"].method, "send");
        assert_eq!(loaded1.intents["req-1"].payload, payload);

        let loaded2 = block_on(reopened.load(s2.clone())).unwrap();
        assert_eq!(loaded2.cursors["mission-1"].cursor, 9);
        assert!(loaded2.intents.is_empty());

        let mut remove = LocalBatch::new(s1.clone());
        remove.remove_intents.push("req-1".to_owned());
        block_on(reopened.commit(remove)).unwrap();
        drop(reopened);

        let reopened_again = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let loaded_after = block_on(reopened_again.load(s1)).unwrap();
        assert!(loaded_after.intents.is_empty());
        assert_eq!(loaded_after.cursors["env"].cursor, 42);
    }

    #[test]
    fn identities_are_written_with_their_intent_and_outlive_only_a_settled_one() {
        let dir = TempDir::new("storage-identities");
        let s = scope("env-local", "desktop-1");
        let reload = || {
            let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
            block_on(reopened.load(s.clone())).unwrap()
        };
        let commit = |batch: LocalBatch| {
            let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
            block_on(storage.commit(batch)).unwrap();
        };
        let mut put = LocalBatch::new(s.clone());
        for id in ["req-settled", "req-dropped"] {
            put.put_intents.push(PendingIntent {
                client_request_id: id.to_owned(),
                method: "send".to_owned(),
                payload: vec![1],
            });
            put.put_identities
                .push((id.to_owned(), format!("first \"use\" of {id}")));
        }
        commit(put);
        let loaded = reload();
        assert_eq!(loaded.intents.len(), 2);
        assert_eq!(
            loaded.identities["req-settled"],
            "first \"use\" of req-settled"
        );
        assert_eq!(loaded.identities.len(), 2);

        let mut remove = LocalBatch::new(s.clone());
        remove.remove_intents = vec!["req-settled".to_owned(), "req-dropped".to_owned()];
        remove.settled.push(v1::Receipt {
            client_request_id: "req-settled".to_owned(),
            ..Default::default()
        });
        commit(remove);
        let loaded = reload();
        assert!(loaded.intents.is_empty());
        let kept: Vec<&String> = loaded.identities.keys().collect();
        assert_eq!(kept, ["req-settled"]);

        let mut many = LocalBatch::new(s.clone());
        many.put_identities = (0..MAX_SETTLED_IDENTITIES)
            .map(|i| (format!("s-{i:05}"), "use".to_owned()))
            .collect();
        commit(many);
        let loaded = reload();
        assert_eq!(loaded.identities.len(), MAX_SETTLED_IDENTITIES);
        assert!(!loaded.identities.contains_key("req-settled"));
    }

    #[test]
    fn a_scope_that_only_holds_a_skipped_setup_survives_reopen_until_it_is_cleared() {
        let dir = TempDir::new("storage-setup-skipped");
        let open = || {
            let connected = block_on(connect(BackendMode::Shadow)).unwrap();
            let storage = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
            AkortStore::with_storage(connected.client, scope("env-local", "desktop-1"), storage)
        };
        let read = || std::fs::read_to_string(dir.path().join(DEVICE_STORAGE_FILE)).unwrap();

        let store = open();
        block_on(store.load_setup_skipped()).unwrap();
        assert_eq!(store.setup_skipped(), Some(false));
        block_on(store.set_setup_skipped(true)).unwrap();
        assert!(read().contains("\"setup_skipped\":true"));

        let reopened = open();
        block_on(reopened.restore_outbox()).unwrap();
        assert_eq!(reopened.setup_skipped(), Some(true));
        block_on(reopened.set_setup_skipped(false)).unwrap();
        assert!(!read().contains("setup_skipped"));

        let cleared = open();
        block_on(cleared.load_setup_skipped()).unwrap();
        assert_eq!(cleared.setup_skipped(), Some(false));
    }

    #[test]
    fn a_file_without_the_setup_field_loads_and_keeps_its_rows() {
        let dir = TempDir::new("storage-before-setup");
        let old = br#"{"schema_version":2,"scopes":[{"environment_id":"e","principal_id":"owner","device_id":"d","cursors":[{"interest_id":"env","stream_epoch":"ep","cursor":7}],"intents":[],"identities":[]}]}"#;
        std::fs::write(dir.path().join(DEVICE_STORAGE_FILE), old).unwrap();
        let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let loaded = block_on(storage.load(scope("e", "d"))).unwrap();
        assert!(!loaded.setup_skipped);
        assert_eq!(loaded.cursors["env"].cursor, 7);

        let mut skip = LocalBatch::new(scope("e", "d"));
        skip.setup_skipped = Some(true);
        block_on(storage.commit(skip)).unwrap();
        let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let loaded = block_on(reopened.load(scope("e", "d"))).unwrap();
        assert!(loaded.setup_skipped);
        assert_eq!(loaded.cursors["env"].cursor, 7);
    }

    #[test]
    fn atomic_write_enforces_0600_perms_and_leaves_no_temp_files() {
        let dir = TempDir::new("storage-perms");
        let nested = dir.path().join("private-state");
        let storage = FileDeviceStorage::in_state_dir(&nested).unwrap();
        let mut batch = LocalBatch::new(scope("env-local", "desktop-local"));
        batch.put_intents.push(PendingIntent {
            client_request_id: "req-perm".to_owned(),
            method: "send".to_owned(),
            payload: vec![1, 2, 3, 4],
        });
        block_on(storage.commit(batch)).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(storage.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "desktop-device.json must be 0600");
            let dir_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "created state dir must be 0700");
        }

        let entries: Vec<String> = std::fs::read_dir(&nested)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![DEVICE_STORAGE_FILE.to_owned()]);
    }

    #[test]
    fn corrupt_or_truncated_json_fails_closed_without_overwriting() {
        let cases: &[(&str, &[u8])] = &[
            ("truncated", b"{\"schema_version\":2,\"scopes\":["),
            ("bad_version", b"{\"schema_version\":99,\"scopes\":[]}"),
            ("bad_hex", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[{\"client_request_id\":\"r\",\"method\":\"queue\",\"payload_hex\":\"zz\"}],\"identities\":[]}]}"),
            ("odd_hex", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[{\"client_request_id\":\"r\",\"method\":\"queue\",\"payload_hex\":\"abc\"}],\"identities\":[]}]}"),
            ("bad_setup_skipped", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[],\"identities\":[],\"setup_skipped\":1}]}"),
            ("missing_identities", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[]}]}"),
            ("non_utf8", &[0xff, 0xfe, 0x00]),
            ("duplicate_scope", b"{\"schema_version\":2,\"scopes\":[{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[],\"identities\":[]},{\"environment_id\":\"e\",\"principal_id\":\"p\",\"device_id\":\"d\",\"cursors\":[],\"intents\":[],\"identities\":[]}]}"),
        ];
        for (name, bytes) in cases {
            let dir = TempDir::new(&format!("storage-corrupt-{name}"));
            let path = dir.path().join(DEVICE_STORAGE_FILE);
            std::fs::write(&path, bytes).unwrap();
            let storage = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
            let load_err = block_on(storage.load(scope("e", "d"))).unwrap_err();
            assert!(
                matches!(load_err, ClientError::DeviceStorage(_)),
                "{name}: expected DeviceStorage error, got {load_err:?}"
            );
            let mut batch = LocalBatch::new(scope("e", "d"));
            batch.put_intents.push(PendingIntent {
                client_request_id: "r2".to_owned(),
                method: "send".to_owned(),
                payload: vec![9],
            });
            let commit_err = block_on(storage.commit(batch)).unwrap_err();
            assert!(
                matches!(commit_err, ClientError::DeviceStorage(_)),
                "{name}: commit must fail closed on corrupt file, got {commit_err:?}"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                *bytes,
                "{name}: corrupt file must not be overwritten"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_and_symlink_parent_are_refused() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("storage-symlink");
        let real_file = dir.path().join("outside.json");
        std::fs::write(&real_file, b"{\"schema_version\":2,\"scopes\":[]}").unwrap();
        let linked_target = dir.path().join(DEVICE_STORAGE_FILE);
        symlink(&real_file, &linked_target).unwrap();
        assert!(FileDeviceStorage::in_state_dir(dir.path()).is_err());

        let parent_dir = TempDir::new("storage-symlink-parent");
        let real_dir = parent_dir.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let linked_dir = parent_dir.path().join("link");
        symlink(&real_dir, &linked_dir).unwrap();
        assert!(FileDeviceStorage::in_state_dir(&linked_dir).is_err());

        let swapped_dir = TempDir::new("storage-symlink-swap");
        let storage = FileDeviceStorage::in_state_dir(swapped_dir.path()).unwrap();
        symlink(&real_file, swapped_dir.path().join(DEVICE_STORAGE_FILE)).unwrap();
        assert!(matches!(
            block_on(storage.load(scope("e", "d"))),
            Err(ClientError::DeviceStorage(_))
        ));
        let mut batch = LocalBatch::new(scope("e", "d"));
        batch.put_intents.push(PendingIntent {
            client_request_id: "r1".to_owned(),
            method: "send".to_owned(),
            payload: vec![1],
        });
        assert!(matches!(
            block_on(storage.commit(batch)),
            Err(ClientError::DeviceStorage(_))
        ));
    }

    #[test]
    fn concurrent_commits_serialize_without_losing_updates() {
        let dir = TempDir::new("storage-concurrent");
        let storage = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
        let s = scope("env-local", "desktop-local");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut handles = Vec::new();
            for i in 0..16u64 {
                let st = storage.clone();
                let sc = s.clone();
                handles.push(tokio::spawn(async move {
                    let mut batch = LocalBatch::new(sc);
                    batch.put_intents.push(PendingIntent {
                        client_request_id: format!("req-{i:02}"),
                        method: "send".to_owned(),
                        payload: vec![i as u8],
                    });
                    batch.put_cursors.push(AppliedCursor {
                        interest_id: format!("interest-{i:02}"),
                        stream_epoch: "ep".to_owned(),
                        cursor: i + 1,
                    });
                    st.commit(batch).await.unwrap();
                }));
            }
            for h in handles {
                h.await.unwrap();
            }
        });
        drop(storage);

        let reopened = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let state = block_on(reopened.load(s)).unwrap();
        assert_eq!(state.intents.len(), 16);
        assert_eq!(state.cursors.len(), 16);
        for i in 0..16u64 {
            assert_eq!(state.intents[&format!("req-{i:02}")].payload, vec![i as u8]);
            assert_eq!(state.cursors[&format!("interest-{i:02}")].cursor, i + 1);
        }
    }

    #[test]
    fn store_outbox_intents_and_receipts_survive_restart_and_reconcile() {
        let dir = TempDir::new("storage-outbox-restart");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.unwrap();
            let controls = connected.shadow.clone().unwrap();
            let env_id = akort_client::shadow::atlas::ENV_LOCAL.to_owned();
            let thread_id = akort_client::shadow::atlas::THREAD_COORDINATOR.to_owned();
            let dev_scope = DeviceScope {
                environment_id: env_id.clone(),
                principal_id: "owner".to_owned(),
                device_id: "desktop-local".to_owned(),
            };

            let storage1 = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
            let store1 = AkortStore::with_storage(
                connected.client.clone(),
                dev_scope.clone(),
                storage1.clone(),
            );
            controls.inject(ScenarioInput::LoseNextReply).await.unwrap();
            let receipt = store1
                .queue_message(&thread_id, "persist across restart")
                .await
                .unwrap();
            assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
            assert!(
                storage1
                    .load(dev_scope.clone())
                    .await
                    .unwrap()
                    .intents
                    .is_empty(),
                "settled receipt clears intent from disk"
            );

            let target = v1::Target {
                environment_id: env_id.clone(),
                thread_id: Some(thread_id.clone()),
                ..Default::default()
            };
            let staged_ref = store1
                .stage_for(
                    v1::StagePurpose::MessageBody,
                    v1::Target {
                        environment_id: env_id.clone(),
                        ..Default::default()
                    },
                    b"queued before crash".to_vec(),
                )
                .await
                .unwrap();
            let req_id = "01950000-0000-7000-8000-000000000001";
            let pending_req = v1::SendRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: req_id.to_owned(),
                    target: Some(target),
                    expected_revision: 0,
                    device_id: "desktop-local".to_owned(),
                }),
                message_ref: Some(staged_ref),
                delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
                ..Default::default()
            };
            let mut batch = LocalBatch::new(dev_scope.clone());
            batch.put_intents.push(PendingIntent {
                client_request_id: req_id.to_owned(),
                method: "send".to_owned(),
                payload: akort_client::Command::Send(pending_req).encode(),
            });
            storage1.commit(batch).await.unwrap();
            drop(store1);
            drop(storage1);

            let storage2 = Arc::new(FileDeviceStorage::in_state_dir(dir.path()).unwrap());
            assert!(
                storage2
                    .load(dev_scope.clone())
                    .await
                    .unwrap()
                    .intents
                    .contains_key(req_id)
            );
            let store2 = AkortStore::with_storage(
                connected.client.clone(),
                dev_scope.clone(),
                storage2.clone(),
            );
            let restored = store2.restore_outbox().await.unwrap();
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].client_request_id, req_id);
            assert_eq!(restored[0].phase, Some(v1::ReceiptPhase::Completed as i32));
            assert!(
                storage2.load(dev_scope).await.unwrap().intents.is_empty(),
                "reconciled outbox intent is cleared after restart"
            );
        });
    }

    #[test]
    fn bridge_token_validation_and_atomic_mirror_enforce_0600_and_reject_unsafe_targets() {
        let dir = TempDir::new("storage-bridge");
        let secret = "ab".repeat(32);
        let bearer = format!("akort-bridge:tok-1:{secret}");
        let src = dir.path().join(BRIDGE_TOKEN_FILE);
        write_private_atomic(&src, bearer.as_bytes()).unwrap();
        assert!(has_valid_bridge_token(dir.path()));

        let dest_dir = dir.path().join("browser-host");
        let dest = dest_dir.join(BRIDGE_TOKEN_FILE);
        mirror_bridge_token(&src, &dest, "tok-1").unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), bearer);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert!(mirror_bridge_token(&src, &dest, "wrong-id").is_err());
        assert!(mirror_bridge_token(&src, &dest_dir.join(SESSION_TOKEN_FILE), "tok-1").is_err());
        assert!(validate_bridge_token("not-a-bridge-token").is_err());
        assert!(validate_bridge_token("akort-bridge::abcd").is_err());
        assert!(validate_bridge_token("akort-bridge:tok:nothex!").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let victim = dir.path().join("victim.token");
            std::fs::write(&victim, b"untouched").unwrap();
            let link = dir.path().join("link.token");
            symlink(&victim, &link).unwrap();
            assert!(mirror_bridge_token(&src, &link, "tok-1").is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        }
    }
}
