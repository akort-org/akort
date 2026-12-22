use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{
    Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div, px, size,
};

use super::super::catalog::{BUILTIN_PROVIDERS, base_entry};
use super::super::{
    add_custom_v1_provider, onboarding_provider_summary, render_onboarding,
    reset_onboarding_ui_state, state, validate_selected_onboarding_accounts,
};
use super::*;
use crate::layout::compute_layout;
use crate::views::test_support::test_session;

struct Host(Entity<DesktopSession>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1512.0, 960.0, false, false);
        let body = self
            .0
            .update(cx, |session, cx| render_onboarding(session, &layout, cx));
        div().size_full().child(body)
    }
}

fn detected_claude() -> Vec<ProviderEntry> {
    let mut entry = base_entry(&BUILTIN_PROVIDERS[0]);
    entry.detected = true;
    vec![entry]
}

// One test, because the onboarding state is shared by the whole process.
#[gpui::test]
fn the_probe_runs_in_the_background_and_reads_as_checking_until_it_settles(
    cx: &mut TestAppContext,
) {
    reset_onboarding_ui_state();
    let session = test_session(cx, true);
    state::bind_session_scope(session.entity_id());
    let runs = Arc::new(AtomicUsize::new(0));
    let start = |cx: &mut TestAppContext| {
        let runs = Arc::clone(&runs);
        session.update(cx, |_, cx| {
            ensure_probe_with(
                move |_| {
                    assert!(ui_state().try_lock().is_some(), "probing holds no lock");
                    runs.fetch_add(1, Ordering::SeqCst);
                    detected_claude()
                },
                cx,
            );
        });
    };

    start(cx);
    start(cx);
    assert_eq!(runs.load(Ordering::SeqCst), 0, "nothing runs on the caller");
    session.read_with(cx, |s, _| {
        let summary = onboarding_provider_summary(s);
        assert!(summary.checking);
        assert_eq!(summary.other_providers, 0, "nothing reads as missing");
        assert!(validate_selected_onboarding_accounts(s).is_err());
        assert!(add_custom_v1_provider(s, "mine", "http://127.0.0.1:1/v1").is_err());
    });
    cx.run_until_parked();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    session.read_with(cx, |s, _| {
        let summary = onboarding_provider_summary(s);
        assert!(!summary.checking);
        assert_eq!(summary.detected_providers, 1);
    });

    start(cx);
    reset_onboarding_ui_state();
    start(cx);
    reset_onboarding_ui_state();
    cx.run_until_parked();
    assert!(
        ui_state().lock().providers.is_empty(),
        "reset state refuses it"
    );

    state::bind_session_scope(session.entity_id());
    let running = ui_state().lock().probe.begin().expect("a probe runs");
    let (host, vcx) = cx.add_window_view(|_, _| Host(session.clone()));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("onboarding-providers-checking").is_some());
    {
        let mut st = ui_state().lock();
        assert!(st.probe.settle(running));
        st.providers = detected_claude();
    }
    host.update(&mut vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("onboarding-providers-checking").is_none());
    reset_onboarding_ui_state();
}
