//! Frees the space of old turns' files, and of agents that will not read theirs again.

use std::collections::BTreeSet;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use akort_daemon_kernel::outbox::OUTBOX_KIND_STEER;
use akort_proto::v1;
use rusqlite::params;

use super::paths::{
    ATTACHMENTS_DIR, SOCKETS_DIR, attachments_path, is_turn_folder, open_attachments, turn_folder,
};
use super::write::{FolderGuard, lock_agent};
use crate::daemon::AkortDaemon;
use crate::providers::core::private_dir::{
    LeafPerm, files_len_at, list_names_at, open_pinned_dir_with_leaf, open_private_dir_at,
    remove_tree_at,
};
use crate::session_store::{self as store, HandleState, StoreError};
use crate::storage::Tx;

/// What an agent's placed files may take before its oldest turns are removed.
pub(super) const MAX_AGENT_BYTES: u64 = 256 * 1024 * 1024;
/// Bounds the boot time spent on removals; the rest waits for the next start.
pub(super) const MAX_SWEPT_AGENTS: usize = 500;

struct TurnFolder {
    name: String,
    bytes: u64,
    modified: (i64, i64),
}

/// Removes the agent's oldest turn folders while it is over [`MAX_AGENT_BYTES`], but none a turn may still read.
pub(super) async fn prune(
    daemon: &AkortDaemon,
    agent_id: &str,
    current: &str,
    guard: FolderGuard,
) -> Result<(), String> {
    let state_dir = daemon.state_dir().to_path_buf();
    let (held, dir, agent) = (guard.clone(), state_dir.clone(), agent_id.to_owned());
    let folders = blocking(move || {
        let _held = held;
        turn_folders(&dir, &agent)
    })
    .await?;
    let total: u64 = folders.iter().map(|folder| folder.bytes).sum();
    if total <= MAX_AGENT_BYTES {
        return Ok(());
    }
    let agent = agent_id.to_owned();
    let mut kept = store::write(daemon, move |tx| folders_in_use(tx, &agent))
        .await
        .map_err(|error| format!("the turns still in use cannot be read: {error}"))?;
    kept.insert(current.to_owned());
    let agent = agent_id.to_owned();
    blocking(move || {
        let _held = guard;
        remove_oldest(&state_dir, &agent, folders, total, &kept)
    })
    .await
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|error| error.to_string())?
}

fn turn_folders(state_dir: &Path, agent_id: &str) -> Result<Vec<TurnFolder>, String> {
    let Some(attachments) = open_attachments(state_dir, agent_id, None, false)? else {
        return Ok(Vec::new());
    };
    let names = list_names_at(attachments.as_fd()).map_err(|error| error.to_string())?;
    let mut folders = Vec::with_capacity(names.len());
    for name in names {
        let measured = match name.to_str().filter(|name| is_turn_folder(name)) {
            Some(name) => measure(attachments.as_fd(), name),
            None => Err("it is not the name of a turn's folder".into()),
        };
        match measured {
            Ok(folder) => folders.extend(folder),
            Err(reason) => {
                tracing::warn!(code = "attachments_entry_refused", %agent_id, name = %name.display(), %reason, "an entry of an attachments folder is left alone");
            }
        }
    }
    Ok(folders)
}

fn measure(
    attachments: std::os::fd::BorrowedFd<'_>,
    name: &str,
) -> Result<Option<TurnFolder>, String> {
    let Some(folder) = open_private_dir_at(attachments, name, LeafPerm::Exact)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let bytes = files_len_at(folder.as_fd()).map_err(|error| error.to_string())?;
    let meta = File::from(folder)
        .metadata()
        .map_err(|error| error.to_string())?;
    Ok(Some(TurnFolder {
        name: name.to_owned(),
        bytes,
        modified: (meta.mtime(), meta.mtime_nsec()),
    }))
}

