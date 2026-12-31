//! Copies a turn's files into the agent's folder and names them for the turn text.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use akort_daemon_workspace::artifacts::read_artifact_blob;
use akort_proto::v1;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::paths::{attachments_path, file_name, open_attachments, turn_folder};
use super::{BLOCK_HEADER, TurnFiles, cleanup};
use crate::daemon::AkortDaemon;
use crate::mission::sanitize_attachment_field;
use crate::providers::core::private_dir::{open_regular_file_at, write_private_file_at};

type AgentLocks = BTreeMap<(PathBuf, String), Weak<AsyncMutex<()>>>;

/// One lock per agent and state folder, for writing and pruning alike; process-wide so it needs no daemon field.
static LOCKS: Mutex<AgentLocks> = Mutex::new(BTreeMap::new());

/// Shared by the blocking jobs of one step, so a dropped caller cannot free the folder under a running job.
pub(super) type FolderGuard = Arc<OwnedMutexGuard<()>>;

pub(super) async fn lock_agent(state_dir: &Path, agent_id: &str) -> FolderGuard {
    let lock = {
        let mut locks = LOCKS.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        let slot = locks
            .entry((state_dir.to_owned(), agent_id.to_owned()))
            .or_default();
        slot.upgrade().unwrap_or_else(|| {
            let lock = Arc::new(AsyncMutex::new(()));
            *slot = Arc::downgrade(&lock);
            lock
        })
    };
    Arc::new(lock.lock_owned().await)
}

/// Places every file of the turn `intent_key` or none is named; then prunes the agent's oldest turns if it is over its limit.
pub(super) async fn place(
    daemon: &AkortDaemon,
    agent_id: &str,
    intent_key: &str,
    attachments: &[v1::Attachment],
) -> Result<TurnFiles, String> {
    let state_dir = daemon.state_dir().to_path_buf();
    let guard = lock_agent(&state_dir, agent_id).await;
    let turn = turn_folder(intent_key);
    let (held, agent, folder, list) = (
        guard.clone(),
        agent_id.to_owned(),
        turn.clone(),
        attachments.to_vec(),
    );
    let files = tokio::task::spawn_blocking(move || {
        let _held = held;
        write_files(&state_dir, &agent, &folder, &list)
    })
    .await
    .map_err(|error| format!("the attachments could not be written: {error}"))??;
    if let Err(error) = cleanup::prune(daemon, agent_id, &turn, guard).await {
        tracing::warn!(code = "attachments_prune_failed", %agent_id, %error, "old attachments of an agent stay on disk");
    }
    Ok(files)
}

fn write_files(
    state_dir: &Path,
    agent_id: &str,
    turn: &str,
    attachments: &[v1::Attachment],
) -> Result<TurnFiles, String> {
    let shown = attachments_path(state_dir, agent_id)?.join(turn);
    let folder = open_attachments(state_dir, agent_id, Some(turn), true)?
        .ok_or("the attachments folder could not be created")?;
    let mut block = BLOCK_HEADER.to_owned();
    for (index, attachment) in attachments.iter().enumerate() {
        let name = file_name(index + 1, &attachment.name);
        put_file(state_dir, folder.as_fd(), &name, attachment)
            .map_err(|reason| format!("attachment {name}: {reason}"))?;
        let path = shown.join(&name);
        let path = path
            .to_str()
            .ok_or("the state folder's path is not UTF-8, so no agent can be given it")?;
        let media_type = match sanitize_attachment_field(&attachment.media_type) {
            media_type if media_type.is_empty() => "unknown type".to_owned(),
            media_type => media_type,
        };
        let size = attachment.byte_size;
        block.push_str(&format!("\n- {path} ({media_type}, {size} bytes)"));
    }
    Ok(TurnFiles {
        block,
        _folder: folder,
    })
}

/// Leaves a verified copy at `name`; one from an earlier delivery is used again only if it is still exact.
fn put_file(
    state_dir: &Path,
    folder: BorrowedFd<'_>,
    name: &str,
    attachment: &v1::Attachment,
) -> Result<(), String> {
    match intact_copy(folder, name, attachment) {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(reason) => {
            tracing::warn!(code = "attachment_replaced", %name, %reason, "a placed attachment was altered and is written again");
        }
    }
    let bytes =
        read_artifact_blob(state_dir, &attachment.sha256).map_err(|error| match error.kind() {
            ErrorKind::NotFound => {
                "its stored file is missing; attach the file again and resend".to_owned()
            }
            _ => format!(
                "its stored file cannot be read ({error}); attach the file again and resend"
            ),
        })?;
    if !is_exact(&bytes, attachment) {
        return Err("its stored file is damaged; attach the file again and resend".into());
    }
    write_private_file_at(folder, name, &bytes).map_err(|error| error.to_string())
}

fn is_exact(bytes: &[u8], attachment: &v1::Attachment) -> bool {
    bytes.len() as u64 == attachment.byte_size
        && hex::encode(Sha256::digest(bytes)) == attachment.sha256
}

/// `false` when nothing is there; the error says how the copy differs from what was placed.
fn intact_copy(
    folder: BorrowedFd<'_>,
    name: &str,
    attachment: &v1::Attachment,
) -> Result<bool, String> {
    let Some(file) = open_regular_file_at(folder, name, attachment.byte_size)
        .map_err(|error| error.to_string())?
    else {
        return Ok(false);
    };
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !is_private_single(&meta) {
        return Err("it has another mode or a second link".into());
    }
    let mut bytes = Vec::new();
    file.take(attachment.byte_size.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    match is_exact(&bytes, attachment) {
        true => Ok(true),
        false => Err("its content differs".into()),
    }
}

/// What every placed file is: mode 0600 and reachable under one name only.
pub(super) fn is_private_single(meta: &std::fs::Metadata) -> bool {
    meta.nlink() == 1 && meta.mode() & 0o7777 == 0o600
}
