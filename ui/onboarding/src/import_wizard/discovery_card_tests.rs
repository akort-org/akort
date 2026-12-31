use std::sync::Arc;

use gpui::{
    AnyElement, Bounds, Entity, Modifiers, Pixels, Render, TestAppContext, VisualTestContext,
    Window, size,
};

use akort_ui_kit::layout::{LayoutRects, compute_layout};
use akort_ui_kit::project_icon::icon_exists;
use akort_ui_kit::scan_slot::ScanTicket;
use akort_ui_session::session::{ManagementView, OnboardingBatchPhase, OnboardingStep};
use akort_ui_session::test_support::test_session;

use super::super::discovery::tests::{Live, TempRepoDir, found, found_paths};
use super::super::model::ImportSourceKind::{ClaudeCode, Codex};
use super::super::scan::{LocalDiscovery, ensure_scan_with};
use super::super::state::{source_input, ui_state};
use super::super::workspace_data::{discover_workspaces_from_session, workspace_picker_summary};
use super::super::{WorkspacePickerOptions, render_import_wizard, render_workspace_picker};
use super::*;
use crate::onboarding::render_onboarding;

const CARD: &str = "workspace-picker-scanning";
const CONTAINER: &str = "workspace-picker-container";
const OPT_IN: &str = "workspace-picker-keep-older";
const SKIP: &str = "onboard-workspaces-skip";
const RETRY: &str = "workspace-picker-retry";
const SCAN_SOURCES: &str = "workspace-picker-scan-sources";
const REFRESH: &str = "import-wizard-refresh";
const DRAWER: &str = "import-history-drawer-toggle";
const PREVIEW: &str = "import-wizard-preview";
const REPREVIEW: &str = "import-wizard-repreview";
const GRID: &str = "workspace-picker-grid";
const ROWS: [&str; 4] = [
    "workspace-scan-source:Local repos",
    "workspace-scan-source:T3 Code",
    "workspace-scan-source:Claude Code",
    "workspace-scan-source:Codex",
];
const SETTLED: [&str; 7] = [
    "workspace-card-0",
    "workspace-picker-grid",
    "workspace-bucket-active",
    "workspace-bucket-older",
    "workspace-bucket-stale",
    "workspace-picker-select-all",
    "workspace-picker-select-none",
];
const MANY: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
const FAILED_CODEX: &str = "workspace-picker-failed:Codex";

fn layout_of(window: &Window) -> LayoutRects {
    let viewport = window.viewport_size();
    compute_layout(viewport.width.into(), viewport.height.into(), false, false)
}

type Draw = fn(&DesktopSession, &LayoutRects, &mut Context<DesktopSession>) -> AnyElement;

/// The onboarding of a session, whatever step it is on, or its Import dialog.
struct Surface(Entity<DesktopSession>, Draw);

impl Render for Surface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut layout = layout_of(window);
        layout.rail = None;
        let draw = self.1;
        self.0.update(cx, |session, cx| draw(session, &layout, cx))
    }
}

fn hold_scan(cx: &mut TestAppContext) -> ScanTicket {
    cx.update(|cx| {
        let scan = &mut ui_state(cx).scan;
        scan.invalidate();
        scan.begin().expect("no scan runs")
    })
}

struct Setup {
    live: Live,
    host: Entity<Surface>,
    vcx: VisualTestContext,
    hold: Option<ScanTicket>,
}

impl Setup {
    /// The workspace step, with the scan of this machine held back.
    fn open(cx: &mut TestAppContext, width: f32, height: f32) -> Self {
        Self::open_surface(cx, render_onboarding, width, height)
    }

