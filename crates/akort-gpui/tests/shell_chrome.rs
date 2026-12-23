use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
use akort_gpui::RootView;
use akort_gpui::session::{
    DesktopSession, ManagementView, PanelTab, SettingsPage, bootstrap_store,
};
use akort_gpui::text_input::{TextInputConfig, input_for};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, px, size,
};

const HOME: Option<ManagementView> = Some(ManagementView::Home);

struct Shell {
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

impl Shell {
    fn open(cx: &mut TestAppContext) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::with_storage(
                connected.client.clone(),
                scope,
                Arc::new(MemoryDeviceStorage::new()),
            );
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            let mut s =
                DesktopSession::new(rt.clone(), store, shadow, "Shadow", mission_id, false, cx);
            s.projects_loaded = true;
            s
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut shell = Self {
            session,
            vcx: vcx.clone(),
        };
        shell.resize(1440.0, 900.0);
        shell
    }

    fn resize(&mut self, w: f32, h: f32) {
        self.vcx.simulate_resize(size(px(w), px(h)));
        self.vcx.run_until_parked();
    }

    fn bounds(&mut self, id: &'static str) -> Bounds<Pixels> {
        self.vcx.debug_bounds(id).unwrap_or_else(|| panic!("{id}"))
    }

    fn click(&mut self, id: &'static str) {
        let center = self.bounds(id).center();
        self.vcx.simulate_click(center, Modifiers::none());
        self.vcx.run_until_parked();
    }

    fn press(&mut self, keys: &str) {
        self.vcx.simulate_keystrokes(keys);
        self.vcx.run_until_parked();
    }

    fn read<T>(&self, f: impl FnOnce(&DesktopSession) -> T) -> T {
        self.session.read_with(&self.vcx, |s, _| f(s))
    }
}

#[gpui::test]
fn brand_and_home_rows_open_home_in_every_rail(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    for id in ["rail-brand", "rail-home"] {
        shell.click(id);
        assert_eq!(shell.read(|s| s.active_management), HOME, "{id}");
        shell.press("escape");
        assert_eq!(shell.read(|s| s.active_management), None);
    }
    shell.press("ctrl-b");
    for id in ["folded-brand", "folded-home"] {
        shell.click(id);
        assert_eq!(shell.read(|s| s.active_management), HOME, "{id}");
        assert!(
            shell.read(|s| s.sidebar_collapsed),
            "Home keeps the rail folded"
        );
        shell.press("escape");
    }
    shell.resize(1080.0, 1920.0);
    shell.press("ctrl-b");
    assert!(shell.read(|s| s.drawer_open));
    shell.click("rail-home");
    assert_eq!(shell.read(|s| s.active_management), HOME);
    assert!(!shell.read(|s| s.drawer_open));
}

#[gpui::test]
fn sidebar_folds_on_full_pages(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.click("rail-home");
    assert!(shell.vcx.debug_bounds("folded-home").is_none());
    shell.press("ctrl-b");
    assert!(shell.vcx.debug_bounds("folded-home").is_some());
    assert!(shell.vcx.debug_bounds("rail-home").is_none());
}

#[gpui::test]
fn panel_toggle_hides_the_panel_and_a_tab_reopens_it(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.click("chrome-panel-toggle");
    assert!(shell.read(|s| s.panel_collapsed));
    shell.click("tab-Plan");
    shell.read(|s| {
        assert!(!s.panel_collapsed);
        assert_eq!(s.active_tab, PanelTab::Plan);
    });
    shell.press("ctrl-j");
    assert!(shell.read(|s| s.panel_collapsed));
    shell.press("cmd-j");
    assert!(!shell.read(|s| s.panel_collapsed));

    shell.click("rail-home");
    shell.press("ctrl-j");
    assert!(
        !shell.read(|s| s.panel_collapsed),
        "pages have no side panel"
    );
    shell.press("escape");
    shell.resize(1080.0, 1920.0);
    shell.press("ctrl-j");
    assert!(
        !shell.read(|s| s.panel_collapsed),
        "portrait keeps its split"
    );
    assert!(shell.vcx.debug_bounds("chrome-panel-toggle").is_none());
}

#[gpui::test]
fn header_groups_never_overlap(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    for (w, h) in [
        (900.0, 700.0),
        (1280.0, 800.0),
        (1512.0, 960.0),
        (1080.0, 1920.0),
        (640.0, 860.0),
    ] {
        shell.resize(w, h);
        let (left, right) = (shell.bounds("chrome-left"), shell.bounds("chrome-right"));
        assert!(
            left.right() <= right.left(),
            "{w}x{h}: {left:?} vs {right:?}"
        );
        assert!(right.right() <= px(w), "{w}x{h}: {right:?}");
        assert!(left.size.width >= px(100.0), "{w}x{h}: {left:?}");
    }
}

#[gpui::test]
fn thread_menu_hangs_from_the_pause_button(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    for (w, h) in [(1440.0, 900.0), (1080.0, 1920.0)] {
        shell.resize(w, h);
        shell.click("pause-tree-chevron");
        let (pause, menu) = (shell.bounds("chrome-pause"), shell.bounds("thread-menu"));
        assert_eq!(menu.right(), pause.right(), "{w}x{h}");
        assert!(menu.top() >= pause.bottom());
        shell.press("escape");
    }
}

#[gpui::test]
fn new_thread_dialog_is_centred_in_the_window(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    for (w, h) in [(1280.0, 800.0), (1512.0, 960.0), (1080.0, 1920.0)] {
        shell.resize(w, h);
        shell.press("ctrl-n");
        shell.vcx.executor().allow_parking();
        let center = shell.bounds("new-thread-card").center();
        assert!((center.x - px(w / 2.0)).abs() <= px(1.0), "{w}x{h}");
        assert!((center.y - px(h / 2.0)).abs() <= px(8.0), "{w}x{h}");
        shell.press("escape");
    }
}

#[gpui::test]
fn thread_rows_share_one_height_whatever_their_state(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let ids = shell.read(|s| s.snapshot.missions.keys().cloned().collect::<Vec<_>>());
    assert!(ids.len() > 2);
    for id in ids {
        let row = shell.bounds(Box::leak(format!("rail-mission-{id}").into_boxed_str()));
        assert_eq!(row.size.height, px(32.0), "{id}");
    }
}

#[gpui::test]
fn panel_shortcut_works_while_typing(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.press("ctrl-n");
    let input = shell.vcx.update(|_, cx| {
        input_for(
            "new-thread-prompt",
            TextInputConfig::composer("What do you want to work on? (optional)"),
            cx,
        )
    });
    shell.vcx.simulate_input("draft");
    shell.press("ctrl-j");
    assert!(shell.read(|s| s.panel_collapsed));
    let text = input.read_with(&shell.vcx, |i, _| i.text().to_owned());
    assert_eq!(text, "draft", "the chord must not reach the input");
}

#[gpui::test]
fn project_actions_appear_on_hover_only(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let pid = shell.read(|s| s.active_mission().expect("thread").project_id.clone());
    let row: &'static str = Box::leak(format!("rail-project-{pid}").into_boxed_str());
    let settings: &'static str = Box::leak(format!("rail-project-settings-{pid}").into_boxed_str());
    assert!(shell.vcx.debug_bounds(settings).is_none());
    let hover = shell.bounds(row).center();
    shell
        .vcx
        .simulate_mouse_move(hover, None, Modifiers::none());
    shell.vcx.run_until_parked();
    shell.click(settings);
    assert_eq!(
        shell.read(|s| (s.settings_open, s.settings_page.clone())),
        (true, SettingsPage::Project(pid))
    );
}
