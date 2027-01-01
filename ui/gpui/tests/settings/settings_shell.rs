//! Settings as one location: one rail, a breadcrumb, a way back that never moves, and the keyboard.

use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect};
use akort_gpui::RootView;
use akort_gpui::session::{
    DesktopSession, ManagementView, PanelTab, SettingsAnchor, SettingsPage, bootstrap_store,
};
use akort_gpui::text_input::is_any_text_input_focused;
use akort_gpui::views::overlays::{PaletteAction, activate_palette_action};
use akort_gpui::views::project_settings::{draft_for_session, mutate_draft};
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{
    AppContext as _, Bounds, Context, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext,
    px, size,
};

/// The rows of the Settings rail that every workspace has.
const PAGES: [(&str, SettingsPage); 6] = [
    ("settings-nav-accounts", SettingsPage::Accounts),
    ("settings-nav-models", SettingsPage::Models),
    ("settings-nav-app", SettingsPage::App),
    ("settings-nav-keyboard", SettingsPage::Keyboard),
    ("settings-nav-tools", SettingsPage::Tools),
    ("settings-nav-machines", SettingsPage::Machines),
];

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

    fn act<T>(
        &mut self,
        f: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) -> T,
    ) -> T {
        let out = self.session.update(&mut self.vcx, f);
        self.vcx.run_until_parked();
        out
    }

    fn has(&mut self, id: &'static str) -> bool {
        self.vcx.debug_bounds(id).is_some()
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

    fn page(&self) -> Option<SettingsPage> {
        self.read(|s| s.settings_open.then(|| s.settings_page.clone()))
    }

    fn query(&self) -> String {
        self.read(|s| s.settings_query.clone())
    }

    fn typing(&mut self) -> bool {
        self.vcx
            .update(|window, cx| is_any_text_input_focused(window, cx))
    }

    /// The parts of the app's own sidebar that Settings replaces.
    fn assert_only_the_settings_rail(&mut self, at: &str) {
        for old in [
            "rail-home",
            "rail-search",
            "rail-new-mission",
            "folded-home",
            "folded-search",
            "folded-new",
            leak(format!("rail-project-{PROJECT_ATLAS}")),
        ] {
            assert!(!self.has(old), "{at}: {old}");
        }
        assert!(self.has("settings-rail"), "{at}");
        assert!(self.has("settings-return"), "{at}");
        assert!(self.has("settings-search"), "{at}");
    }
}

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}

fn codex() -> SettingsPage {
    SettingsPage::Provider("codex".to_owned())
}

fn project(id: &str) -> SettingsPage {
    SettingsPage::Project(id.to_owned())
}

#[gpui::test]
fn one_rail_holds_every_page_and_the_content_starts_right_of_it(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let listed = leak(format!("rail-project-{PROJECT_ATLAS}"));
    for old in ["rail-home", "rail-search", "rail-new-mission", listed] {
        assert!(shell.has(old), "{old}");
    }
    shell.press("ctrl-,");
    let atlas = leak(format!("settings-nav-project-{PROJECT_ATLAS}"));
    let beacon = leak(format!("settings-nav-project-{PROJECT_BEACON}"));
    let rows: Vec<_> = PAGES
        .into_iter()
        .chain([
            (atlas, project(PROJECT_ATLAS)),
            (beacon, project(PROJECT_BEACON)),
        ])
        .collect();
    let mut last = px(0.0);
    for (row, _) in &rows {
        let bounds = shell.bounds(row);
        assert!(bounds.top() >= last, "{row} keeps its place in the list");
        last = bounds.bottom();
    }
    for (row, page) in rows {
        shell.click(row);
        assert_eq!(shell.page(), Some(page), "{row}");
        shell.assert_only_the_settings_rail(row);
        let rail = shell.bounds("settings-rail");
        let content = shell.bounds("settings-scroll");
        assert_eq!(rail.left(), px(0.0));
        assert_eq!(
            (content.left(), content.right()),
            (rail.right(), px(1440.0)),
            "{row}: nothing stands between the rail and the page"
        );
        let highlight = shell.bounds(row);
        assert_eq!(
            (highlight.left(), highlight.right()),
            (px(8.0), rail.right() - px(9.0)),
            "{row} spans the rail"
        );
        assert!(shell.has("rail-needs-you") && shell.has("rail-brand"));
    }
    shell.click("settings-return");
    assert!(shell.has("rail-new-mission") && !shell.has("settings-rail"));
}

