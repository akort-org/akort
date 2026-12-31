//! The project page of Settings, driven the way its owner uses it: typing and clicking.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect, v1};
use akort_gpui::RootView;
use akort_gpui::project_palette::ProjectColor;
use akort_gpui::session::{DesktopSession, SettingsAnchor, SettingsPage, bootstrap_store};
use akort_gpui::views::project_settings::{
    ProjectIconMode, ProjectSettingsDraft, draft_for_session, name_problem,
};
use akort_gpui::views::shortcuts::register_keybindings;
use akort_gpui::views::sidebar::grouped_projects;
use gpui::{
    AppContext as _, Bounds, Context, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext,
    px, size,
};

const NAME: &str = "project-settings-name-input";
const NAME_ERROR: &str = "project-settings-name-error";
const SAVE: &str = "project-settings-save";
const ARCHIVE: &str = "project-settings-archive-toggle";
const FOLDER_PATH: &str = "project-settings-folder-path-input";
const FOLDER_ADD: &str = "project-settings-folder-add";
const FOLDER_ERROR: &str = "project-settings-folder-error";
const MEMORY_MAX: &str = "project-settings-memory-max-input";
const MEMORY_HIGH: &str = "project-settings-memory-high-input";
const MEMORY_MAX_ERROR: &str = "project-settings-memory-max-error";
const MEMORY_HIGH_ERROR: &str = "project-settings-memory-high-error";
const MEMORY_UNAVAILABLE: &str = "project-settings-memory-unavailable";

struct Page {
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

impl Page {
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
            let storage = Arc::new(MemoryDeviceStorage::new());
            let store = AkortStore::with_storage(connected.client.clone(), scope, storage);
            let mission_id = bootstrap_store(&store).await.expect("bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let vcx = vcx.clone();
        let mut page = Self {
            rt,
            store,
            session,
            vcx,
        };
        page.resize(1512.0, 1800.0);
        page.pump_until("the project list", |page| {
            page.session
                .read_with(&page.vcx, |s, _| s.snapshot.projects_hydrated)
        });
        page.show(PROJECT_ATLAS);
        page
    }

    fn resize(&mut self, w: f32, h: f32) {
        self.vcx.simulate_resize(size(px(w), px(h)));
        self.vcx.run_until_parked();
    }

    fn act(&mut self, f: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>)) {
        self.session.update(&mut self.vcx, f);
        self.vcx.run_until_parked();
    }

    fn show(&mut self, project_id: &str) {
        self.act(|s, cx| s.open_project_settings(project_id.to_owned(), cx));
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

    /// Replaces what the field holds.
    fn fill(&mut self, id: &'static str, text: &str) {
        self.click(id);
        self.vcx.simulate_keystrokes("ctrl-a backspace");
        self.vcx.simulate_input(text);
        self.vcx.run_until_parked();
    }

    fn draft(&mut self) -> ProjectSettingsDraft {
        let id = self.session.entity_id();
        self.session
            .update(&mut self.vcx, |_, cx| draft_for_session(id, cx))
    }

    fn stored(&self, project_id: &str) -> v1::Project {
        self.store.snapshot().projects[project_id].clone()
    }

    fn settings(&self) -> v1::ProjectSettings {
        self.stored(PROJECT_ATLAS).settings.unwrap_or_default()
    }

    fn revision(&self) -> u64 {
        self.stored(PROJECT_ATLAS).r#ref.map_or(0, |r| r.revision)
    }

    fn pump_until(&mut self, what: &str, done: impl Fn(&mut Self) -> bool) {
        for _ in 0..300 {
            self.vcx.run_until_parked();
            if done(self) {
                return;
            }
            self.rt
                .block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
        }
        panic!("timed out waiting for {what}");
    }

    fn save(&mut self) {
        self.click(SAVE);
        self.pump_until("the save", |page| !page.draft().saving);
        self.vcx.run_until_parked();
    }

    fn save_ok(&mut self) {
        self.save();
        let draft = self.draft();
        assert_eq!(draft.error, None);
        assert!(!draft.is_unsaved());
        assert!(!self.has(SAVE), "nothing is left to save");
    }

    /// A change by another client, which moves the revision.
    fn change_elsewhere(&mut self) {
        let revision = self.revision();
        self.rt.block_on(async {
            self.store
                .update_project(
                    PROJECT_ATLAS,
                    None,
                    None,
                    false,
                    None,
                    Some("public/favicon.svg".to_owned()),
                    false,
                    vec![],
                    Some(revision),
                )
                .await
                .expect("the other change");
        });
        self.pump_until("the newer revision", |page| page.revision() > revision);
        let snapshot = self.store.snapshot();
        self.act(|s, cx| {
            s.snapshot = snapshot;
            cx.notify();
        });
    }
}

fn leak(id: String) -> &'static str {
    Box::leak(id.into_boxed_str())
}

