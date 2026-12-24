//! Background discovery of local repos and import sources; readers only ever see the cached result.

use gpui::{App, Context};

use akort_ui_session::session::DesktopSession;

use super::detect::{
    DetectedImportSource, DetectedLocalRepo, detect_local_git_repos_with_aliases,
    detect_local_sources,
};
use super::state::ui_state;

pub(super) const SCANNING_COPY: &str = "Scanning…";

#[derive(Debug, Clone, Default)]
pub(super) struct LocalDiscovery {
    pub sources: Vec<DetectedImportSource>,
    pub repos: Vec<DetectedLocalRepo>,
    pub root_aliases: Vec<(String, String)>,
}

impl LocalDiscovery {
    fn detect() -> Self {
        let repo_scan = detect_local_git_repos_with_aliases();
        Self {
            sources: detect_local_sources(),
            repos: repo_scan.repos,
            root_aliases: repo_scan.root_aliases,
        }
    }
}

/// Starts a scan unless one runs or the cached result is current.
/// Under the test scheduler, never scans the real user's home or `/projects`.
pub(crate) fn ensure_discovery_scan(cx: &mut Context<DesktopSession>) {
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
    let Some(ticket) = ui_state(cx).scan.begin() else {
        return;
    };
    let scan = cx.background_executor().spawn(async move { detect() });
    cx.spawn(async move |this, cx| {
        let found = scan.await;
        cx.update(|cx| {
            let st = ui_state(cx);
            if st.scan.settle(ticket) {
                st.discovered = Some(found);
            }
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

/// Local repos are unknown so far; shadow sessions never list them.
pub(super) fn first_scan_pending(session: &DesktopSession, cx: &mut App) -> bool {
    !session.is_shadow() && ui_state(cx).discovered.is_none()
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