#[gpui::test]
fn the_folded_rail_keeps_every_page_and_opens_for_a_search(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.press("ctrl-b");
    for old in ["folded-home", "folded-search", "folded-new"] {
        assert!(shell.has(old), "{old}");
    }
    shell.press("ctrl-,");
    shell.assert_only_the_settings_rail("folded");
    assert_eq!(shell.bounds("settings-rail").size.width, px(60.0));
    for (row, page) in PAGES {
        shell.click(row);
        assert_eq!(shell.page(), Some(page), "{row}");
    }
    shell.click(leak(format!("settings-nav-project-{PROJECT_BEACON}")));
    assert_eq!(shell.page(), Some(project(PROJECT_BEACON)));

    shell.press("/");
    assert!(!shell.read(|s| s.sidebar_collapsed) && shell.typing());
    shell.press("escape");
    assert_eq!(shell.page(), None);
}

#[gpui::test]
fn the_breadcrumb_names_the_page_and_its_parents_open(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.act(|s, cx| s.open_settings(codex(), cx));
    for crumb in ["settings-crumb-0", "settings-crumb-1", "settings-crumb-2"] {
        assert!(shell.has(crumb), "{crumb}");
    }
    assert!(shell.has("settings-scope"));
    shell.click("settings-crumb-2");
    assert_eq!(shell.page(), Some(codex()), "the page itself is no link");
    shell.click("settings-crumb-1");
    assert_eq!(shell.page(), Some(SettingsPage::Accounts));
    assert!(!shell.has("settings-crumb-2"));

    shell.act(|s, cx| s.open_settings(project(PROJECT_ATLAS), cx));
    shell.click("settings-crumb-1");
    assert_eq!(
        shell.page(),
        Some(project(PROJECT_ATLAS)),
        "Projects is a group, not a page"
    );
    shell.click("settings-crumb-0");
    assert_eq!(shell.page(), Some(SettingsPage::Accounts));
}

#[gpui::test]
fn leaving_returns_to_where_settings_was_opened(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let title = shell.read(|s| s.active_mission().expect("a thread").title.clone());
    let origins = [
        (None, title.as_str()),
        (Some(ManagementView::Home), "Command Center"),
        (Some(ManagementView::Docs), "Docs"),
        (Some(ManagementView::Schedules), "Schedules"),
        (Some(ManagementView::Usage), "Usage"),
    ];
    for (origin, name) in origins {
        for exit in ["settings-return", "escape"] {
            shell.act(|s, cx| {
                s.composer_draft = "half a thought".to_owned();
                s.open_management(origin, cx);
            });
            shell.press("ctrl-,");
            assert_eq!(shell.read(DesktopSession::settings_return_name), name);
            // Links and rows inside Settings never move the way back.
            shell.act(|s, cx| s.open_settings(SettingsPage::Machines, cx));
            shell.act(|s, cx| {
                s.open_settings_at(codex(), SettingsAnchor::SignInOrder, cx);
            });
            shell.click("settings-nav-keyboard");
            shell.press("ctrl-,");
            assert_eq!(shell.read(DesktopSession::settings_return_name), name);
            if exit == "escape" {
                shell.press(exit);
            } else {
                shell.click(exit);
            }
            assert_eq!(shell.page(), None, "{name} {exit}");
            shell.read(|s| {
                assert_eq!(s.active_management, origin, "{name} {exit}");
                assert_eq!(s.active_tab, PanelTab::Tree);
                assert_eq!(s.composer_draft, "half a thought");
            });
        }
    }
}

#[gpui::test]
fn settings_opens_on_accounts_first_and_then_on_the_last_page(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.press("ctrl-,");
    assert_eq!(shell.page(), Some(SettingsPage::Accounts));
    shell.click("settings-nav-tools");
    shell.press("escape");
    assert_eq!(shell.page(), None);
    shell.click("rail-settings");
    assert_eq!(shell.page(), Some(SettingsPage::Tools));

    // Another page of the app closes Settings, and it still reopens where it was.
    shell.act(|s, cx| s.open_management(Some(ManagementView::Docs), cx));
    assert_eq!(shell.page(), None);
    shell.press("ctrl-,");
    assert_eq!(shell.page(), Some(SettingsPage::Tools));
    assert_eq!(shell.read(DesktopSession::settings_return_name), "Docs");
}