fn remove_oldest(
    state_dir: &Path,
    agent_id: &str,
    mut folders: Vec<TurnFolder>,
    mut total: u64,
    kept: &BTreeSet<String>,
) -> Result<(), String> {
    let Some(attachments) = open_attachments(state_dir, agent_id, None, false)? else {
        return Ok(());
    };
    folders.sort_by(|a, b| (a.modified, &a.name).cmp(&(b.modified, &b.name)));
    let (mut removed, before) = (0_usize, total);
    for folder in folders {
        if total <= MAX_AGENT_BYTES {
            break;
        }
        if kept.contains(&folder.name) {
            continue;
        }
        match remove_tree_at(attachments.as_fd(), &folder.name) {
            Ok(()) => {
                total -= folder.bytes;
                removed += 1;
            }
            Err(error) => {
                tracing::warn!(code = "attachments_prune_failed", %agent_id, folder = %folder.name, %error, "an old turn's attachments stay on disk");
            }
        }
    }
    if removed > 0 {
        let freed = before - total;
        tracing::info!(code = "attachments_pruned", %agent_id, removed, freed, "removed the oldest turns' attachments of an agent");
    }
    if total > MAX_AGENT_BYTES {
        tracing::warn!(code = "attachments_over_limit", %agent_id, total, "an agent's attachments exceed the limit but may still be read");
    }
    Ok(())
}

/// The folders of the open turn, of the messages steered into it, and of every message still in the outbox.
fn folders_in_use(tx: &Tx, agent_id: &str) -> Result<BTreeSet<String>, StoreError> {
    let active = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.active_attempt.as_ref());
    let mut kept: BTreeSet<String> = active
        .map(|attempt| turn_folder(&attempt.intent_key))
        .into_iter()
        .collect();
    let mut outbox = tx.sql.prepare_cached(
        "SELECT intent_key, state, payload FROM outbox
         WHERE target_kind = 'agents' AND target_id = ?1 AND (state != 'done' OR kind = ?2)",
    )?;
    let mut rows = outbox.query(params![agent_id, OUTBOX_KIND_STEER])?;
    while let Some(row) = rows.next()? {
        let (intent_key, state): (String, String) = (row.get(0)?, row.get(1)?);
        let payload = row.get_ref(2)?;
        let steers_open_turn = active.is_some_and(|attempt| {
            steered_turn(payload.as_bytes().unwrap_or_default())
                .is_none_or(|turn| turn == attempt.turn_generation)
        });
        if state != "done" || steers_open_turn {
            kept.insert(turn_folder(&intent_key));
        }
    }
    Ok(kept)
}

/// The turn a steer's outbox row went into; `None` when the row cannot be read, and then its files are kept.
fn steered_turn(payload: &[u8]) -> Option<u64> {
    #[derive(serde::Deserialize)]
    struct Steered {
        turn_generation: u64,
    }
    serde_json::from_slice::<Steered>(payload)
        .ok()
        .map(|steered| steered.turn_generation)
}

pub(super) async fn sweep(daemon: &AkortDaemon) {
    if let Err(error) = sweep_agents(daemon).await {
        tracing::warn!(code = "attachments_sweep_failed", %error, "attachments of finished agents stay on disk until the next start");
    }
}

async fn sweep_agents(daemon: &AkortDaemon) -> Result<(), String> {
    let state_dir = daemon.state_dir().to_path_buf();
    let dir = state_dir.clone();
    let agents = blocking(move || agents_with_attachments(&dir)).await?;
    if agents.is_empty() {
        return Ok(());
    }
    let mut finished = store::write(daemon, move |tx| {
        let mut finished = Vec::new();
        for agent_id in agents {
            if is_finished(tx, &agent_id)? {
                finished.push(agent_id);
            }
        }
        Ok(finished)
    })
    .await
    .map_err(|error| error.to_string())?;
    let waiting = finished.len().saturating_sub(MAX_SWEPT_AGENTS);
    finished.truncate(MAX_SWEPT_AGENTS);
    let mut removed = 0_usize;
    for agent_id in finished {
        let guard = lock_agent(&state_dir, &agent_id).await;
        let (dir, agent) = (state_dir.clone(), agent_id.clone());
        let result = blocking(move || {
            let _held = guard;
            remove_agent(&dir, &agent)
        })
        .await;
        match result {
            Ok(()) => removed += 1,
            Err(error) => {
                tracing::warn!(code = "attachments_sweep_failed", %agent_id, %error, "a finished agent's folder stays on disk");
            }
        }
    }
    if removed > 0 || waiting > 0 {
        tracing::info!(
            code = "attachments_swept",
            removed,
            waiting,
            "removed the folders of finished agents; the rest waits for the next start"
        );
    }
    Ok(())
}

