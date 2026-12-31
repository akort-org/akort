//! Files of a turn, placed where the agent can read them.

#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::Path;

#[cfg(not(unix))]
use akort_proto::v1;

use crate::daemon::AkortDaemon;
use crate::mission::AgentDispatch;
use crate::pool::{RuntimeAdapter, SessionLaunch};

#[cfg(unix)]
mod cleanup;
#[cfg(unix)]
mod own_file;
#[cfg(unix)]
mod paths;
#[cfg(all(test, unix))]
mod tests;
#[cfg(unix)]
mod write;

#[cfg(unix)]
const BLOCK_HEADER: &str = "[Attachments: open these files]";

/// The placed files of one turn; it holds their folder open, so keep it until the turn text is handed over.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct TurnFiles {
    block: String,
    #[cfg(unix)]
    _folder: OwnedFd,
}

/// `text` followed by the paths of the turn's files; the error is the reason the turn must not start.
pub(crate) async fn attach(
    daemon: &AkortDaemon,
    adapter: &dyn RuntimeAdapter,
    launch: &SessionLaunch,
    intent: &AgentDispatch,
    text: String,
) -> Result<(String, Option<TurnFiles>), String> {
    if intent.attachments.is_empty() {
        return Ok((text, None));
    }
    adapter.attachments_readable(launch)?;
    let files = place(
        daemon,
        &intent.agent_id,
        &intent.intent_key,
        &intent.attachments,
    )
    .await?;
    Ok((with_block(&text, &files.block), Some(files)))
}

/// A message without text is its attachments alone.
fn with_block(text: &str, block: &str) -> String {
    match text.trim().is_empty() {
        true => block.to_owned(),
        false => format!("{}\n\n{block}", text.trim_end_matches(['\r', '\n'])),
    }
}

#[cfg(unix)]
use write::place;

#[cfg(not(unix))]
async fn place(
    _daemon: &AkortDaemon,
    _agent_id: &str,
    _intent_key: &str,
    _attachments: &[v1::Attachment],
) -> Result<TurnFiles, String> {
    Err("agents on this system cannot open attachments yet; send the message without them".into())
}

/// Whether `path` is a file placed for this agent, reached without any link below the state folder.
#[cfg(unix)]
pub fn is_own_file(state_dir: &Path, agent_id: &str, path: &Path) -> bool {
    own_file::is_own_file(state_dir, agent_id, path)
}

/// Nothing is ever placed for an agent on this system.
#[cfg(not(unix))]
pub fn is_own_file(_state_dir: &Path, _agent_id: &str, _path: &Path) -> bool {
    false
}

/// Boot cleanup, before the outbox worker: removes the folders of agents that are gone or whose mission is archived.
#[cfg(unix)]
pub async fn sweep(daemon: &AkortDaemon) {
    cleanup::sweep(daemon).await;
}

/// Nothing is ever placed on this system, so nothing is left to remove.
#[cfg(not(unix))]
pub async fn sweep(_daemon: &AkortDaemon) {}
