use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{
    Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div, px, size,
};

use super::super::discovery::tests::Live;
use super::super::discovery::{DiscoveryStatus, discovery_settled};
use super::super::render_import_wizard;
use super::super::state::invalidate_discovery_caches;
use super::*;
use akort_ui_kit::layout::compute_layout;
use akort_ui_session::test_support::test_session;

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
        repos: vec![DetectedLocalRepo {
            canonical_path: format!("/repos/{name}"),
            display_name: name.to_owned(),
            modified_at_ms: Some(i64::MAX / 2),
        }],
        ..LocalDiscovery::default()
    }
}

fn repo_names(cx: &mut TestAppContext) -> Vec<String> {
    cx.update(cached_local_git_repos)
        .into_iter()
        .map(|repo| repo.display_name)
        .collect()
}

#[gpui::test]
fn the_scan_runs_in_the_background_once_and_never_overwrites_an_invalidation(
    cx: &mut TestAppContext,
) {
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
    assert!(cx.update(scan_pending));
    cx.run_until_parked();
    assert_eq!(runs.load(Ordering::SeqCst), 1, "one scan in flight");
    assert_eq!(repo_names(cx), ["first"]);
    assert!(!cx.update(scan_pending));

    cx.update(|cx| invalidate_discovery_caches(session.entity_id(), cx));
    assert_eq!(
        repo_names(cx),
        ["first"],
        "the old result stays while refreshing"
    );
    start(cx, "outdated");
    cx.update(|cx| invalidate_discovery_caches(session.entity_id(), cx));
    cx.run_until_parked();
    assert_eq!(repo_names(cx), ["first"], "a stale scan is not stored");
    assert!(cx.update(scan_pending));
    start(cx, "fresh");
    cx.run_until_parked();
    assert_eq!(repo_names(cx), ["fresh"]);
}

#[gpui::test]
fn the_wizard_says_scanning_until_discovery_settles(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    let running = cx
        .update(|cx| ui_state(cx).scan.begin())
        .expect("a scan runs");

    let (host, vcx) = cx.add_window_view(|_, _| Host(live.session.clone()));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("workspace-picker-scanning").is_some());
    assert!(!vcx.update(|_, cx| ui_state(cx).selection_initialized));

    vcx.update(|_, cx| {
        let st = ui_state(cx);
        assert!(st.scan.settle(running));
        st.discovered = Some(found("fresh"));
    });
    host.update(&mut vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    assert!(live.update(&mut vcx, |s, cx| !discovery_settled(s, cx)));
    assert!(!vcx.update(|_, cx| ui_state(cx).selection_initialized));

    live.settle(&mut vcx);
    host.update(&mut vcx, |_, cx| cx.notify());
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("workspace-picker-scanning").is_none());
    assert!(vcx.update(|_, cx| ui_state(cx).selected_paths.contains("/repos/fresh")));
}

/// Tests of one process each run their own app; a scan shared between them changed pictures at random.
#[gpui::test]
fn a_scan_in_one_app_is_not_seen_by_another(cx_a: &mut TestAppContext, cx_b: &mut TestAppContext) {
    let scan = |cx: &mut TestAppContext, name: &'static str| {
        let session = test_session(cx, true);
        session.update(cx, |_, cx| ensure_scan_with(move || found(name), cx));
        cx.run_until_parked();
    };
    scan(cx_a, "a");
    assert_eq!(repo_names(cx_a), ["a"]);
    assert!(repo_names(cx_b).is_empty());
    scan(cx_b, "b");
    assert_eq!(repo_names(cx_b), ["b"]);
    assert_eq!(repo_names(cx_a), ["a"]);
}

#[gpui::test]
fn a_scan_that_never_ends_fails_for_every_waiting_session(cx: &mut TestAppContext) {
    let sessions = [Live::open(cx), Live::open(cx)];
    sessions[0].update(cx, |_, cx| follow_scan(std::future::pending(), cx));
    for live in &sessions {
        live.drive(cx);
        live.pump(cx);
    }
    cx.executor()
        .advance_clock(SCAN_TIMEOUT - Duration::from_secs(1));
    for live in &sessions {
        live.pump(cx);
        assert!(live.summary(cx).scanning);
    }
    cx.executor().advance_clock(Duration::from_secs(1));
    for live in &sessions {
        let summary = live.settle(cx);
        let statuses = summary.discovery.sources.iter().map(|s| s.status);
        assert!(statuses.eq([DiscoveryStatus::Failed; 4]));
    }
}

#[cfg(unix)]
#[test]
fn only_an_absent_path_is_quietly_not_found() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::super::detect::{
        detect_local_git_repos_with_aliases_in_roots as scan_roots, scan_local_sources_under,
    };
    use akort_ui_session::test_support::TestDir;

    let home = TestDir::new();
    let home = home.path();
    assert_eq!(scan_local_sources_under(home), Default::default());
    assert!(!scan_roots(&[home.join("projects")]).is_incomplete);

    std::fs::write(home.join(".t3"), b"a file").expect("written");
    symlink(".claude", home.join(".claude")).expect("a link to itself");
    std::fs::create_dir(home.join(".codex")).expect("made");
    let scan = scan_local_sources_under(home);
    let kinds: Vec<_> = scan.found.iter().map(|source| source.kind).collect();
    assert_eq!(kinds, [ImportSourceKind::Codex]);
    assert_eq!(
        scan.failed,
        [ImportSourceKind::T3Code, ImportSourceKind::ClaudeCode]
    );

    let (code, locked) = (home.join("code"), home.join("locked"));
    std::fs::create_dir_all(code.join("alpha/.git")).expect("made");
    std::fs::create_dir(&locked).expect("made");
    let scan = scan_roots(&[home.join(".t3/sub"), code.clone()]);
    assert!(scan.is_incomplete, "a root that cannot be looked up");
    assert_eq!(scan.repos.len(), 1, "the rest is still found");

    let broken = home.join("broken");
    std::fs::create_dir_all(broken.join("beta")).expect("made");
    symlink(".git", broken.join("beta/.git")).expect("a link to itself");
    let scan = scan_roots(&[broken, code.clone()]);
    assert!(scan.is_incomplete, "a folder that may be a repo");
    assert_eq!(scan.repos.len(), 1);

    let set_mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&locked, mode).expect("mode set");
    };
    set_mode(0o000);
    let is_root = std::fs::read_dir(&locked).is_ok();
    let scan = scan_roots(&[locked.clone(), code]);
    let around = scan_roots(&[home.to_path_buf()]);
    set_mode(0o700);
    assert!(!around.is_incomplete, "a folder nobody here may enter");
    assert_eq!(scan.is_incomplete, !is_root, "a root that cannot be listed");
    assert_eq!(scan.repos.len(), 1);
}
