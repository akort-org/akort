//! Names and folders of placed files: `<state>/agent-sockets/<agent>/attachments/<intent hash>/<n>-<name>`.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::containment::agent_socket_dir;
use crate::mission::sanitize_attachment_field;
use crate::providers::core::private_dir::{LeafPerm, open_pinned_dir_with_leaf};

pub(super) const SOCKETS_DIR: &str = "agent-sockets";
pub(super) const ATTACHMENTS_DIR: &str = "attachments";
/// Bounds a whole file name, number and extension included.
const MAX_NAME_BYTES: usize = 100;
/// A longer ending is taken for a part of the name, not its extension.
const MAX_EXTENSION_BYTES: usize = 16;

/// The folder name of the turn that `intent_key` starts or steers.
pub(super) fn turn_folder(intent_key: &str) -> String {
    hex::encode(Sha256::digest(intent_key.as_bytes()))
}

pub(super) fn is_turn_folder(name: &str) -> bool {
    akort_proto::validate_sha256("folder", name).is_ok()
}

fn is_safe(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// One path component for attachment `number`, whatever `raw` holds; the extension survives a cut.
pub(super) fn file_name(number: usize, raw: &str) -> String {
    let safe: String = sanitize_attachment_field(raw)
        .chars()
        .map(|c| if is_safe(c) { c } else { '_' })
        .collect();
    let safe = match safe.trim_start_matches('.') {
        "" => "file",
        named => named,
    };
    let prefix = format!("{number}-");
    let room = MAX_NAME_BYTES.saturating_sub(prefix.len());
    if safe.len() <= room {
        return format!("{prefix}{safe}");
    }
    let extension = safe
        .rfind('.')
        .map(|at| &safe[at..])
        .filter(|extension| (2..=MAX_EXTENSION_BYTES).contains(&extension.len()))
        .unwrap_or_default();
    format!("{prefix}{}{extension}", &safe[..room - extension.len()])
}

/// Whether [`file_name`] could have made `name`; a staged temp file is not one.
pub(super) fn is_file_name(name: &str) -> bool {
    name.len() <= MAX_NAME_BYTES
        && name.chars().all(is_safe)
        && name.split_once('-').is_some_and(|(number, rest)| {
            !rest.is_empty() && number.parse::<usize>().is_ok_and(|number| number > 0)
        })
}

/// The agent's attachments folder as the agent sees it; an agent id that is no single safe component is refused.
pub(super) fn attachments_path(state_dir: &Path, agent_id: &str) -> Result<PathBuf, String> {
    agent_socket_dir(state_dir, agent_id)
        .map(|dir| dir.join(ATTACHMENTS_DIR))
        .map_err(|error| error.to_string())
}

/// Opens the agent's attachments folder, or its `turn` folder, with every level ours, no link and exactly 0700.
pub(super) fn open_attachments(
    state_dir: &Path,
    agent_id: &str,
    turn: Option<&str>,
    create: bool,
) -> Result<Option<OwnedFd>, String> {
    attachments_path(state_dir, agent_id)?;
    let mut levels = vec![SOCKETS_DIR, agent_id, ATTACHMENTS_DIR];
    levels.extend(turn);
    open_pinned_dir_with_leaf(state_dir, &levels, create, LeafPerm::Exact)
        .map_err(|error| error.to_string())
}