    fn open_surface(cx: &mut TestAppContext, draw: Draw, width: f32, height: f32) -> Self {
        let live = Live::open(cx);
        let hold = hold_scan(cx);
        live.update(cx, |s, cx| {
            s.open_management(
                Some(ManagementView::Onboarding(OnboardingStep::Project)),
                cx,
            );
        });
        let (host, vcx) = cx.add_window_view(|_, _| Surface(live.session.clone(), draw));
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(width), px(height)));
        let mut setup = Self {
            live,
            host,
            vcx,
            hold: Some(hold),
        };
        setup.draw();
        setup
    }

    /// Starts discovery over at another window size, with its scan held back.
    fn scan_again(&mut self, width: f32, height: f32) {
        self.vcx.simulate_resize(size(px(width), px(height)));
        self.hold = None;
        self.hold = Some(hold_scan(&mut self.vcx));
        self.live.update(&mut self.vcx, restart_discovery);
        self.draw();
    }

    fn draw(&mut self) {
        self.host.update(&mut self.vcx, |_, cx| cx.notify());
        self.vcx.run_until_parked();
    }

    fn settle_with(&mut self, on_disk: LocalDiscovery) {
        self.hold = None;
        self.live.scan_finds(&mut self.vcx, on_disk, |_| {});
        self.live.settle(&mut self.vcx);
        self.draw();
    }

    /// Runs discovery again on what is `on_disk`.
    fn settle_again(&mut self, on_disk: LocalDiscovery) {
        self.hold = None;
        self.live.scan_finds(&mut self.vcx, on_disk, |cx| {
            self.live.update(cx, restart_discovery)
        });
        self.live.settle(&mut self.vcx);
        self.draw();
    }

    fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
        let bounds = self.vcx.debug_bounds(selector);
        bounds.unwrap_or_else(|| panic!("`{selector}` is not shown"))
    }

    fn has(&mut self, selector: &'static str) -> bool {
        self.vcx.debug_bounds(selector).is_some()
    }

    fn click(&mut self, selector: &'static str) {
        let at = self.bounds(selector).center();
        self.vcx.simulate_click(at, Modifiers::default());
        self.draw();
    }

    fn click_and_answer(&mut self, selector: &'static str) {
        self.click(selector);
        self.answer();
    }

    /// Long enough for a request and the reads that follow it.
    fn answer(&mut self) {
        for _ in 0..5 {
            self.live.pump(&mut self.vcx);
        }
        self.draw();
    }

    fn manifests(&mut self) -> usize {
        self.live
            .update(&mut self.vcx, |s, _| s.import_manifests().len())
    }

    fn scanning(&mut self) -> bool {
        self.live.summary(&mut self.vcx).scanning
    }

    fn set_batch(&mut self, phase: OnboardingBatchPhase) {
        self.live.update(&mut self.vcx, |s, _| {
            s.onboarding_workspaces_batch.phase = phase
        });
        self.draw();
    }

    fn step(&mut self) -> Option<ManagementView> {
        self.live.update(&mut self.vcx, |s, _| s.active_management)
    }

    /// Width of the painted fill as a share of its track.
    fn painted_fraction(&mut self) -> f32 {
        let track = self.bounds("workspace-picker-scan-bar");
        let accent: gpui::Hsla = theme::ACCENT.into();
        let (quads, scale) = self
            .vcx
            .update(|window, _| (window.painted_quads(), window.scale_factor()));
        let fill = quads.into_iter().find(|quad| {
            let y = f32::from(track.origin.y) * scale;
            quad.background == accent.into() && (quad.bounds.origin.y.0 - y).abs() < 1.0
        });
        fill.map_or(0.0, |quad| {
            quad.bounds.size.width.0 / (f32::from(track.size.width) * scale)
        })
    }
}

fn assert_inside(outer: Bounds<Pixels>, inner: Bounds<Pixels>, what: &str) {
    assert!(
        inner.top() >= outer.top()
            && inner.bottom() <= outer.bottom()
            && inner.left() >= outer.left()
            && inner.right() <= outer.right(),
        "{what}: {inner:?} leaves {outer:?}"
    );
}

#[gpui::test]
fn only_the_scanning_card_shows_until_everything_appears_at_once(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    setup.live.seed(ClaudeCode);
    setup.live.seed(Codex);
    assert!(setup.has("workspace-scan-checked:0 of 4 sources checked"));
    assert!(setup.has("workspace-scan-status:Local repos:Scanning"));
    assert!(setup.has("workspace-scan-status:Codex:Waiting"));
    assert!(setup.painted_fraction().abs() < f32::EPSILON);

    let on_disk = found(&[ClaudeCode, Codex], &["a", "b"]);
    setup.hold = None;
    setup.live.update(&mut setup.vcx, |_, cx| {
        ensure_scan_with(move || on_disk, cx)
    });
    let mut fractions = vec![0.0];
    for _ in 0..200 {
        setup.draw();
        let scanning = setup.live.summary(&mut setup.vcx).scanning;
        assert_eq!(setup.has(CARD), scanning);
        for selector in SETTLED {
            assert_eq!(setup.has(selector), !scanning, "{selector}");
        }
        if !scanning {
            break;
        }
        for row in ROWS {
            assert!(setup.has(row), "{row}");
        }
        fractions.push(setup.painted_fraction());
        setup.live.pump(&mut setup.vcx);
    }
    assert!(!setup.has(CARD), "discovery settles");
    assert!(fractions.is_sorted(), "{fractions:?}");
    let last = fractions.last().copied().unwrap_or_default();
    assert!(last > 0.1 && last < 1.0, "{fractions:?}");
    assert!(setup.has("workspace-card-1"));
}

