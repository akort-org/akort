//! Tells an agent's own placed file from anything that only looks like one.

use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

use super::paths::{attachments_path, is_file_name, is_turn_folder, open_attachments};
use super::write::is_private_single;
use crate::providers::core::private_dir::open_regular_file_at;

pub(super) fn is_own_file(state_dir: &Path, agent_id: &str, path: &Path) -> bool {
    let Some((turn, name)) = split(state_dir, agent_id, path) else {
        return false;
    };
    match same_file(state_dir, agent_id, &turn, &name, path) {
        Ok(()) => true,
        Err(reason) => {
            tracing::warn!(code = "attachment_not_own", %agent_id, path = %path.display(), %reason, "a file in an agent's attachments folder is not one placed for it");
            false
        }
    }
}

/// The turn folder and file name `path` spells; only a guess to look up, never the proof.
fn split(state_dir: &Path, agent_id: &str, path: &Path) -> Option<(String, String)> {
    let shown = attachments_path(state_dir, agent_id).ok()?;
    let below = match path.strip_prefix(&shown) {
        Ok(below) => below.to_owned(),
        // A provider may report the path with the links above the state folder resolved.
        Err(_) => {
            let resolved = std::fs::canonicalize(state_dir).ok()?;
            let resolved = attachments_path(&resolved, agent_id).ok()?;
            path.strip_prefix(&resolved).ok()?.to_owned()
        }
    };
    let mut parts = below.components();
    let (Some(Component::Normal(turn)), Some(Component::Normal(name)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let (turn, name) = (turn.to_str()?, name.to_str()?);
    (is_turn_folder(turn) && is_file_name(name)).then(|| (turn.to_owned(), name.to_owned()))
}

/// Walks to the file by descriptors, then checks that `path` as the agent will open it is that very file.
fn same_file(
    state_dir: &Path,
    agent_id: &str,
    turn: &str,
    name: &str,
    path: &Path,
) -> Result<(), String> {
    let folder = open_attachments(state_dir, agent_id, Some(turn), false)?
        .ok_or("its turn folder does not exist")?;
    let placed = open_regular_file_at(folder.as_fd(), name, u64::MAX)
        .map_err(|error| error.to_string())?
        .ok_or("the file does not exist")?
        .metadata()
        .map_err(|error| error.to_string())?;
    if !is_private_single(&placed) {
        return Err("it has another mode or a second link".into());
    }
    let named = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    match (named.dev(), named.ino()) == (placed.dev(), placed.ino()) {
        true => Ok(()),
        false => Err("the path leads to another file".into()),
    }
}
