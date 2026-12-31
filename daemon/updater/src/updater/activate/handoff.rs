//! The resume handoff file: which agents an update must resume, sealed against edits.

use std::path::Path;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::{
    RESUME_HANDOFF_SCHEMA_VERSION, ResumeHandoffEntry, UPDATE_RESUME_HANDOFF_FILE,
    database_environment_id, fsync_dir, read_optional, remove_if_exists,
};
use crate::error::DaemonError;
use crate::storage;

/// The schema-independent list of agents an update must resume, bound to its update, environment and DB snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResumeHandoff {
    pub schema_version: u32,
    pub update_id: String,
    pub environment_id: String,
    #[serde(default)]
    pub pre_update_db_sha256: Option<String>,
    pub created_at_ms: i64,
    pub entries: Vec<ResumeHandoffEntry>,
    /// SHA-256 over every other field, resume times included, so any edit fails closed.
    pub integrity_sha256: String,
}

impl UpdateResumeHandoff {
    pub fn new(
        update_id: &str,
        environment_id: &str,
        entries: impl IntoIterator<Item = ResumeHandoffEntry>,
        created_at_ms: i64,
    ) -> Result<Self, DaemonError> {
        if environment_id.is_empty() {
            return Err(DaemonError::Invalid(
                "resume handoff needs an environment_id".into(),
            ));
        }
        let mut handoff = Self {
            schema_version: RESUME_HANDOFF_SCHEMA_VERSION,
            update_id: update_id.to_owned(),
            environment_id: environment_id.to_owned(),
            pre_update_db_sha256: None,
            created_at_ms,
            entries: storage::dedup_update_resume_entries(update_id, entries)?,
            integrity_sha256: String::new(),
        };
        handoff.seal()?;
        Ok(handoff)
    }

    fn compute_integrity(&self) -> Result<String, DaemonError> {
        use sha2::{Digest, Sha256};
        let unsealed = Self {
            integrity_sha256: String::new(),
            ..self.clone()
        };
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&unsealed)?)))
    }

    fn seal(&mut self) -> Result<(), DaemonError> {
        self.integrity_sha256 = self.compute_integrity()?;
        Ok(())
    }

    pub fn pending(&self) -> impl Iterator<Item = &ResumeHandoffEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.resumed_at_ms.is_none())
    }

    pub(super) fn bind_snapshot(&mut self, pre_update_db_sha256: &str) -> Result<(), DaemonError> {
        self.pre_update_db_sha256 = Some(pre_update_db_sha256.to_owned());
        self.seal()
    }
}

static HANDOFF_FILE: Mutex<()> = Mutex::new(());

/// Writes the handoff atomically as an owner-only file and returns its integrity digest.
pub fn write_resume_handoff(
    state_dir: &Path,
    handoff: &UpdateResumeHandoff,
) -> Result<String, DaemonError> {
    if handoff.integrity_sha256 != handoff.compute_integrity()? {
        return Err(DaemonError::Invalid(
            "resume handoff integrity digest does not match its contents".into(),
        ));
    }
    let bytes = serde_json::to_vec_pretty(handoff)?;
    crate::ipc::write_private_file(state_dir, UPDATE_RESUME_HANDOFF_FILE, &bytes)?;
    Ok(handoff.integrity_sha256.clone())
}

/// Reads the handoff and verifies its digest; a tampered or foreign-schema file fails closed.
pub fn read_resume_handoff(state_dir: &Path) -> Result<Option<UpdateResumeHandoff>, DaemonError> {
    let Some(raw) = read_optional(&state_dir.join(UPDATE_RESUME_HANDOFF_FILE))? else {
        return Ok(None);
    };
    let handoff: UpdateResumeHandoff = serde_json::from_slice(&raw).map_err(|error| {
        DaemonError::QuarantineRejected(format!("corrupt {UPDATE_RESUME_HANDOFF_FILE}: {error}"))
    })?;
    if handoff.schema_version != RESUME_HANDOFF_SCHEMA_VERSION
        || handoff.integrity_sha256 != handoff.compute_integrity()?
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_RESUME_HANDOFF_FILE} failed its schema or integrity check"
        )));
    }
    Ok(Some(handoff))
}

/// Rejects a handoff that names another environment or another snapshot than the one being recovered.
pub(super) fn verify_handoff_binding(
    state_dir: &Path,
    handoff: &UpdateResumeHandoff,
    expected_snapshot: Option<&str>,
) -> Result<(), DaemonError> {
    if database_environment_id(state_dir)?.as_deref() != Some(handoff.environment_id.as_str()) {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_RESUME_HANDOFF_FILE} belongs to another environment"
        )));
    }
    if let (Some(expected), Some(bound)) =
        (expected_snapshot, handoff.pre_update_db_sha256.as_deref())
        && expected != bound
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "{UPDATE_RESUME_HANDOFF_FILE} is bound to another database snapshot"
        )));
    }
    Ok(())
}

/// Records one agent's resume in the handoff file; true only for its first resume.
pub fn mark_handoff_agent_resumed(
    state_dir: &Path,
    update_id: &str,
    agent_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let _serial = HANDOFF_FILE.lock();
    let Some(mut handoff) = read_resume_handoff(state_dir)? else {
        return Ok(false);
    };
    if handoff.update_id != update_id {
        return Err(DaemonError::Invalid(format!(
            "resume handoff belongs to update {}, not {update_id}",
            handoff.update_id
        )));
    }
    let Some(entry) = handoff
        .entries
        .iter_mut()
        .find(|entry| entry.agent_id == agent_id)
    else {
        return Err(DaemonError::Invalid(format!(
            "agent {agent_id} is not in the resume handoff of update {update_id}"
        )));
    };
    if entry.resumed_at_ms.is_some() {
        return Ok(false);
    }
    entry.resumed_at_ms = Some(now_ms);
    handoff.seal()?;
    write_resume_handoff(state_dir, &handoff)?;
    Ok(true)
}

/// Marks every handoff entry of `update_id` the store already resumed, so a crash between the two marks heals.
pub(super) fn reconcile_handoff_with_store(
    state_dir: &Path,
    update_id: &str,
    resumed_in_store: impl Fn(&str) -> bool,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let _serial = HANDOFF_FILE.lock();
    let Some(mut handoff) = read_resume_handoff(state_dir)? else {
        return Ok(());
    };
    if handoff.update_id != update_id {
        return Ok(());
    }
    let mut changed = false;
    for entry in &mut handoff.entries {
        if entry.resumed_at_ms.is_none() && resumed_in_store(&entry.agent_id) {
            entry.resumed_at_ms = Some(now_ms);
            changed = true;
        }
    }
    if changed {
        handoff.seal()?;
        write_resume_handoff(state_dir, &handoff)?;
    }
    Ok(())
}

/// Deletes the handoff once every agent of `update_id` resumed; true when it is gone.
pub fn remove_resume_handoff_if_complete(
    state_dir: &Path,
    update_id: &str,
) -> Result<bool, DaemonError> {
    let _serial = HANDOFF_FILE.lock();
    let Some(handoff) = read_resume_handoff(state_dir)? else {
        return Ok(true);
    };
    if handoff.update_id != update_id || handoff.pending().next().is_some() {
        return Ok(false);
    }
    remove_if_exists(&state_dir.join(UPDATE_RESUME_HANDOFF_FILE))?;
    fsync_dir(state_dir)?;
    Ok(true)
}