#[gpui::test]
fn skip_and_continue_wait_for_the_scan_and_back_does_not(cx: &mut TestAppContext) {
    let here = Some(ManagementView::Onboarding(OnboardingStep::Project));
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    for blocked in [SKIP, "import-next"] {
        setup.click(blocked);
        assert_eq!(setup.step(), here, "{blocked}");
    }
    setup.click("import-back");
    let connect = Some(ManagementView::Onboarding(OnboardingStep::Connect));
    assert_eq!(setup.step(), connect);

    setup
        .live
        .update(&mut setup.vcx, |s, cx| s.open_management(here, cx));
    setup.settle_with(found(&[Codex], &["a"]));
    assert!(
        setup.has(FAILED_CODEX),
        "nothing previews an unseeded source"
    );
    setup.click(SKIP);
    let launch = Some(ManagementView::Onboarding(OnboardingStep::Launch));
    assert_eq!(setup.step(), launch);
}

#[gpui::test]
fn continue_works_after_a_source_failed(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    let repo_a = TempRepoDir::new("a");
    setup.live.seed_folder("dir", repo_a.path());
    setup.settle_with(found_paths(&[Codex], &[("a", repo_a.path())]));
    assert!(setup.has(FAILED_CODEX));
    setup.click("import-next");
    for _ in 0..20 {
        setup.answer();
    }
    let launch = Some(ManagementView::Onboarding(OnboardingStep::Launch));
    let batch = setup
        .live
        .update(&mut setup.vcx, |s, _| s.onboarding_workspaces_batch.clone());
    assert_eq!(setup.step(), launch, "{batch:?}");
    assert_eq!(setup.manifests(), 1, "the repo is imported");
}

#[gpui::test]
fn the_result_is_painted_without_being_asked_for(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    setup.hold = None;
    setup
        .live
        .scan_finds(&mut setup.vcx, found(&[], &["a"]), |_| {});
    for _ in 0..50 {
        setup.live.pump(&mut setup.vcx);
    }
    assert!(!setup.has(CARD) && setup.has("workspace-card-0"));
}

#[gpui::test]
fn a_held_source_disables_its_preview_button(cx: &mut TestAppContext) {
    let mut setup = Setup::open_surface(cx, render_import_wizard, 1512.0, 2000.0);
    setup.live.seed(Codex);
    setup.settle_with(found(&[], &["a"]));
    setup.live.update(&mut setup.vcx, |_, cx| {
        ui_state(cx).source_kind = Codex;
        source_input(Codex, cx).update(cx, |input, cx| input.set_text("/src/codex", cx));
    });
    setup.click(DRAWER);
    setup.live.refuse(&["list items"]);
    setup.click_and_answer(PREVIEW);
    let error = |setup: &mut Setup| {
        let live = &setup.live;
        live.update(&mut setup.vcx, |s, _| {
            let error = s.last_error.clone();
            s.clear_last_error();
            error
        })
    };
    assert!(error(&mut setup).is_some_and(|e| e.contains("host down")));
    setup.live.update(&mut setup.vcx, |s, _| {
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert!(s.toasts.is_empty());
    });
    setup.draw();
    setup.click_and_answer(PREVIEW);
    assert_eq!(error(&mut setup), None, "a disabled button does nothing");
    assert_eq!(setup.manifests(), 1);

    setup.live.refuse(&[]);
    setup.settle_again(found(&[], &["a"]));
    setup.click_and_answer(PREVIEW);
    assert_eq!(setup.manifests(), 2, "the same click works again");
}

#[gpui::test]
fn settling_moves_nothing_in_onboarding(cx: &mut TestAppContext) {
    let setup = Setup::open(cx, 1512.0, 960.0);
    assert_settling_moves_nothing(setup, Some(160.0));
}