#[gpui::test]
fn the_status_strip_opens_machines_updates_and_usage(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.click("status-env");
    assert_eq!(shell.page(), Some(SettingsPage::Machines));
    shell.click("status-usage");
    assert_eq!(shell.page(), None);
    assert_eq!(
        shell.read(|s| s.active_management),
        Some(ManagementView::Usage)
    );
    assert!(shell.has("rail-new-mission") && shell.has("usage-scroll"));
}

#[gpui::test]
fn the_palette_opens_settings_an_account_and_a_project(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    let account = shell.read(|s| {
        let mut accounts = s.snapshot.accounts.iter();
        let found = accounts.find(|(_, account)| account.harness_key == "codex");
        found.expect("a Codex account").0.clone()
    });
    shell.act(|s, cx| {
        s.toggle_command_palette(cx);
        activate_palette_action(s, PaletteAction::OpenAccount(account.clone()), cx);
    });
    assert_eq!(shell.page(), Some(codex()));
    assert_eq!(
        shell.read(|s| s.settings_anchor.clone()),
        Some(SettingsAnchor::Account(account))
    );
    assert!(shell.has("settings-anchor") && !shell.read(|s| s.command_palette_open));

    shell.act(|s, cx| {
        let settings = PaletteAction::OpenProjectSettings(PROJECT_BEACON.to_owned());
        activate_palette_action(s, settings, cx);
    });
    assert_eq!(shell.page(), Some(project(PROJECT_BEACON)));
    shell.press("escape");
    shell.act(|s, cx| activate_palette_action(s, PaletteAction::OpenSettings, cx));
    assert_eq!(shell.page(), Some(project(PROJECT_BEACON)), "the last page");
}

#[gpui::test]
fn a_deep_link_scrolls_to_its_section_once(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.resize(1440.0, 500.0);
    let link = |s: &mut DesktopSession, cx: &mut Context<DesktopSession>| {
        s.open_settings_at(SettingsPage::App, SettingsAnchor::Section("updates"), cx);
    };
    shell.act(link);
    let view = shell.bounds("settings-scroll");
    let target = shell.bounds("settings-anchor");
    assert!(
        target.top() >= view.top() && target.top() < view.center().y,
        "{target:?} in {view:?}"
    );
    shell.act(|s, cx| s.open_settings(SettingsPage::App, cx));
    assert!(
        !shell.has("settings-anchor"),
        "an ordinary visit has no mark"
    );
}

#[gpui::test]
fn slash_focuses_search_unless_something_else_is_typed_in(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.press("/");
    assert!(!shell.typing(), "outside Settings a slash is no shortcut");

    shell.press("ctrl-,");
    assert!(!shell.typing());
    shell.press("/");
    assert!(shell.typing());
    assert_eq!(shell.query(), "", "the shortcut is not typed");
    shell.vcx.simulate_input("mod/els");
    assert_eq!(shell.query(), "mod/els");
    assert!(shell.has("settings-results"));
    assert_eq!(shell.page(), Some(SettingsPage::Accounts));

    shell.click("settings-search-clear");
    assert_eq!(shell.query(), "");
    assert!(!shell.has("settings-results"));

    assert!(shell.typing(), "clearing stays in the field");
    shell.vcx.simulate_input("models");
    shell.press("enter");
    assert_eq!(shell.page(), Some(SettingsPage::Models));
    assert_eq!(shell.query(), "");
    assert!(!shell.typing(), "a result hands the keyboard to its page");
}

#[gpui::test]
fn escape_closes_the_overlay_then_the_search_then_leaves(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.act(|s, cx| s.open_settings(codex(), cx));
    shell.press("/");
    shell.vcx.simulate_input("quota");
    shell.act(|s, cx| s.toggle_account_popover(cx));
    assert!(shell.read(|s| s.account_popover_open));

    shell.press("escape");
    assert!(!shell.read(|s| s.account_popover_open));
    assert_eq!(shell.query(), "quota", "it was covered by the popover");
    shell.press("escape");
    assert_eq!(shell.query(), "");
    assert_eq!(shell.page(), Some(codex()), "Settings is still open");

    shell.act(|s, cx| {
        s.settings_menu = Some("menu".into());
        cx.notify();
    });
    shell.press("escape");
    assert!(shell.read(|s| s.settings_menu.is_none()));
    assert_eq!(shell.page(), Some(codex()));

    shell.press("escape");
    assert_eq!(shell.page(), None, "a detail page is left in one step");
    assert!(!shell.read(DesktopSession::full_page_open));
}

