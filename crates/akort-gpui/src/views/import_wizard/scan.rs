//! Background discovery of local repos and import sources; readers only ever see the cached result.

use gpui::Context;

use crate::session::DesktopSession;

use super::detect::{
    DetectedImportSource, DetectedLocalRepo, detect_local_git_repos, detect_local_sources,
};
use super::state::ui_state;

pub(super) const SCANNING_COPY: &str = "Scanning…";

#[derive(Debug, Clone, Default)]
pub(super) struct LocalDiscovery {
    pub sources: Vec<DetectedImportSource>,
    pub repos: Vec<DetectedLocalRepo>,
}

impl LocalDiscovery {
    fn detect() -> Self {
        Self {
            sources: detect_local_sources(),
            repos: detect_local_git_repos(),
        }
    }
}

/// Starts a scan unless one runs or the cached result is current.
pub(crate) fn ensure_discovery_scan(cx: &mut Context<DesktopSession>) {
    ensure_scan_with(LocalDiscovery::detect, cx);
}

pub(super) fn ensure_scan_with(
    detect: impl FnOnce() -> LocalDiscovery + Send + 'static,
    cx: &mut Context<DesktopSession>,
) {
    let Some(ticket) = ui_state().lock().scan.begin() else {
        return;
    };
    let scan = cx.background_executor().spawn(async move { detect() });
    cx.spawn(async move |this, cx| {
        let found = scan.await;
        {
            let mut st = ui_state().lock();
            if st.scan.settle(ticket) {
                st.discovered = Some(found);
            }
        }
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

pub(super) fn cached_detected_sources() -> Vec<DetectedImportSource> {
    let st = ui_state().lock();
    st.discovered
        .as_ref()
        .map(|found| found.sources.clone())
        .unwrap_or_default()
}

pub(super) fn cached_local_git_repos() -> Vec<DetectedLocalRepo> {
    let st = ui_state().lock();
    st.discovered
        .as_ref()
        .map(|found| found.repos.clone())
        .unwrap_or_default()
}

pub(super) fn scan_pending() -> bool {
    ui_state().lock().scan.is_pending()
}

/// Local repos are unknown so far; shadow sessions never list them.
pub(super) fn first_scan_pending(session: &DesktopSession) -> bool {
    !session.is_shadow() && ui_state().lock().discovered.is_none()
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