#[gpui::test]
fn settling_moves_nothing_in_the_import_dialog(cx: &mut TestAppContext) {
    let setup = Setup::open_surface(cx, render_import_wizard, 1512.0, 960.0);
    assert_settling_moves_nothing(setup, None);
}

/// `short_grid_h` is the grid height of the 720 px window.
fn assert_settling_moves_nothing(mut setup: Setup, short_grid_h: Option<f32>) {
    let results: [&[&str]; 3] = [&[], &["a"], &MANY];
    for (width, height) in [
        (1512.0, 960.0),
        (1280.0, 720.0),
        (2560.0, 1440.0),
        (640.0, 860.0),
        (480.0, 700.0),
    ] {
        let what = format!("{width}x{height}");
        setup.scan_again(width, height);
        let container = setup.bounds(CONTAINER);
        let opt_in = setup.bounds(OPT_IN);
        if let Some(grid_h) = short_grid_h.filter(|_| height == 720.0) {
            assert_eq!(container.size.height, px(full_container_h(grid_h)));
        }
        for part in ROWS.into_iter().chain([CARD, "workspace-picker-scan-bar"]) {
            let inner = setup.bounds(part);
            assert_inside(container, inner, &format!("{what} {part}"));
        }
        let rows = ROWS.map(|row| setup.bounds(row));
        assert!(rows.windows(2).all(|w| w[0].bottom() <= w[1].top()));

        for repos in results {
            for failed in [&[][..], &[Codex]] {
                let what = format!("{what}, {} repos, failed {failed:?}", repos.len());
                setup.settle_again(found(failed, repos));
                assert_eq!(setup.has(FAILED_CODEX), !failed.is_empty(), "{what}");
                assert_eq!(setup.bounds(CONTAINER), container, "{what}");
                assert_eq!(setup.bounds(OPT_IN), opt_in, "{what}");
                let footer_top = container.bottom() - px(CONTAINER_BAR_H + 1.0);
                assert_eq!(setup.bounds(GRID).bottom(), footer_top, "{what}");
                if !failed.is_empty() {
                    let retry = setup.bounds(RETRY);
                    assert_inside(container, retry, &what);
                }
            }
        }
    }
}

#[gpui::test]
fn drawer_previews_wait_for_discovery(cx: &mut TestAppContext) {
    let mut setup = Setup::open_surface(cx, render_import_wizard, 1512.0, 2000.0);
    setup.live.seed(Codex);
    setup.live.update(&mut setup.vcx, |_, cx| {
        ui_state(cx).source_kind = Codex;
        source_input(Codex, cx).update(cx, |input, cx| input.set_text("/src/codex", cx));
    });
    setup.click(DRAWER);
    setup.click_and_answer(PREVIEW);
    assert!(setup.scanning());
    assert_eq!(setup.manifests(), 0, "no preview during discovery");

    setup.settle_with(found(&[], &["a"]));
    setup.click_and_answer(PREVIEW);
    assert_eq!(setup.manifests(), 1);

    setup.live.update(&mut setup.vcx, |s, cx| {
        let manifest_ref = s.import_manifests()[0].r#ref.clone();
        s.cancel_import(manifest_ref.expect("a manifest has a ref"), cx);
    });
    setup.answer();
    setup.scan_again(1512.0, 2000.0);
    setup.click_and_answer(REPREVIEW);
    assert!(setup.scanning());
    assert_eq!(setup.manifests(), 1, "no second preview during discovery");

    setup.settle_with(found(&[], &["a"]));
    setup.click_and_answer(REPREVIEW);
    assert_eq!(setup.manifests(), 2);
}

#[gpui::test]
fn nothing_is_resolved_or_counted_before_discovery_settles(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    setup.live.seed(Codex);
    setup.settle_with(found(&[Codex], &["a", "b"]));
    assert_eq!(setup.live.summary(&mut setup.vcx).total_discovered, 2);

    setup.scan_again(1512.0, 960.0);
    setup.live.pump(&mut setup.vcx);
    setup.live.update(&mut setup.vcx, |s, cx| {
        assert!(!s.snapshot.import_items.is_empty());
        let snapshot = Arc::make_mut(&mut s.snapshot);
        for item in Arc::make_mut(&mut snapshot.import_items).values_mut() {
            item.workspace_root = Some("/repos/imported".to_owned());
        }
        assert_eq!(discover_workspaces_from_session(s, cx).len(), 3);
        let layout = compute_layout(1512.0, 960.0, false, false);
        let options = WorkspacePickerOptions::default();
        let (_, drawn) = render_workspace_picker(s, &layout, options, cx);
        for summary in [drawn, workspace_picker_summary(s, cx)] {
            assert!(summary.scanning && summary.keep_older_history_background);
            assert_eq!(summary.discovery.sources.len(), ROWS.len());
            let counts = [
                summary.total_discovered,
                summary.selected_count,
                summary.active_count,
                summary.older_count,
                summary.stale_count,
            ];
            assert_eq!((counts, summary.selected_threads), ([0; 5], 0));
        }
    });
}