/// Only agents have an attachments folder; the lanes and tool workers that share `agent-sockets` do not, and are skipped.
fn agents_with_attachments(state_dir: &Path) -> Result<Vec<String>, String> {
    let Some(sockets) = open_sockets(state_dir)? else {
        return Ok(Vec::new());
    };
    let mut agents = Vec::new();
    for name in list_names_at(sockets.as_fd()).map_err(|error| error.to_string())? {
        let found = match name.to_str() {
            Some(agent_id) => has_attachments(state_dir, sockets.as_fd(), agent_id)
                .map(|has| has.then(|| agent_id.to_owned())),
            None => Err("its name is not an agent id".into()),
        };
        match found {
            Ok(agent_id) => agents.extend(agent_id),
            Err(reason) => {
                tracing::warn!(code = "attachments_entry_refused", name = %name.display(), %reason, "an entry of the agent folders is left alone");
            }
        }
    }
    agents.sort();
    Ok(agents)
}

fn open_sockets(state_dir: &Path) -> Result<Option<std::os::fd::OwnedFd>, String> {
    open_pinned_dir_with_leaf(state_dir, &[SOCKETS_DIR], false, LeafPerm::Exact)
        .map_err(|error| error.to_string())
}

fn has_attachments(
    state_dir: &Path,
    sockets: std::os::fd::BorrowedFd<'_>,
    agent_id: &str,
) -> Result<bool, String> {
    attachments_path(state_dir, agent_id)?;
    let Some(agent) = open_private_dir_at(sockets, agent_id, LeafPerm::Exact)
        .map_err(|error| error.to_string())?
    else {
        return Ok(false);
    };
    open_private_dir_at(agent.as_fd(), ATTACHMENTS_DIR, LeafPerm::Exact)
        .map(|attachments| attachments.is_some())
        .map_err(|error| error.to_string())
}

fn remove_agent(state_dir: &Path, agent_id: &str) -> Result<(), String> {
    match open_sockets(state_dir)? {
        Some(sockets) => {
            remove_tree_at(sockets.as_fd(), agent_id).map_err(|error| error.to_string())
        }
        None => Ok(()),
    }
}

/// Gone, or in an archived mission; archiving stops nobody, so a live session, an open turn or a waiting message keeps the folder.
fn is_finished(tx: &Tx, agent_id: &str) -> Result<bool, StoreError> {
    let meta = tx.internal_ref().agents.get(agent_id);
    let archived = || {
        meta.and_then(|meta| tx.get::<v1::Mission>(&meta.mission_id))
            .is_some_and(|mission| mission.archived)
    };
    if tx.get::<v1::Agent>(agent_id).is_some() && !archived() {
        return Ok(false);
    }
    if meta.is_some_and(|meta| meta.active_attempt.is_some()) {
        return Ok(false);
    }
    let live = store::list_for_agent(tx.sql, agent_id)?
        .iter()
        .any(|handle| !matches!(handle.state, HandleState::Hibernated | HandleState::Closed));
    if live {
        return Ok(false);
    }
    let waiting: bool = tx.sql.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE target_kind = 'agents' AND target_id = ?1 AND state != 'done')",
        params![agent_id],
        |row| row.get(0),
    )?;
    Ok(!waiting)
}
