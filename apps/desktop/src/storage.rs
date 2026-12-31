//! Atomic file-backed `DeviceStorage` (`$STATE_DIR/desktop-device.json`) and private `bridge.token` file helpers.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use akort_client::{
    ActivityMarks, AppliedCursor, ClientError, DeviceScope, DeviceStorage, DraftFence, LocalBatch,
    LocalState, PendingIntent, Rpc,
};

use crate::handoff::fsutil::{
    atomic_write, open_regular_nofollow, read_bounded, reject_if_symlink,
};
use crate::handoff::json::{Value, escape_string, parse as parse_json};
use crate::supervisor::SESSION_TOKEN_FILE;

mod drafts;

pub const DEVICE_STORAGE_FILE: &str = "desktop-device.json";
pub const BRIDGE_TOKEN_FILE: &str = "bridge.token";
pub const BRIDGE_TOKEN_PREFIX: &str = "akort-bridge:";

const STORAGE_SCHEMA_VERSION: u32 = 3;
const OLDER_BUILD: &str = "This file is from an older development build. Delete it to continue. Unsent messages in it are lost.";
/// Settled request ids whose first use is remembered, as on mobile; the oldest go first.
const MAX_SETTLED_IDENTITIES: usize = 1024;
const MAX_STORAGE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BRIDGE_TOKEN_BYTES: u64 = 4096;

#[derive(Debug, Clone, Default)]
struct PersistedScope {
    state: LocalState,
    /// Original refused `activity_marks` JSON value, written back verbatim until a marks save succeeds.
    raw_activity_marks: Option<Value>,
}

type PersistedScopes = BTreeMap<DeviceScope, PersistedScope>;