#[gpui::test]
fn portrait_keeps_the_way_back_and_uses_the_drawer(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.resize(1080.0, 1920.0);
    shell.act(|s, cx| s.open_settings(codex(), cx));
    assert!(!shell.has("settings-rail"));
    for id in [
        "chrome-settings-return",
        "settings-crumb-1",
        "settings-scope",
    ] {
        let bounds = shell.bounds(id);
        assert!(bounds.right() <= px(1080.0), "{id}: {bounds:?}");
    }
    let content = shell.bounds("settings-scroll");
    assert_eq!((content.left(), content.right()), (px(0.0), px(1080.0)));

    shell.press("ctrl-b");
    shell.assert_only_the_settings_rail("drawer");
    shell.click("settings-nav-models");
    assert_eq!(shell.page(), Some(SettingsPage::Models));
    assert!(!shell.has("settings-rail"), "a choice closes the drawer");

    shell.press("/");
    assert!(shell.has("settings-rail") && shell.typing());
    shell.press("escape");
    assert!(!shell.read(|s| s.drawer_open));
    assert_eq!(shell.page(), Some(SettingsPage::Models));
    shell.press("/");
    shell.vcx.simulate_input("app");
    shell.vcx.run_until_parked();
    assert_eq!(shell.query(), "app");
    assert!(shell.has("settings-search") && shell.has("settings-results"));
    assert!(
        !shell.has("settings-rail"),
        "the results have the whole width"
    );
    shell.press("escape");
    assert_eq!(shell.query(), "");
    assert_eq!(shell.page(), Some(SettingsPage::Models));
    shell.click("chrome-settings-return");
    assert_eq!(shell.page(), None);
}

#[gpui::test]
fn a_project_draft_survives_navigation_and_marks_its_row(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.resize(1920.0, 1800.0);
    let sid = shell.session.entity_id();
    shell.act(|s, cx| s.open_project_settings(PROJECT_ATLAS.to_owned(), cx));
    assert!(shell.has("project-settings-page"));
    assert!(!shell.has("settings-nav-unsaved") && !shell.has("project-settings-save"));
    shell.act(|_, cx| {
        mutate_draft(sid, cx, |draft| draft.archived = true);
        cx.notify();
    });
    assert!(shell.has("settings-nav-unsaved") && shell.has("project-settings-save"));

    shell.click(leak(format!("settings-nav-project-{PROJECT_BEACON}")));
    let beacon = shell.act(|_, cx| draft_for_session(sid, cx));
    assert_eq!(beacon.project_id, PROJECT_BEACON);
    assert!(!beacon.is_unsaved());
    shell.press("escape");
    shell.act(|s, cx| s.open_settings(SettingsPage::Keyboard, cx));
    assert!(shell.has("settings-nav-unsaved"), "the mark stays");

    shell.click(leak(format!("settings-nav-project-{PROJECT_ATLAS}")));
    assert!(shell.act(|_, cx| draft_for_session(sid, cx)).archived);
    shell.click("project-settings-discard");
    assert!(!shell.has("settings-nav-unsaved"));
    assert!(!shell.act(|_, cx| draft_for_session(sid, cx)).archived);
}

#[gpui::test]
fn an_archived_project_is_listed_only_while_its_page_is_open(cx: &mut TestAppContext) {
    let mut shell = Shell::open(cx);
    shell.act(|s, cx| {
        let snapshot = Arc::make_mut(&mut s.snapshot);
        let beacon = Arc::make_mut(&mut snapshot.projects)
            .get_mut(PROJECT_BEACON)
            .expect("Beacon");
        beacon.settings.get_or_insert_default().archived = true;
        s.open_settings(SettingsPage::App, cx);
    });
    let row = leak(format!("settings-nav-project-{PROJECT_BEACON}"));
    assert!(shell.has(leak(format!("settings-nav-project-{PROJECT_ATLAS}"))));
    assert!(!shell.has(row));
    shell.act(|s, cx| s.open_settings(project(PROJECT_BEACON), cx));
    assert!(shell.has(row));
    shell.click("settings-nav-app");
    assert!(!shell.has(row));
}