#[gpui::test]
fn discovery_cannot_be_restarted_during_an_import_batch(cx: &mut TestAppContext) {
    let mut setup = Setup::open_surface(cx, render_import_wizard, 1512.0, 960.0);
    setup.settle_with(found(&[Codex], &["a"]));
    for control in [RETRY, SCAN_SOURCES, REFRESH] {
        setup.set_batch(OnboardingBatchPhase::Running);
        setup.click(control);
        assert!(!setup.scanning(), "{control} during a batch");

        setup.set_batch(OnboardingBatchPhase::Idle);
        setup.click(control);
        assert!(setup.scanning(), "{control} after the batch");
        setup.settle_again(found(&[Codex], &["a"]));
    }
}

#[gpui::test]
fn a_failure_is_named_and_can_be_tried_again(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    setup.settle_with(found(&[Codex], &["a"]));
    assert!(setup.has(FAILED_CODEX) && setup.has("workspace-card-0"));

    setup.live.seed(Codex);
    setup.click(RETRY);
    assert!(setup.has(CARD) && !setup.has(RETRY));
    setup.settle_with(found(&[Codex], &["a"]));
    assert!(!setup.has(FAILED_CODEX) && !setup.has(RETRY));
    assert!(setup.has("workspace-card-0"));
}

#[gpui::test]
fn saved_imports_that_cannot_be_listed_are_named(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    setup.live.refuse(&["list imports"]);
    setup.settle_again(found(&[], &["a"]));
    assert!(setup.has("workspace-picker-failed:Saved imports"));
    assert!(setup.has(RETRY));
}

#[gpui::test]
fn a_shadow_session_never_shows_the_scanning_card(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.open_management(
            Some(ManagementView::Onboarding(OnboardingStep::Project)),
            cx,
        );
    });
    let (host, vcx) = cx.add_window_view(|_, _| Surface(session.clone(), render_onboarding));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(960.0)));
    for _ in 0..3 {
        host.update(&mut vcx, |_, cx| cx.notify());
        vcx.run_until_parked();
        assert!(vcx.debug_bounds(CARD).is_none());
        assert!(vcx.debug_bounds("workspace-bucket-active").is_some());
    }
    session.update(&mut vcx, restart_discovery);
    vcx.run_until_parked();
    assert!(vcx.debug_bounds(CARD).is_none());
}

#[test]
fn every_status_has_its_own_word_and_a_real_icon() {
    use DiscoveryStatus::{Done, Failed, NotFound, Pending, Scanning};
    let all = [Pending, Scanning, Done, NotFound, Failed];
    let words: std::collections::HashSet<_> = all.into_iter().map(status_word).collect();
    assert_eq!(words.len(), all.len());
    assert!(
        all.into_iter()
            .all(|status| icon_exists(status_icon(status).0))
    );
    assert_eq!(join_labels(&["A"]), "A");
    assert_eq!(join_labels(&["A", "B", "C"]), "A, B and C");
}