#[gpui::test]
fn a_rename_is_saved_trimmed_and_shown_everywhere(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let crumb = page.bounds("settings-crumb-2").size.width;
    page.fill(NAME, "  Atlas Mobile Platform  ");
    assert_eq!(page.stored(PROJECT_ATLAS).name, "Atlas");
    page.save_ok();

    assert_eq!(page.stored(PROJECT_ATLAS).name, "Atlas Mobile Platform");
    assert_eq!(page.draft().name, "Atlas Mobile Platform");
    assert!(page.bounds("settings-crumb-2").size.width > crumb);
    page.session.read_with(&page.vcx, |s, _| {
        // Both rails list this grouping; the headers read the project itself.
        let rail = grouped_projects(s, false).active;
        let atlas = rail.iter().find(|group| group.id == PROJECT_ATLAS);
        assert_eq!(atlas.expect("listed").name, "Atlas Mobile Platform");
        let project = s.project_by_id(PROJECT_ATLAS).expect("known");
        assert_eq!(project.name, "Atlas Mobile Platform");
    });
}

#[gpui::test]
fn a_name_the_host_refuses_is_said_inline_and_not_sent(cx: &mut TestAppContext) {
    assert_eq!(name_problem(&"x".repeat(256)), None);
    assert_eq!(name_problem(&format!("  {}  ", "x".repeat(256))), None);
    assert!(name_problem(&"ü".repeat(129)).is_some(), "bytes count");
    assert!(name_problem("a\u{7}b").is_some());

    let mut page = Page::open(cx);
    let revision = page.revision();
    assert!(!page.has(NAME_ERROR));
    for wrong in ["", "   ", &"x".repeat(257)] {
        page.fill(NAME, wrong);
        assert!(page.has(NAME_ERROR), "{wrong:?}");
        page.click(SAVE);
        let draft = page.draft();
        assert!(!draft.saving && draft.error.is_none(), "{wrong:?}");
        assert!(page.has(SAVE), "the edit is kept");
        assert_eq!(page.revision(), revision);
    }
    page.fill(NAME, "Atlas");
    assert!(!page.has(NAME_ERROR) && !page.has(SAVE));
}

#[gpui::test]
fn a_rename_and_an_icon_change_are_one_save(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let revision = page.revision();
    page.fill(NAME, "Harbor");
    page.click("project-settings-mode-lucide");
    page.click("project-settings-lucide-orbit");
    page.click("project-settings-color-violet");
    page.save_ok();

    assert_eq!(page.revision(), revision + 1);
    assert_eq!(page.stored(PROJECT_ATLAS).name, "Harbor");
    assert_eq!(
        page.settings().icon.and_then(|icon| icon.kind),
        Some(v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
            name: "orbit".to_owned(),
            color: "violet".to_owned(),
        }))
    );
}

#[gpui::test]
fn a_stale_rename_is_refused_and_kept(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.fill(NAME, "Harbor");
    page.change_elsewhere();
    assert!(page.has("project-settings-stale-notice"));

    page.save();
    let draft = page.draft();
    assert!(draft.error.is_some());
    assert_eq!(draft.name, "Harbor");
    assert_eq!(page.stored(PROJECT_ATLAS).name, "Atlas");

    page.click("project-settings-discard");
    let draft = page.draft();
    assert_eq!(draft.name, "Atlas");
    assert_eq!(draft.favicon_path, "public/favicon.svg");
    assert!(!draft.is_unsaved() && !page.has("project-settings-stale-notice"));
}

