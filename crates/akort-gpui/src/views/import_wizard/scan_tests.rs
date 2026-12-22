use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{
    Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div, px, size,
};

use super::super::state::{invalidate_discovery_caches, test_state_guard};
use super::super::{render_import_wizard, reset_import_wizard_ui_state};
use super::*;
use crate::layout::compute_layout;
use crate::views::test_support::test_session;

struct Host(Entity<DesktopSession>);

impl Render for Host {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = compute_layout(1512.0, 960.0, false, false);
        let body = self
            .0
            .update(cx, |session, cx| render_import_wizard(session, &layout, cx));
        div().size_full().child(body)
    }
}

fn found(name: &str) -> LocalDiscovery {
    LocalDiscovery {
        sources: Vec::new(),
        repos: vec![DetectedLocalRepo {
            canonical_path: format!("/repos/{name}"),
            display_name: name.to_owned(),
            modified_at_ms: Some(i64::MAX / 2),
        }],
    }
}

fn repo_names() -> Vec<String> {
    cached_local_git_repos()
        .into_iter()
        .map(|repo| repo.display_name)
        .collect()
}

#[gpui::test]
fn the_scan_runs_in_the_background_once_and_never_overwrites_an_invalidation(
    cx: &mut TestAppContext,
) {
    let _guard = test_state_guard();
    reset_import_wizard_ui_state();
    let session = test_session(cx, true);
    let runs = Arc::new(AtomicUsize::new(0));
    let start = |cx: &mut TestAppContext, name: &'static str| {
        let runs = Arc::clone(&runs);
        session.update(cx, |_, cx| {
            ensure_scan_with(
                move || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    found(name)
                },
                cx,
            );
        });
    };

    start(cx, "first");
    start(cx, "second");
    assert_eq!(runs.load(Ordering::SeqCst), 0, "nothing runs on the caller");
    assert!(session.read_with(cx, |s, _| first_scan_pending(s)));
    cx.run_until_parked();
    assert_eq!(runs.load(Ordering::SeqCst), 1, "one scan in flight");
    assert_eq!(repo_names(), ["first"]);
    assert!(!scan_pending());

    invalidate_discovery_caches(session.entity_id());
    assert_eq!(
        repo_names(),
        ["first"],
        "the old result stays while refreshing"
    );
    start(cx, "outdated");
    invalidate_discovery_caches(session.entity_id());
    cx.run_until_parked();
    assert_eq!(repo_names(), ["first"], "a stale scan is not stored");
    assert!(scan_pending());
    start(cx, "fresh");
    cx.run_until_parked();
    assert_eq!(repo_names(), ["fresh"]);
    reset_import_wizard_ui_state();
}

#[gpui::test]
fn the_wizard_says_scanning_until_the_first_result(cx: &mut TestAppContext) {
    let _guard = test_state_guard();
    reset_import_wizard_ui_state();
    let session = test_session(cx, true);
    let running = ui_state().lock().scan.begin().expect("a scan runs");

    let (host, vcx) = cx.add_window_view(|_, _| Host(session.clone()));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("workspace-picker-scanning").is_some());
    assert!(!ui_state().lock().selection_initialized);

    {
        let mut st = ui_state().lock();
        assert!(st.scan.settle(running));
        st.discovered = Some(found("fresh"));
    }
    host.update(&mut vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("workspace-picker-scanning").is_none());
    assert!(ui_state().lock().selected_paths.contains("/repos/fresh"));
    reset_import_wizard_ui_state();
}