#[gpui::test]
fn step_3_is_reached_while_history_runs_and_shows_status(cx: &mut TestAppContext) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    let repo_a = TempRepoDir::new("a");
    setup.live.seed_for_workspace(Codex, repo_a.path());
    setup.live.seed_folder("dir", repo_a.path());
    setup.settle_with(found_paths(&[Codex], &[("a", repo_a.path())]));
    setup.draw();

    let gate = setup.live.hold("commit import");
    gate.add_permits(1);
    setup.click("import-next");
    let launch = Some(ManagementView::Onboarding(OnboardingStep::Launch));
    for _ in 0..40 {
        setup.answer();
        if setup.step() == launch {
            break;
        }
    }
    setup.live.unhold("commit import");
    assert_eq!(
        setup.step(),
        launch,
        "Step 3 reached before history finishes"
    );
    let active = setup
        .live
        .update(&mut setup.vcx, |s, _| s.history_import.is_active());
    assert!(active, "history import is still running");
    let status = setup.live.update(&mut setup.vcx, |s, _| {
        super::super::history_import_status_copy(&s.history_import)
    });
    assert_eq!(
        status.as_deref(),
        Some("Importing Codex history in the background (0/1)")
    );
    let (opened_a, expected_row) = setup.live.update(&mut setup.vcx, |s, _| {
        let projects = s.all_projects();
        let opened_a = projects.iter().any(|p| {
            p.workspace_ref
                .as_ref()
                .is_some_and(|w| w.id == repo_a.path())
        });
        let names: Vec<String> = projects.iter().take(3).map(|p| p.name.clone()).collect();
        let expected = format!(
            "onboard-summary-workspaces:{} workspace{} ready · {} · Importing Codex history in the background (0/1)",
            projects.len(),
            if projects.len() == 1 { "" } else { "s" },
            names.join(", "),
        );
        (opened_a, expected)
    });
    assert!(opened_a, "selected repo opened before history finished");
    let expected_row: &'static str = expected_row.leak();
    assert!(
        setup.has(expected_row),
        "Step 3 Workspaces row shows ready workspaces and background history status: {expected_row}"
    );

    gate.add_permits(1);
    for _ in 0..30 {
        setup.answer();
        if !setup
            .live
            .update(&mut setup.vcx, |s, _| s.history_import.is_active())
        {
            break;
        }
    }
    assert!(
        !setup
            .live
            .update(&mut setup.vcx, |s, _| s.history_import.is_active())
    );
}

#[gpui::test]
fn history_failure_is_visible_in_step_3_and_wizard_and_retry_calls_through(
    cx: &mut TestAppContext,
) {
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    let repo_a = TempRepoDir::new("a");
    setup.live.seed_for_workspace(Codex, repo_a.path());
    setup.live.seed_folder("dir", repo_a.path());
    setup.settle_with(found_paths(&[Codex], &[("a", repo_a.path())]));
    setup.live.refuse(&["commit import"]);
    setup.click("import-next");
    for _ in 0..40 {
        setup.answer();
        let failed = setup.live.update(&mut setup.vcx, |s, _| {
            !s.history_import.is_active() && s.history_import.failures().next().is_some()
        });
        if failed {
            break;
        }
    }
    let failure_msg = setup.live.update(&mut setup.vcx, |s, _| {
        super::super::history_failure_messages(&s.history_import)
            .into_iter()
            .map(|(_, msg)| msg)
            .collect::<Vec<_>>()
            .join(" · ")
    });
    assert!(failure_msg.contains("Codex history:"), "{failure_msg}");
    assert!(setup.has(format!("onboard-start-failures:{failure_msg}").leak()));
    assert!(setup.has("onboard-start-history-retry"));

    let before_retry = setup.live.count("commit import");
    setup.live.refuse(&[]);
    setup.click("onboard-start-history-retry");
    for _ in 0..40 {
        setup.answer();
        let done = setup.live.update(&mut setup.vcx, |s, _| {
            !s.history_import.is_active() && s.history_import.failures().next().is_none()
        });
        if done {
            break;
        }
    }
    assert!(setup.live.count("commit import") > before_retry);
    assert!(!setup.has("onboard-start-history-retry"));

    let mut wiz = Setup::open_surface(cx, render_import_wizard, 1512.0, 960.0);
    let repo_w = TempRepoDir::new("w");
    wiz.live.seed_for_workspace(Codex, repo_w.path());
    wiz.live.seed_folder("dir", repo_w.path());
    wiz.settle_with(found_paths(&[Codex], &[("w", repo_w.path())]));
    wiz.live.refuse(&["commit import"]);
    wiz.click("workspace-picker-import-cta");
    for _ in 0..40 {
        wiz.answer();
        let failed = wiz.live.update(&mut wiz.vcx, |s, _| {
            !s.history_import.is_active() && s.history_import.failures().next().is_some()
        });
        if failed {
            break;
        }
    }
    let wiz_msg = wiz.live.update(&mut wiz.vcx, |s, _| {
        super::super::history_failure_messages(&s.history_import)
            .into_iter()
            .map(|(_, msg)| msg)
            .collect::<Vec<_>>()
            .join(" · ")
    });
    assert!(wiz.has(format!("import-wizard-errors:{wiz_msg}").leak()));
    assert!(wiz.has("import-wizard-history-retry"));

    let before_wiz_retry = wiz.live.count("commit import");
    wiz.live.refuse(&[]);
    wiz.click("import-wizard-history-retry");
    for _ in 0..40 {
        wiz.answer();
        let done = wiz.live.update(&mut wiz.vcx, |s, _| {
            !s.history_import.is_active() && s.history_import.failures().next().is_none()
        });
        if done {
            break;
        }
    }
    assert!(wiz.live.count("commit import") > before_wiz_retry);
    assert!(!wiz.has("import-wizard-history-retry"));
}

