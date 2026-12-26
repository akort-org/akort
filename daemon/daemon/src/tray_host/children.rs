//! The desktops this akortd started and has not reaped yet; an update re-exec hands them to its successor.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Comma-separated process ids, set only for the successor of a re-exec.
pub const HANDOVER_ENV: &str = "AKORTD_LAUNCHED_DESKTOPS";

#[derive(Clone, Default)]
pub(super) struct Children(Arc<Mutex<BTreeSet<u32>>>);

impl Children {
    fn pids(&self) -> MutexGuard<'_, BTreeSet<u32>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn insert(&self, pid: u32) {
        self.pids().insert(pid);
    }

    pub(super) fn remove(&self, pid: u32) {
        self.pids().remove(&pid);
    }

    /// The value of [`HANDOVER_ENV`]; Windows needs none, as nobody has to reap there.
    pub(super) fn handover(&self) -> Option<OsString> {
        let pids: Vec<String> = self.pids().iter().map(u32::to_string).collect();
        (cfg!(unix) && !pids.is_empty()).then(|| pids.join(",").into())
    }

    /// Reaps what the predecessor handed over. Call it before this process starts any child: then no id can be a reused one.
    #[cfg(unix)]
    pub(super) fn adopt(&self, handed: &std::ffi::OsStr) {
        let handed = handed.to_string_lossy();
        for text in handed.split(',') {
            let raw = text.parse::<i32>().ok().filter(|raw| *raw > 0);
            match raw.and_then(rustix::process::Pid::from_raw) {
                Some(pid) => self.reap(pid),
                None => tracing::warn!(
                    code = "desktop_handover_invalid",
                    value = text,
                    "{HANDOVER_ENV} holds something other than a process id"
                ),
            }
        }
    }

    #[cfg(unix)]
    fn reap(&self, pid: rustix::process::Pid) {
        use rustix::process::WaitOptions;
        let raw = pid.as_raw_nonzero().get().unsigned_abs();
        match wait(pid, WaitOptions::NOHANG) {
            Ok(None) => {}
            Ok(Some(())) => return,
            Err(error) => {
                tracing::info!(pid = raw, %error, "no desktop of the previous akortd to wait for");
                return;
            }
        }
        self.insert(raw);
        let children = self.clone();
        let spawned = std::thread::Builder::new()
            .name("desktop-reaper".to_owned())
            .spawn(move || {
                if let Err(error) = wait(pid, WaitOptions::empty()) {
                    tracing::warn!(code = "desktop_wait_failed", pid = raw, %error, "lost track of the desktop");
                }
                children.remove(raw);
            });
        if let Err(error) = spawned {
            tracing::warn!(
                code = "desktop_reaper_failed",
                pid = raw,
                %error,
                "the desktop stays a zombie after its end until akortd ends"
            );
        }
    }
}

/// `None` while the child runs; an error when `pid` is no child of this process.
#[cfg(unix)]
fn wait(
    pid: rustix::process::Pid,
    options: rustix::process::WaitOptions,
) -> rustix::io::Result<Option<()>> {
    let ended = rustix::io::retry_on_intr(|| rustix::process::waitpid(Some(pid), options))?;
    Ok(ended.map(|(pid, status)| {
        let pid = pid.as_raw_nonzero().get();
        if status.exit_status() == Some(0) {
            tracing::info!(pid, "the desktop exited");
        } else {
            tracing::warn!(
                code = "desktop_exit_failed",
                pid,
                ?status,
                "the desktop exited with a failure"
            );
        }
    }))
}
