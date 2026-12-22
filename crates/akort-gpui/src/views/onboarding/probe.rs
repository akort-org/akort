//! Runs the local provider probe off the UI thread; until it settles the catalog is "checking", never empty.

use std::sync::Arc;

use gpui::Context;

use crate::session::DesktopSession;

use super::catalog::{ProviderEntry, build_shadow_catalog};
use super::catalog_probe::probe_local_providers_in;
use super::projects_cache::user_home_dir;
use super::state::ui_state;

pub(super) const CHECKING_PROVIDERS_COPY: &str = "Checking which providers are set up here…";

/// Whether the provider list is known; a shadow session's fixed list needs no probe.
pub(super) fn catalog_ready(session: &DesktopSession) -> bool {
    let mut st = ui_state().lock();
    if session.is_shadow()
        && let Some(ticket) = st.probe.begin()
        && st.probe.settle(ticket)
    {
        let mut uid = st.next_sub_uid;
        st.providers = build_shadow_catalog(&mut uid);
        st.next_sub_uid = uid;
    }
    !st.probe.is_pending()
}

pub(super) fn require_catalog(session: &DesktopSession) -> Result<(), String> {
    catalog_ready(session)
        .then_some(())
        .ok_or_else(|| "Still checking which providers are set up — try again".to_owned())
}

pub(super) fn ensure_catalog_probe(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    if catalog_ready(session) {
        return;
    }
    let snapshot = Arc::clone(&session.snapshot);
    ensure_probe_with(
        move |uid| probe_local_providers_in(user_home_dir().as_deref(), &snapshot, uid),
        cx,
    );
}

pub(super) fn ensure_probe_with(
    probe: impl FnOnce(&mut u64) -> Vec<ProviderEntry> + Send + 'static,
    cx: &mut Context<DesktopSession>,
) {
    let (ticket, mut uid) = {
        let mut st = ui_state().lock();
        let Some(ticket) = st.probe.begin() else {
            return;
        };
        (ticket, st.next_sub_uid)
    };
    let probed = cx.background_executor().spawn(async move {
        let providers = probe(&mut uid);
        (providers, uid)
    });
    cx.spawn(async move |this, cx| {
        let (providers, uid) = probed.await;
        {
            let mut st = ui_state().lock();
            if st.probe.settle(ticket) {
                st.providers = providers;
                st.next_sub_uid = uid;
            }
        }
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
