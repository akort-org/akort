use crate::process;

/// One daemon process, verifiable later: its pid and procfs start identity (boot id + start ticks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonInstance {
    pub pid: u32,
    pub start_identity: String,
}

impl DaemonInstance {
    pub fn of(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            start_identity: process::ProcfsHost::start_identity(pid)?,
        })
    }

    pub fn current() -> Option<Self> {
        static CURRENT: std::sync::OnceLock<Option<DaemonInstance>> = std::sync::OnceLock::new();
        CURRENT.get_or_init(|| Self::of(std::process::id())).clone()
    }

    pub fn parse(encoded: &str) -> Option<Self> {
        let (pid, start_identity) = encoded.split_once('@')?;
        Some(Self {
            pid: pid.parse().ok()?,
            start_identity: start_identity.to_owned(),
        })
    }

    pub fn encode(&self) -> String {
        format!("{}@{}", self.pid, self.start_identity)
    }

    /// Only an exited pid, a reused pid or another boot proves the process gone; anything unreadable is alive.
    pub fn verifiably_gone(&self, host: &dyn process::ProcessHost) -> bool {
        matches!(
            host.inspect(self.pid, &self.start_identity),
            process::Liveness::Exited | process::Liveness::Reused
        )
    }
}

/// Whether `encoded` names a daemon process verifiably gone; an unparseable (pre-upgrade) instance never is.
pub fn instance_gone(encoded: &str, host: &dyn process::ProcessHost) -> bool {
    DaemonInstance::parse(encoded).is_some_and(|instance| instance.verifiably_gone(host))
}