#[gpui::test]
fn each_icon_mode_shows_its_own_row_and_saves(cx: &mut TestAppContext) {
    use v1::project_icon::Kind;
    let mut page = Page::open(cx);
    let kind = |page: &Page| page.settings().icon.and_then(|icon| icon.kind);

    page.click("project-settings-mode-monogram");
    page.fill("project-settings-monogram-input", "abcd");
    for color in ProjectColor::ALL {
        assert!(page.has(leak(format!("project-settings-color-{}", color.key()))));
    }
    page.click("project-settings-color-rose");
    page.save_ok();
    let Some(Kind::Monogram(letters)) = kind(&page) else {
        panic!("letters");
    };
    assert_eq!(
        (letters.text.as_str(), letters.color.as_str()),
        ("abc", "rose")
    );

    page.click("project-settings-mode-emoji");
    assert!(!page.has("project-settings-monogram-input"));
    page.click("project-settings-emoji-preset-2");
    page.save_ok();
    assert!(matches!(kind(&page), Some(Kind::Emoji(e)) if e.emoji == "🔥" && e.color == "rose"));
    page.fill("project-settings-emoji-input", "🦊");
    page.save_ok();
    assert!(matches!(kind(&page), Some(Kind::Emoji(e)) if e.emoji == "🦊"));

    page.click("project-settings-mode-auto");
    assert!(
        !page.has("project-settings-color-rose"),
        "a favicon has no color"
    );
    page.fill("project-settings-favicon-path", "../secret.svg");
    page.click(SAVE);
    let error = page.draft().error.expect("a path outside the project");
    assert!(error.starts_with("The favicon path"), "{error}");
    page.fill("project-settings-favicon-path", "brand/logo.svg");
    page.save_ok();
    assert_eq!(kind(&page), None);
    assert_eq!(page.settings().favicon_path, "brand/logo.svg");
    assert_eq!(page.draft().mode, ProjectIconMode::AutoFavicon);
}