#[gpui::test]
fn cta_is_enabled_during_history_and_locked_during_open(cx: &mut TestAppContext) {
    let here = Some(ManagementView::Onboarding(OnboardingStep::Project));
    let launch = Some(ManagementView::Onboarding(OnboardingStep::Launch));
    let mut setup = Setup::open(cx, 1512.0, 960.0);
    let repo_a = TempRepoDir::new("a");
    setup.live.seed_for_workspace(Codex, repo_a.path());
    setup.live.seed_folder("dir", repo_a.path());
    setup.settle_with(found_paths(&[Codex], &[("a", repo_a.path())]));

    setup.set_batch(OnboardingBatchPhase::Running);
    setup.click("import-next");
    assert_eq!(setup.step(), here, "Step 2 CTA locked during open phase");

    setup.set_batch(OnboardingBatchPhase::Idle);
    let gate = setup.live.hold("commit import");
    gate.add_permits(1);
    setup.click("import-next");
    for _ in 0..40 {
        setup.answer();
        if setup.step() == launch {
            break;
        }
    }
    setup.live.unhold("commit import");
    assert_eq!(setup.step(), launch);
    assert!(
        setup
            .live
            .update(&mut setup.vcx, |s, _| s.history_import.is_active())
    );

    setup.click("launch-back");
    assert_eq!(setup.step(), here);
    setup.click("import-next");
    for _ in 0..40 {
        setup.answer();
        if setup.step() == launch {
            break;
        }
    }
    assert_eq!(setup.step(), launch, "Step 2 CTA works while history runs");

    gate.add_permits(1);
    setup.answer();

    let mut wiz = Setup::open_surface(cx, render_import_wizard, 1512.0, 960.0);
    let repo_wa = TempRepoDir::new("wa");
    let repo_wb = TempRepoDir::new("wb");
    wiz.live.seed_for_workspace(Codex, repo_wa.path());
    wiz.live.seed_folder("dir", repo_wa.path());
    wiz.live.seed_folder("dir", repo_wb.path());
    wiz.settle_with(found_paths(&[Codex], &[("wa", repo_wa.path())]));
    wiz.set_batch(OnboardingBatchPhase::Running);
    let before = wiz.live.count("commit import");
    wiz.click("workspace-picker-import-cta");
    wiz.answer();
    assert_eq!(
        wiz.live.count("commit import"),
        before,
        "picker CTA locked during open"
    );

    wiz.set_batch(OnboardingBatchPhase::Idle);
    let gate = wiz.live.hold("commit import");
    gate.add_permits(1);
    wiz.click("workspace-picker-import-cta");
    for _ in 0..40 {
        wiz.answer();
        if wiz
            .live
            .update(&mut wiz.vcx, |s, _| s.history_import.is_active())
        {
            break;
        }
    }
    wiz.live.unhold("commit import");
    assert!(
        wiz.live
            .update(&mut wiz.vcx, |s, _| s.history_import.is_active())
    );
    wiz.live.update(&mut wiz.vcx, |s, cx| {
        assert!(super::super::add_manual_folder_path(s, repo_wb.path(), cx));
        super::super::set_selected_workspace_paths([repo_wb.path().to_owned()], cx);
    });
    wiz.draw();
    wiz.click("workspace-picker-import-cta");
    for _ in 0..20 {
        wiz.answer();
    }
    assert!(wiz.live.update(&mut wiz.vcx, |s, _| {
        s.all_projects().iter().any(|p| {
            p.workspace_ref
                .as_ref()
                .is_some_and(|w| w.id == repo_wb.path())
        })
    }));
    gate.add_permits(1);
    wiz.answer();
}
