use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeKind {
    NeedsYou,
    WaveDone,
    CiFailed,
    Generic,
}

/// What the push worker accepts from the rest of the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushCommand {
    SyncRegistrations { force: bool },
    Wake(WakeKind),
}

/// The running tunnel's push worker inbox; `MeshRuntime` only holds a `Weak` to it.
#[derive(Debug)]
pub struct CoordPushBridge {
    commands: mpsc::UnboundedSender<PushCommand>,
}

impl CoordPushBridge {
    #[doc(hidden)]
    pub fn new(commands: mpsc::UnboundedSender<PushCommand>) -> Self {
        Self { commands }
    }

    pub fn send(&self, command: PushCommand) -> bool {
        self.commands.send(command).is_ok()
    }
}