#[gpui::test]
fn folders_are_checked_added_and_removed(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let dir = std::env::temp_dir().join(format!("akort-sp-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp folder");
    let path = dir.to_str().expect("utf8").to_owned();
    let before = page.draft().tracked_folders.len();

    page.click(FOLDER_ADD);
    assert!(page.has(FOLDER_ERROR), "a path is required");
    page.fill(FOLDER_PATH, "relative/path");
    assert!(!page.has(FOLDER_ERROR), "typing clears it");
    page.click(FOLDER_ADD);
    assert!(page.has(FOLDER_ERROR));

    page.fill("project-settings-folder-name-input", "Infra");
    page.fill(FOLDER_PATH, &path);
    page.click(SAVE);
    assert!(
        page.has(FOLDER_ERROR),
        "a typed folder is not silently left out"
    );
    page.click(FOLDER_ADD);
    let draft = page.draft();
    assert_eq!(draft.tracked_folders.len(), before + 1);
    assert_eq!(draft.tracked_folders[before].name, "Infra");
    assert!(draft.new_folder_name.is_empty() && draft.new_folder_path.is_empty());

    page.fill(FOLDER_PATH, &format!("{path}/"));
    page.click(FOLDER_ADD);
    assert_eq!(
        page.draft().folder_error.as_deref(),
        Some("This folder is already in the list.")
    );
    page.fill(FOLDER_PATH, "");
    page.save_ok();
    assert_eq!(page.settings().tracked_folders.len(), before + 1);

    page.click(leak(format!("project-settings-folder-remove-{before}")));
    page.save_ok();
    assert_eq!(page.settings().tracked_folders.len(), before);
    std::fs::remove_dir_all(dir).expect("cleans up");
}

#[gpui::test]
fn the_129th_folder_is_refused(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let id = page.session.entity_id();
    page.act(|_, cx| {
        akort_gpui::views::project_settings::mutate_draft(id, cx, |d| {
            d.tracked_folders = (0..128)
                .map(|n| v1::TrackedFolder {
                    path: format!("/work/repo-{n}"),
                    name: format!("repo-{n}"),
                })
                .collect();
            d.new_folder_path = "/work/one-more".to_owned();
        });
        cx.notify();
    });
    page.resize(1512.0, 8000.0);
    page.click(FOLDER_ADD);
    let draft = page.draft();
    assert_eq!(draft.tracked_folders.len(), 128);
    assert_eq!(
        draft.folder_error.as_deref(),
        Some("A project can have up to 128 folders.")
    );
}

#[gpui::test]
fn archiving_waits_for_the_save_and_can_be_undone(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.click(ARCHIVE);
    assert!(page.draft().archived && !page.settings().archived);
    page.click(ARCHIVE);
    assert!(!page.draft().is_unsaved(), "undo leaves nothing to save");

    page.click(ARCHIVE);
    page.save_ok();
    assert!(page.settings().archived && page.has("project-settings-page"));
    page.click(ARCHIVE);
    page.save_ok();
    assert!(!page.settings().archived);
}

#[gpui::test]
fn each_project_keeps_its_own_draft_across_pages(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.fill(NAME, "Harbor");
    assert!(page.has("settings-nav-unsaved"));

    page.show(PROJECT_BEACON);
    assert_eq!(page.draft().name, "Beacon");
    page.fill(NAME, "Lighthouse");
    page.act(|s, cx| s.open_settings(SettingsPage::Accounts, cx));
    assert!(page.has("settings-nav-unsaved"));
    page.act(|s, cx| s.close_settings(cx));

    page.show(PROJECT_ATLAS);
    assert_eq!(page.draft().name, "Harbor");
    page.click(NAME);
    page.vcx.simulate_input("!");
    page.vcx.run_until_parked();
    assert!(
        page.draft().name.contains("Harbor"),
        "the field was refilled"
    );
    page.show(PROJECT_BEACON);
    assert_eq!(page.draft().name, "Lighthouse");
}

#[gpui::test]
fn shared_settings_open_their_own_pages(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    for (link, target) in [
        ("project-settings-open-accounts", SettingsPage::Accounts),
        ("project-settings-open-models", SettingsPage::Models),
    ] {
        page.show(PROJECT_ATLAS);
        page.click(link);
        page.session
            .read_with(&page.vcx, |s, _| assert_eq!(s.settings_page, target));
    }
}

#[gpui::test]
fn deep_links_mark_their_section(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    for (section, inside) in [
        ("icon", "project-settings-mode-auto"),
        ("folders", FOLDER_ADD),
        ("memory", MEMORY_MAX),
        ("archive", ARCHIVE),
    ] {
        page.act(|s, cx| {
            s.open_settings_at(
                SettingsPage::Project(PROJECT_ATLAS.to_owned()),
                SettingsAnchor::Section(section),
                cx,
            );
        });
        let control = page.bounds(inside).center();
        assert!(
            page.bounds("settings-anchor").contains(&control),
            "{section}"
        );
    }
}

#[gpui::test]
fn a_project_that_is_gone_has_no_form(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.show("proj-deleted");
    assert!(page.has("project-settings-missing"));
    assert!(!page.has("project-settings-page") && !page.has(NAME));
}

#[gpui::test]
fn nothing_is_clipped_in_a_narrow_window(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.click("project-settings-mode-monogram");
    page.resize(620.0, 2200.0);
    let frame = page.bounds("project-settings-page");
    assert!(frame.right() <= px(620.0));
    for id in [
        NAME,
        "project-settings-mode-monogram",
        "project-settings-monogram-input",
        "project-settings-color-gray",
        "project-settings-color-rose",
        FOLDER_PATH,
        FOLDER_ADD,
        MEMORY_MAX,
        MEMORY_HIGH,
        "project-settings-open-accounts",
        "project-settings-open-models",
        ARCHIVE,
        "project-settings-discard",
        SAVE,
    ] {
        let bounds = page.bounds(id);
        assert!(
            bounds.left() >= frame.left() && bounds.right() <= frame.right(),
            "{id}: {bounds:?} in {frame:?}"
        );
    }
}

#[gpui::test]
fn a_rename_and_memory_limit_are_one_save_and_can_be_cleared(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let revision = page.revision();
    page.fill(NAME, "Harbor");
    page.fill(MEMORY_MAX, "26.5");
    page.fill(MEMORY_HIGH, "24");
    page.save_ok();

    assert_eq!(page.revision(), revision + 1);
    assert_eq!(page.stored(PROJECT_ATLAS).name, "Harbor");
    assert_eq!(page.settings().memory_max_mib, 26 * 1024 + 512);
    assert_eq!(page.settings().memory_high_mib, 24 * 1024);

    page.fill(MEMORY_MAX, "");
    page.save_ok();
    assert_eq!(page.revision(), revision + 2);
    assert_eq!(page.settings().memory_max_mib, 0);
    assert_eq!(page.settings().memory_high_mib, 0);
    assert!(page.draft().memory_max.is_empty());
    assert!(page.draft().memory_high.is_empty());
}

#[gpui::test]
fn memory_validation_blocks_save_and_unsupported_host_disables_inputs(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let revision = page.revision();

    page.fill(MEMORY_MAX, "0.5");
    assert!(page.has(MEMORY_MAX_ERROR));
    page.click(SAVE);
    assert_eq!(page.revision(), revision);

    page.fill(MEMORY_MAX, "20");
    assert!(!page.has(MEMORY_MAX_ERROR));
    page.fill(MEMORY_HIGH, "25");
    assert!(page.has(MEMORY_HIGH_ERROR));
    page.click(SAVE);
    assert_eq!(page.revision(), revision);

    page.click("project-settings-discard");
    assert!(!page.draft().is_unsaved());

    page.act(|s, cx| {
        s.set_resource_usage_for_test(
            Some(v1::GetResourceUsageResponse {
                unavailable_reason: Some("cgroup v2 is required".to_owned()),
                ..Default::default()
            }),
            None,
            cx,
        );
    });
    assert!(page.has(MEMORY_UNAVAILABLE));
    page.fill(MEMORY_MAX, "16");
    assert!(page.draft().memory_max.is_empty());
    assert!(!page.draft().is_unsaved());
}