#[derive(Debug, Default)]
struct StorageState {
    scopes: Option<PersistedScopes>,
    /// Last accepted marks save sequence per scope, kept even when the scope entry is removed.
    marks_seq: BTreeMap<DeviceScope, u64>,
    draft_fences: BTreeMap<DeviceScope, DraftFence>,
}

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
    state: Arc<Mutex<StorageState>>,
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
            state: Arc::new(Mutex::new(StorageState::default())),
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
        if guard.scopes.is_none() {
            guard.scopes = Some(self.load_from_disk()?);
        }
        Ok(guard
            .scopes
            .as_ref()
            .and_then(|scopes| scopes.get(scope))
            .map(|entry| entry.state.clone())
            .unwrap_or_default())
    }

    fn commit_sync(&self, batch: LocalBatch) -> Result<(), ClientError> {
        if let Some(marks) = &batch.activity_marks
            && let Err(reason) = marks.validate()
        {
            return Err(ClientError::DeviceStorage(reason));
        }
        let mut guard = self
            .state
            .lock()
            .map_err(|_| ClientError::DeviceStorage("device storage lock poisoned".to_owned()))?;
        if guard.scopes.is_none() {
            guard.scopes = Some(self.load_from_disk()?);
        }
        let mut next = guard.scopes.as_ref().cloned().unwrap_or_default();
        let mut next_seq = guard.marks_seq.clone();
        let mut next_fences = guard.draft_fences.clone();
        let changed = apply_batch(&mut next, &mut next_seq, &mut next_fences, batch)?;
        if changed {
            let encoded = encode_scopes(&next);
            if encoded.len() as u64 > MAX_STORAGE_BYTES {
                return Err(ClientError::DeviceStorage(format!(
                    "encoded device storage is {} bytes (max {MAX_STORAGE_BYTES})",
                    encoded.len()
                )));
            }
            write_private_atomic(&self.path, &encoded).map_err(ClientError::DeviceStorage)?;
        }
        guard.scopes = Some(next);
        guard.marks_seq = next_seq;
        guard.draft_fences = next_fences;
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

fn apply_batch(
    scopes: &mut PersistedScopes,
    marks_seq: &mut BTreeMap<DeviceScope, u64>,
    draft_fences: &mut BTreeMap<DeviceScope, DraftFence>,
    batch: LocalBatch,
) -> Result<bool, ClientError> {
    let scope = batch.scope.clone();
    let entry = scopes.entry(scope.clone()).or_default();
    let fence = draft_fences.entry(scope.clone()).or_default();
    let mut changed = entry.state.move_messages(fence, &batch)?;
    for cursor in batch.put_cursors {
        if entry.state.cursors.get(&cursor.interest_id) != Some(&cursor) {
            entry
                .state
                .cursors
                .insert(cursor.interest_id.clone(), cursor);
            changed = true;
        }
    }
    for intent in batch.put_intents {
        if entry.state.intents.get(&intent.client_request_id) != Some(&intent) {
            entry
                .state
                .intents
                .insert(intent.client_request_id.clone(), intent);
            changed = true;
        }
    }
    for (id, identity) in batch.put_identities {
        changed |= entry.state.identities.get(&id) != Some(&identity);
        entry.state.identities.insert(id, identity);
    }
    for id in batch.remove_intents {
        changed |= entry.state.intents.remove(&id).is_some();
        // Without a receipt the host never took it, so the id is free again.
        if !batch.settled.iter().any(|r| r.client_request_id == id) {
            changed |= entry.state.identities.remove(&id).is_some();
        }
    }
    changed |= drop_oldest_identities(&mut entry.state);
    if let Some(skipped) = batch.setup_skipped {
        changed |= entry.state.setup_skipped != skipped;
        entry.state.setup_skipped = skipped;
    }
    if let Some(marks) = batch.activity_marks {
        let last = marks_seq.entry(scope.clone()).or_default();
        let stale = batch.activity_marks_seq != 0 && batch.activity_marks_seq < *last;
        if !stale {
            if batch.activity_marks_seq > *last {
                *last = batch.activity_marks_seq;
            }
            changed |= entry.state.activity_marks != marks
                || entry.raw_activity_marks.is_some()
                || entry.state.activity_marks_refused.is_some();
            entry.state.activity_marks = marks;
            entry.state.activity_marks_refused = None;
            entry.raw_activity_marks = None;
        }
    }
    if entry.state == LocalState::default() && entry.raw_activity_marks.is_none() {
        scopes.remove(&scope);
    }
    Ok(changed)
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
    for (scope_idx, (scope, entry)) in scopes.iter().enumerate() {
        let state = &entry.state;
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
        drafts::encode(&mut out, state);
        if state.setup_skipped {
            out.push_str(",\"setup_skipped\":true");
        }
        if let Some(raw) = &entry.raw_activity_marks {
            out.push_str(",\"activity_marks\":");
            encode_json_value(&mut out, raw);
        } else if !state.activity_marks.is_empty() {
            out.push_str(",\"activity_marks\":");
            out.push_str(&escape_string(&state.activity_marks.to_storage_string()));
        }
        out.push('}');
    }
    out.push_str("]}\n");
    out.into_bytes()
}

fn decode_scopes(raw: &[u8]) -> Result<PersistedScopes, String> {
    let mut root = take_object(parse_json(raw)?, "device storage")?;
    let version: u32 = take_u32(&mut root, "schema_version")?;
    if version < STORAGE_SCHEMA_VERSION {
        return Err(OLDER_BUILD.to_owned());
    }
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
        let (activity_marks, activity_marks_refused, raw_activity_marks) =
            take_optional_activity_marks(&mut obj);
        let mut state = LocalState {
            setup_skipped: take_optional_bool(&mut obj, "setup_skipped")?,
            activity_marks,
            activity_marks_refused,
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
        drafts::decode(&mut obj, &mut state)?;
        let entry = PersistedScope {
            state,
            raw_activity_marks,
        };
        if scopes.insert(scope, entry).is_some() {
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

/// Absent marks load empty; malformed or oversized marks are refused while preserving the raw value.
fn take_optional_activity_marks(
    fields: &mut Vec<(String, Value)>,
) -> (ActivityMarks, Option<String>, Option<Value>) {
    let Some(at) = fields.iter().position(|(k, _)| k == "activity_marks") else {
        return (ActivityMarks::default(), None, None);
    };
    let value = fields.remove(at).1;
    match value {
        Value::String(raw) => match ActivityMarks::from_storage_string(&raw) {
            Ok(marks) => (marks, None, None),
            Err(reason) => (
                ActivityMarks::default(),
                Some(reason),
                Some(Value::String(raw)),
            ),
        },
        other => (
            ActivityMarks::default(),
            Some("field `activity_marks` is not a string".to_owned()),
            Some(other),
        ),
    }
}

fn encode_json_value(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(n),
        Value::String(s) => out.push_str(&escape_string(s)),
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                encode_json_value(out, item);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (idx, (k, v)) in fields.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&escape_string(k));
                out.push(':');
                encode_json_value(out, v);
            }
            out.push('}');
        }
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
mod tests;
