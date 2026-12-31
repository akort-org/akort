use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, StoreSnapshot, connect,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::shortcuts::register_keybindings;
use akort_ui_session::project_index::ThreadStatus;
use gpui::{
    AppContext as _, Bounds, Entity, Modifiers, MouseButton, Pixels, TestAppContext,
    VisualTestContext, px, size,
};

struct Shell {
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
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
            let mut s = DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            );
            s.projects_loaded = true;
            s
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let shell = Self {
            rt,
            store,
            session,
            vcx: vcx.clone(),
        };
        shell.vcx.simulate_resize(size(px(1440.0), px(900.0)));
        shell.vcx.run_until_parked();
        shell
    }

    fn find(&mut self, id: &str) -> Option<Bounds<Pixels>> {
        self.vcx.debug_bounds(id.to_owned().leak())
    }

    fn bounds(&mut self, id: &str) -> Bounds<Pixels> {
        self.find(id)
            .unwrap_or_else(|| panic!("missing debug bounds for {id}"))
    }

    fn click(&mut self, id: &str) {
        let center = self.bounds(id).center();
        self.vcx.simulate_click(center, Modifiers::none());
        self.vcx.run_until_parked();
    }

    fn right_click(&mut self, id: &str) {
        let center = self.bounds(id).center();
        self.vcx
            .simulate_mouse_down(center, MouseButton::Right, Modifiers::none());
        self.vcx.run_until_parked();
    }

    fn press(&mut self, keys: &str) {
        self.vcx.simulate_keystrokes(keys);
        self.vcx.run_until_parked();
    }

    fn read<T>(&self, f: impl FnOnce(&DesktopSession) -> T) -> T {
        self.session.read_with(&self.vcx, |s, _| f(s))
    }

    fn wait_for(&mut self, pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static) {
        let store = self.store.clone();
        let snapshot = self.rt.block_on(async move {
            tokio::time::timeout(Duration::from_secs(5), store.wait_for(pred))
                .await
                .expect("timed out waiting for store snapshot")
                .expect("store stream alive")
        });
        self.session
            .update(&mut self.vcx, |s, cx| s.publish_for_test(snapshot, cx));
        self.vcx.run_until_parked();
    }

    fn stop_mission_agents(&mut self, mission_id: &str) {
        let id = mission_id.to_owned();
        let store = self.store.clone();
        self.rt.block_on(async move {
            store.stop_all(&id).await.expect("stop_all succeeds");
        });
        let target = mission_id.to_owned();
        self.wait_for(move |snap| {
            snap.missions
                .get(&target)
                .is_some_and(|m| !ThreadStatus::of(m).has_open_agents())
        });
    }
}

#[gpui::test]
fn rename_archive_and_restore_thread_by_mouse(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let (mission_id, project_id) = shell.read(|s| {
        let m = s.active_mission().expect("active mission");
        (s.active_mission_id.clone(), m.project_id.clone())
    });
    let row_id = format!("rail-mission-{mission_id}");

    // Open menu via hover ellipsis button, start rename, cancel with Escape.
    let row_center = shell.bounds(&row_id).center();
    shell
        .vcx
        .simulate_mouse_move(row_center, None, Modifiers::none());
    shell.vcx.run_until_parked();
    shell.click(&format!("rail-mission-menu-{mission_id}"));
    assert!(shell.vcx.debug_bounds("rail-thread-menu").is_some());
    shell.click("rail-thread-menu-rename");
    assert!(
        shell
            .find(&format!("rail-mission-rename-input-{mission_id}"))
            .is_some()
    );
    let original_title = shell.read(|s| s.snapshot.missions[&mission_id].title.clone());
    shell.vcx.simulate_input(" ignored");
    shell.press("escape");
    assert_eq!(
        shell.read(|s| s.snapshot.missions[&mission_id].title.clone()),
        original_title
    );

    // Open menu via right click, rename and save with Enter.
    shell.right_click(&row_id);
    shell.click("rail-thread-menu-rename");
    shell.vcx.simulate_input(" Renamed");
    shell.press("enter");
    let expected_title = format!("{original_title} Renamed");
    let target_id = mission_id.clone();
    let expected = expected_title.clone();
    shell.wait_for(move |snap| {
        snap.missions
            .get(&target_id)
            .is_some_and(|m| m.title == expected)
    });

    // While agents are open, Archive stays disabled and does not archive the thread.
    if shell.read(|s| ThreadStatus::of(&s.snapshot.missions[&mission_id]).has_open_agents()) {
        shell.right_click(&row_id);
        shell.click("rail-thread-menu-archive");
        assert!(!shell.read(|s| s.snapshot.missions[&mission_id].archived));
        shell.press("escape");
    }

    // Stop open agents, then archive the active thread by mouse; active moves away.
    shell.stop_mission_agents(&mission_id);
    shell.right_click(&row_id);
    shell.click("rail-thread-menu-archive");
    let target_id = mission_id.clone();
    shell.wait_for(move |snap| snap.missions.get(&target_id).is_some_and(|m| m.archived));
    assert_ne!(shell.read(|s| s.active_mission_id.clone()), mission_id);

    // Expand project's "Archived (n)" row and restore by mouse.
    let toggle_id = format!("rail-archived-threads-{project_id}");
    shell.click(&toggle_id);
    assert!(shell.find(&row_id).is_some());
    shell.right_click(&row_id);
    shell.click("rail-thread-menu-restore");
    let target_id = mission_id.clone();
    shell.wait_for(move |snap| snap.missions.get(&target_id).is_some_and(|m| !m.archived));
}

#[gpui::test]
fn rename_archive_and_restore_thread_by_keyboard(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let (mission_id, project_id) = shell.read(|s| {
        let m = s.active_mission().expect("active mission");
        (s.active_mission_id.clone(), m.project_id.clone())
    });
    let row_id = format!("rail-mission-{mission_id}");

    // Focus the mission row and rename in place with F2 + Enter.
    shell.click(&row_id);
    let original_title = shell.read(|s| s.snapshot.missions[&mission_id].title.clone());
    shell.press("f2");
    shell.vcx.simulate_input(" Key");
    shell.press("enter");
    let expected_title = format!("{original_title} Key");
    let target_id = mission_id.clone();
    let expected = expected_title.clone();
    shell.wait_for(move |snap| {
        snap.missions
            .get(&target_id)
            .is_some_and(|m| m.title == expected)
    });

    // Stop open agents, open menu with keyboard ('m'), move down to Archive, press Enter.
    shell.stop_mission_agents(&mission_id);
    shell.click(&row_id);
    shell.press("m");
    assert!(shell.vcx.debug_bounds("rail-thread-menu").is_some());
    shell.press("down");
    shell.press("enter");
    let target_id = mission_id.clone();
    shell.wait_for(move |snap| snap.missions.get(&target_id).is_some_and(|m| m.archived));

    // Open project's "Archived (n)" row, focus archived row, open menu with keyboard, Restore.
    let toggle_id = format!("rail-archived-threads-{project_id}");
    shell.click(&toggle_id);
    shell.click(&row_id);
    shell.press("m");
    assert!(shell.vcx.debug_bounds("rail-thread-menu").is_some());
    shell.press("down");
    shell.press("enter");
    let target_id = mission_id.clone();
    shell.wait_for(move |snap| snap.missions.get(&target_id).is_some_and(|m| !m.archived));
}
