//! Which leftover host shims a booting daemon may stop. A shim is stopped only when nothing can want its host again.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use akort_providers::private_dir::{open_pinned_private_dir, read_private_file_at};
use akort_shim::{StatusInfo, StdioMode};
use serde::Deserialize;

use crate::session::{HandleState, SessionHandle};

/// The record both providers keep in `<state>/<provider>/<instance>/`.
const HOST_FILE: &str = "host.json";
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reap {
    Reap,
    Keep { reason: String },
}

/// What the booting daemon still knows: where hosts keep their records, and which host instances its sessions name.
#[derive(Debug, Clone)]
pub struct BootHandles {
    state_dir: PathBuf,
    wanted: BTreeSet<String>,
}

impl BootHandles {
    /// `handles` must be every session row; only a closed one gives up its host.
    pub fn new(state_dir: &Path, handles: &[SessionHandle]) -> Self {
        let wanted = handles
            .iter()
            .filter(|handle| handle.state != HandleState::Closed)
            .filter_map(|handle| handle.control_channel_uri.as_deref())
            .filter_map(|uri| uri.rsplit_once('#'))
            .map(|(_, instance)| instance.to_owned())
            .collect();
        Self {
            state_dir: state_dir.to_owned(),
            wanted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provider {
    Codex,
    OpenCode,
}

struct Label<'a> {
    provider: Provider,
    agent: &'a str,
    instance: &'a str,
}

impl<'a> Label<'a> {
    /// Exactly `codex:<agent>:<instance>` or `opencode:<agent>:<instance>`; the instance also names a folder.
    fn parse(label: &'a str) -> Option<Self> {
        let mut parts = label.split(':');
        let (Some(provider), Some(agent), Some(instance), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let provider = match provider {
            "codex" => Provider::Codex,
            "opencode" => Provider::OpenCode,
            _ => return None,
        };
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
        (!agent.is_empty() && !instance.is_empty() && instance.chars().all(plain)).then_some(Self {
            provider,
            agent,
            instance,
        })
    }
}

/// Who a host was started for and the pid a stop would signal, which is the shim's own.
struct Recorded {
    agent: Option<String>,
    pid: Option<u32>,
}

#[derive(Deserialize)]
struct CodexRecord {
    agent_id: String,
    pid: u32,
}

#[derive(Deserialize)]
struct OpenCodeRecord {
    agent_id: Option<String>,
    launcher: Option<OpenCodePid>,
}

#[derive(Deserialize)]
struct OpenCodePid {
    pid: u32,
}

/// `None` when the host never got a record, or its folder is gone.
fn recorded(state_dir: &Path, label: &Label<'_>) -> Result<Option<Recorded>, String> {
    use std::os::fd::AsFd;

    let provider = match label.provider {
        Provider::Codex => "codex",
        Provider::OpenCode => "opencode",
    };
    let folder = state_dir.join(provider).join(label.instance);
    let Some(dir) =
        open_pinned_private_dir(&folder, &[], false).map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let Some(bytes) = read_private_file_at(dir.as_fd(), HOST_FILE, MAX_RECORD_BYTES)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let record = match label.provider {
        Provider::Codex => serde_json::from_slice::<CodexRecord>(&bytes).map(|record| Recorded {
            agent: Some(record.agent_id),
            pid: Some(record.pid),
        }),
        Provider::OpenCode => {
            serde_json::from_slice::<OpenCodeRecord>(&bytes).map(|record| Recorded {
                agent: record.agent_id,
                pid: record.launcher.map(|launcher| launcher.pid),
            })
        }
    };
    record.map(Some).map_err(|error| error.to_string())
}

/// Whether the host behind `status` is a leftover. It reads only its records: a host that no longer verifies for a
/// reattach, such as a Codex one whose account home moved, is still reaped once no session names it.
pub fn decide(handles: &BootHandles, status: &StatusInfo) -> Reap {
    let keep = |reason: String| Reap::Keep { reason };
    if status.mode != StdioMode::Inherit {
        return keep("it is not a host shim".into());
    }
    let Some(label) = Label::parse(&status.label) else {
        return keep(format!("its label {:?} names no known host", status.label));
    };
    if handles.wanted.contains(label.instance) {
        return keep(format!(
            "a session that is not closed still names host {}",
            label.instance
        ));
    }
    let record = match recorded(&handles.state_dir, &label) {
        Ok(Some(record)) => record,
        // Without a record no daemon can reattach the host.
        Ok(None) => return Reap::Reap,
        Err(error) => {
            return keep(format!(
                "the record of host {} is unreadable: {error}",
                label.instance
            ));
        }
    };
    if record.agent.as_deref() != Some(label.agent) {
        return keep(format!(
            "the record of host {} names another agent than its label",
            label.instance
        ));
    }
    if record.pid != Some(status.shim_pid) {
        return keep(format!(
            "the record of host {} names another process than shim {}",
            label.instance, status.shim_pid
        ));
    }
    Reap::Reap
}

#[cfg(test)]
mod tests;
