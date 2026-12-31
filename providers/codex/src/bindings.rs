//! A host's durable binding records, and the list of tokens that proves none of them was deleted.

use super::host::RecordDir;
use super::*;

/// Every read-then-write of records takes it: akortd is their only writer, but can hold several handles on one host.
static WRITES: Mutex<()> = Mutex::new(());

/// A binding as recorded in the host's instance directory; `thread_id` is set once the session RPC returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BindingRecord {
    pub(super) resume_attempt_id: String,
    pub(super) session_gen: i64,
    pub(super) session_bind_token: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) control_channel_uri: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) thread_id: Option<String>,
    /// Written before the session RPC, so a reattached session sends the effort it was opened with.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(super) effort: Option<String>,
    /// Kept after an exact unbind as durable proof the binding was dropped.
    pub(super) unbound: bool,
}

impl BindingRecord {
    pub(super) fn new(binding: &SessionBinding) -> Self {
        Self {
            resume_attempt_id: binding.resume_attempt_id.clone(),
            session_gen: binding.session_gen,
            session_bind_token: binding.session_bind_token.clone(),
            control_channel_uri: binding.control_channel_uri.clone(),
            thread_id: None,
            effort: None,
            unbound: false,
        }
    }

    pub(super) fn binding(&self) -> SessionBinding {
        SessionBinding {
            resume_attempt_id: self.resume_attempt_id.clone(),
            session_gen: self.session_gen,
            session_bind_token: self.session_bind_token.clone(),
            control_channel_uri: self.control_channel_uri.clone(),
        }
    }

    pub(super) fn is_open_for(&self, binding: &SessionBinding) -> bool {
        !self.unbound && self.binding() == *binding
    }
}

/// The binding records of the host whose daemon-private folder this is.
#[derive(Clone, Copy)]
pub(super) struct Bindings<'a>(pub(super) &'a Path);

