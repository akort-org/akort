//! Background discovery of local repos and import sources; readers only ever see the cached result.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use gpui::{App, Context, FutureExt as _};

use akort_ui_session::session::DesktopSession;

use super::detect::{
    DetectedImportSource, DetectedLocalRepo, detect_local_git_repos_with_aliases,
    scan_local_sources,
};
use super::discovery::resume_after_scan;
use super::model::ImportSourceKind;
use super::state::ui_state;

/// A folder on an unreachable network drive can block the scan forever.
const SCAN_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const SCANNING_COPY: &str = "Scanning…";

#[derive(Debug, Clone, Default)]
pub(super) struct LocalDiscovery {
    pub sources: Vec<DetectedImportSource>,
    pub repos: Vec<DetectedLocalRepo>,
    pub root_aliases: Vec<(String, String)>,
    /// Kinds whose folder exists or may exist, but could not be checked.
    pub failed_sources: Vec<ImportSourceKind>,
    /// `repos` lacks those of a root that could not be read.
    pub is_repos_incomplete: bool,
}

impl LocalDiscovery {
    fn detect() -> Self {
        let repo_scan = detect_local_git_repos_with_aliases();
        let source_scan = scan_local_sources();
        Self {
            sources: source_scan.found,
            repos: repo_scan.repos,
            root_aliases: repo_scan.root_aliases,
            failed_sources: source_scan.failed,
            is_repos_incomplete: repo_scan.is_incomplete,
        }
    }
}

/// Starts a scan unless one runs or the cached result is current.
/// Under the test scheduler, never scans the real user's home or `/projects`.
pub(super) fn ensure_discovery_scan(cx: &mut Context<DesktopSession>) {
    if cx.background_executor().is_test() {
        ensure_scan_with(LocalDiscovery::default, cx);
    } else {
        ensure_scan_with(LocalDiscovery::detect, cx);
    }
}

pub(super) fn ensure_scan_with(
    detect: impl FnOnce() -> LocalDiscovery + Send + 'static,
    cx: &mut Context<DesktopSession>,
) {
    follow_scan(async move { catch_unwind(AssertUnwindSafe(detect)) }, cx);
}

/// Stores what `scan` finds; without a result within `SCAN_TIMEOUT` the scan has failed.
fn follow_scan(
    scan: impl Future<Output = std::thread::Result<LocalDiscovery>> + Send + 'static,
    cx: &mut Context<DesktopSession>,
) {
    let Some(ticket) = ui_state(cx).scan.begin() else {
        return;
    };
    let executor = cx.background_executor().clone();
    let scan = executor.spawn(scan).with_timeout(SCAN_TIMEOUT, &executor);
    cx.spawn(async move |this, cx| {
        let outcome = match scan.await {
            Ok(Ok(found)) => Ok(found),
            Ok(Err(_)) => Err("the scan panicked"),
            Err(_) => Err("the scan timed out"),
        };
        cx.update(|cx| {
            let st = ui_state(cx);
            if st.scan.settle(ticket) {
                st.scan_failed = outcome.is_err();
                match outcome {
                    Ok(found) => st.discovered = Some(found),
                    Err(error) => {
                        tracing::warn!(source = "local repos", error, "workspace discovery failed");
                    }
                }
            }
            resume_after_scan(cx);
        });
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

pub(super) fn cached_detected_sources(cx: &mut App) -> Vec<DetectedImportSource> {
    let st = ui_state(cx);
    st.discovered
        .as_ref()
        .map(|found| found.sources.clone())
        .unwrap_or_default()
}

pub(super) fn cached_failed_sources(cx: &mut App) -> Vec<ImportSourceKind> {
    let st = ui_state(cx);
    st.discovered
        .as_ref()
        .map(|found| found.failed_sources.clone())
        .unwrap_or_default()
}

pub(super) fn cached_local_git_repos(cx: &mut App) -> Vec<DetectedLocalRepo> {
    let st = ui_state(cx);
    st.discovered
        .as_ref()
        .map(|found| found.repos.clone())
        .unwrap_or_default()
}

pub(super) fn cached_root_aliases(cx: &mut App) -> Vec<(String, String)> {
    let st = ui_state(cx);
    st.discovered
        .as_ref()
        .map(|found| found.root_aliases.clone())
        .unwrap_or_default()
}

pub(super) fn scan_pending(cx: &mut App) -> bool {
    ui_state(cx).scan.is_pending()
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