impl Bindings<'_> {
    /// Writes the empty list; called before the host starts, so a missing list is lost, not empty.
    pub(super) fn create_list(self) -> Result<(), PoolError> {
        self.write_list(&BTreeSet::new())
    }

    /// The record of one binding; a missing folder proves nothing about it.
    pub(super) fn read(self, session_bind_token: &str) -> Result<Option<BindingRecord>, PoolError> {
        let Some(dir) = RecordDir::open(self.0, &[BINDINGS_DIR])? else {
            tracing::warn!(
                code = "codex_binding_records_missing",
                dir = %self.0.display(),
                "a codex host has no binding records; its bindings are unknown"
            );
            return Ok(None);
        };
        dir.binding(&binding_file(session_bind_token))
    }

    /// The record of `binding`, refused unless it is still open.
    pub(super) fn open_record(self, binding: &SessionBinding) -> Result<BindingRecord, PoolError> {
        self.read(&binding.session_bind_token)?
            .filter(|record| record.is_open_for(binding))
            .ok_or_else(|| not_open(binding))
    }

    /// True only on the durable record that exactly `binding` was unbound.
    pub(super) fn unbound(self, binding: &SessionBinding) -> Result<bool, PoolError> {
        Ok(self
            .read(&binding.session_bind_token)?
            .is_some_and(|record| record.unbound && record.binding() == *binding))
    }

    /// Every record. A listed token without its record is an error, as is any file that is not its binding's record.
    pub(super) fn all(self) -> Result<Vec<BindingRecord>, PoolError> {
        let _writes = WRITES.lock();
        let mut lost = self.list()?;
        let dir = RecordDir::bindings(self.0)?;
        let mut records = Vec::new();
        for name in dir.names()? {
            // A staged write that was never published bound nothing.
            if name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let record = match name.to_str() {
                Some(name) => dir
                    .binding(name)?
                    .filter(|record| name == binding_file(&record.session_bind_token)),
                None => None,
            };
            let record = record.ok_or_else(|| {
                PoolError::Unverified(format!(
                    "codex: {name:?} in {} is not the record of its binding",
                    self.0.display()
                ))
            })?;
            lost.remove(&record.session_bind_token);
            records.push(record);
        }
        match lost.first() {
            None => Ok(records),
            Some(token) => Err(self.deleted(token)),
        }
    }

    pub(super) fn open(self) -> Result<Vec<SessionBinding>, PoolError> {
        Ok(self
            .all()?
            .iter()
            .filter(|record| !record.unbound)
            .map(BindingRecord::binding)
            .collect())
    }

    /// Records `binding` as open, keeping the thread and effort of the same binding; never revives an unbound one.
    pub(super) fn reserve(self, binding: &SessionBinding) -> Result<(), PoolError> {
        let _writes = WRITES.lock();
        let token = &binding.session_bind_token;
        let mut listed = self.list()?;
        // Never recreates a lost folder, which would lack the other bindings.
        let dir = RecordDir::bindings(self.0)?;
        let record = match dir.binding(&binding_file(token))? {
            Some(record) if record.is_open_for(binding) => record,
            Some(_) => return Err(not_open(binding)),
            None if listed.contains(token) => return Err(self.deleted(token)),
            None => BindingRecord::new(binding),
        };
        write(&dir, &record)?;
        // Listed only after its record is durable: a crash in between leaves a readable record, never a listed token without one.
        if listed.insert(token.clone()) {
            self.write_list(&listed)?;
        }
        Ok(())
    }

    /// Changes the record of `binding`, refused unless it is still open.
    pub(super) fn update(
        self,
        binding: &SessionBinding,
        change: impl FnOnce(&mut BindingRecord),
    ) -> Result<(), PoolError> {
        let _writes = WRITES.lock();
        let mut record = self.open_record(binding)?;
        change(&mut record);
        write(&RecordDir::bindings(self.0)?, &record)
    }

    /// Marks `binding` unbound, keeping its thread and effort; refused when it names a thread other than `thread_id`.
    pub(super) fn unbind(
        self,
        binding: &SessionBinding,
        thread_id: Option<&str>,
    ) -> Result<(), PoolError> {
        let _writes = WRITES.lock();
        let mut record = self
            .read(&binding.session_bind_token)?
            .filter(|record| record.binding() == *binding)
            .filter(|record| match (&record.thread_id, thread_id) {
                (Some(recorded), Some(thread_id)) => recorded == thread_id,
                _ => true,
            })
            .ok_or_else(|| {
                PoolError::BindingMismatch(format!(
                    "codex: no host proof that binding {} is gone: its record changed during teardown",
                    binding.session_bind_token
                ))
            })?;
        if record.unbound {
            return Ok(());
        }
        record.unbound = true;
        if record.thread_id.is_none() {
            record.thread_id = thread_id.map(str::to_owned);
        }
        write(&RecordDir::bindings(self.0)?, &record)
    }

    fn list(self) -> Result<BTreeSet<String>, PoolError> {
        let unusable = |error: &dyn std::fmt::Display| {
            PoolError::Unverified(format!(
                "codex: {BINDING_LIST} in {}: {error}",
                self.0.display()
            ))
        };
        let bytes = RecordDir::open(self.0, &[])?
            .map(|dir| dir.read(BINDING_LIST))
            .transpose()?
            .flatten()
            .ok_or_else(|| unusable(&"missing"))?;
        serde_json::from_slice(&bytes).map_err(|error| unusable(&error))
    }

    fn write_list(self, tokens: &BTreeSet<String>) -> Result<(), PoolError> {
        let bytes = serde_json::to_vec(tokens)
            .map_err(|error| PoolError::Launch(format!("codex: {BINDING_LIST}: {error}")))?;
        RecordDir::open(self.0, &[])?
            .ok_or_else(|| {
                PoolError::Unverified(format!("codex: {} is missing", self.0.display()))
            })?
            .write(BINDING_LIST, &bytes)
    }

    fn deleted(self, session_bind_token: &str) -> PoolError {
        PoolError::Unverified(format!(
            "codex: the record of binding {session_bind_token} was deleted from {}",
            self.0.display()
        ))
    }
}

fn write(dir: &RecordDir, record: &BindingRecord) -> Result<(), PoolError> {
    let bytes = serde_json::to_vec(record)
        .map_err(|error| PoolError::Launch(format!("codex: binding record: {error}")))?;
    dir.write(&binding_file(&record.session_bind_token), &bytes)
}

fn not_open(binding: &SessionBinding) -> PoolError {
    PoolError::BindingMismatch(format!(
        "codex: the host has no open record of binding {}",
        binding.session_bind_token
    ))
}

#[cfg(all(test, unix))]
#[path = "bindings_tests.rs"]
mod tests;
