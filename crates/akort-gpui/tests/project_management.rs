use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{AkortStore, BackendMode, DeviceScope, StoreSnapshot, connect, v1};
use akort_gpui::RootView;
use akort_gpui::favicon_cache::{FaviconCache, FaviconState, FaviconSurface, favicon_cache_key};
use akort_gpui::project_icon::render_project_icon;
use akort_gpui::project_palette::ProjectColor;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::overlays::{
    available_projects, new_thread_error, selected_new_thread_folders,
    selected_new_thread_project_id, submit_new_thread, toggle_new_thread_folder,
};
use akort_gpui::views::project_settings::folders::validate_candidate_folder;
use akort_gpui::views::project_settings::{
    ProjectIconMode, build_settings_patch, discard_project_draft, draft_for_session, mutate_draft,
    save_project_settings, validate_draft,
};
use akort_gpui::views::sidebar::{ProjectGroup, grouped_projects};
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};

const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const SAFE_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32"><rect width="32" height="32" fill="#60A5FA"/></svg>"##;

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let p = std::env::temp_dir().join(format!("akort-pm-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).expect("create temp dir");
        Self(p)
    }
    fn path_str(&self) -> String {
        self.0.to_str().expect("utf8 path").to_owned()
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

impl Harness {
    fn new(cx: &mut TestAppContext) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow backend");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.into(),
                principal_id: "owner-test".into(),
                device_id: "desktop-local".into(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("bootstrap");
            (store, connected.shadow, mission_id)
        });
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
        let (_win, vcx) = cx.add_window_view({
            let s = session.clone();
            move |w, cx| RootView::new(s, w, cx)
        });
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        vcx.run_until_parked();
        Self {
            rt,
            store,
            session,
            vcx,
        }
    }

    fn sync_snapshot(&mut self) {
        let snap = self.store.snapshot();
        self.session.update(&mut self.vcx, |s, cx| {
            s.snapshot = snap;
            cx.notify();
        });
        self.vcx.run_until_parked();
    }

    fn wait_for(&mut self, what: &str, pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static) {
        for _ in 0..80 {
            self.vcx.run_until_parked();
            if pred(&self.store.snapshot()) {
                self.sync_snapshot();
                return;
            }
            self.rt.block_on(tokio::task::yield_now());
        }
        self.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), self.store.wait_for(pred))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                .expect("store stream alive");
        });
        self.sync_snapshot();
    }

    fn pump_until(&mut self, what: &str, pred: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..160 {
            self.vcx.run_until_parked();
            if pred(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.rt
                .block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
        }
        panic!("condition {what} did not become true within bounded pumps");
    }

    fn load_and_wait_favicon(&mut self, pid: &str, path: &str) {
        let key = favicon_cache_key(self.rev(pid), path);
        self.session.update(&mut self.vcx, |s, cx| {
            let _ = FaviconCache::ensure_loaded(FaviconSurface::Rail, pid, &key, s, cx);
        });
        let pid_owned = pid.to_owned();
        let key_owned = key.clone();
        self.pump_until(&format!("favicon {pid}"), move |h| {
            h.vcx.read(|cx| {
                matches!(
                    cx.try_global::<FaviconCache>()
                        .and_then(|c| c.state(&pid_owned, &key_owned)),
                    Some(FaviconState::Ready(_))
                )
            })
        });
    }

    fn rev(&self, id: &str) -> u64 {
        self.store.snapshot().projects[id]
            .r#ref
            .as_ref()
            .map_or(0, |r| r.revision)
    }

    fn upsert(&self, id: &str, name: &str, ws: Option<v1::Ref>) {
        self.rt.block_on(async {
            let r = self
                .store
                .upsert_project(Some(id), name, ws, Default::default(), None)
                .await
                .expect("upsert");
            assert_eq!(r.phase, Some(v1::ReceiptPhase::Completed as i32));
        });
    }

    fn assert_archived_state(&self, archived: bool, expected_missions: &[String]) {
        self.session.read_with(&self.vcx, |s, _| {
            let grouped = grouped_projects(s, false);
            let (present, absent) = if archived {
                (&grouped.archived, &grouped.active)
            } else {
                (&grouped.active, &grouped.archived)
            };
            assert!(absent.iter().all(|g| g.id != PROJECT_BEACON));
            let group = present
                .iter()
                .find(|g| g.id == PROJECT_BEACON)
                .expect("Beacon group");
            assert_eq!(mission_ids(group), expected_missions);
        });
    }
}

fn mission_ids(g: &ProjectGroup) -> Vec<String> {
    g.missions.iter().map(|(id, _)| id.clone()).collect()
}

fn psettings<'a>(s: &'a StoreSnapshot, id: &str) -> Option<&'a v1::ProjectSettings> {
    s.projects.get(id).and_then(|p| p.settings.as_ref())
}

#[gpui::test]
fn sidebar_project_grouping_icons_and_jailed_favicon_loading(cx: &mut TestAppContext) {
    let temp = TempDir::new("favicon");
    std::fs::create_dir(temp.0.join(".git")).expect("mkdir .git");
    std::fs::write(temp.0.join("favicon.svg"), SAFE_SVG).expect("write svg");
    std::fs::create_dir_all(temp.0.join("public")).expect("mkdir public");
    std::fs::write(temp.0.join("public/favicon.png"), PNG_1X1).expect("write png");

    let temp_rebound = TempDir::new("favicon-rebound");
    std::fs::create_dir(temp_rebound.0.join(".git")).expect("mkdir rebound .git");
    std::fs::write(temp_rebound.0.join("favicon.svg"), SAFE_SVG).expect("write rebound svg");

    let mut h = Harness::new(cx);
    let pid = "proj-favicon";
    h.upsert(pid, "Favicon App", None);
    h.wait_for("favicon project", move |s| s.projects.contains_key(pid));

    let temp_path = temp.path_str();
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_project_repo(pid, &temp_path, cx);
    });
    h.pump_until("repo bound for favicon", |h| {
        h.rt.block_on(h.store.get_project_favicon(pid))
            .is_ok_and(|resp| resp.found)
    });
    h.load_and_wait_favicon(pid, "");

    let first_key = favicon_cache_key(h.rev(pid), "");
    let rebound_path = temp_rebound.path_str();
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_project_repo(pid, &rebound_path, cx);
    });
    h.pump_until("favicon cache invalidated on repo rebind", |h| {
        h.vcx.read(|cx| {
            cx.try_global::<FaviconCache>()
                .and_then(|c| c.state(pid, &first_key))
                .is_none()
        })
    });

    let rev_before_rebind = h.rev(pid);
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_project_repo(pid, &temp_path, cx);
    });
    h.wait_for("repo rebound revision", move |s| {
        s.projects
            .get(pid)
            .and_then(|p| p.r#ref.as_ref())
            .is_some_and(|r| r.revision > rev_before_rebind)
    });
    h.pump_until("repo rebound back to temp", |h| {
        h.rt.block_on(h.store.get_project_favicon(pid))
            .is_ok_and(|resp| resp.found)
    });

    let rev = h.rev(pid);
    h.session.update(&mut h.vcx, |s, cx| {
        s.update_project_settings(
            pid.into(),
            None,
            None,
            false,
            None,
            Some("public/favicon.png".into()),
            false,
            vec![],
            Some(rev),
            cx,
        );
    });
    h.wait_for("png favicon path", move |s| {
        psettings(s, pid).is_some_and(|st| st.favicon_path == "public/favicon.png")
    });
    h.load_and_wait_favicon(pid, "public/favicon.png");

    let icon_kinds = [
        v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
            name: "orbit".into(),
            color: ProjectColor::Cyan.key().into(),
        }),
        v1::project_icon::Kind::Emoji(v1::ProjectIconEmoji {
            emoji: "🚀".into(),
            color: ProjectColor::Amber.key().into(),
        }),
        v1::project_icon::Kind::Monogram(v1::ProjectIconMonogram {
            text: "FA".into(),
            color: ProjectColor::Violet.key().into(),
        }),
    ];
    for kind in icon_kinds {
        let st = v1::ProjectSettings {
            icon: Some(v1::ProjectIcon { kind: Some(kind) }),
            ..Default::default()
        };
        let _ = render_project_icon("Favicon App", Some(&st), None, 24.0);
    }
    h.session.read_with(&h.vcx, |s, _| {
        let grouped = grouped_projects(s, false);
        assert!(grouped.active.iter().any(|g| g.id == pid) && grouped.archived.is_empty());
    });
    h.store.close();
}

#[gpui::test]
fn archive_and_unarchive_project_preserves_missions(cx: &mut TestAppContext) {
    let mut h = Harness::new(cx);
    let before = h.session.read_with(&h.vcx, |s, _| {
        let g = grouped_projects(s, false)
            .active
            .into_iter()
            .find(|g| g.id == PROJECT_BEACON)
            .expect("Beacon");
        assert!(!g.missions.is_empty());
        mission_ids(&g)
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.toggle_project_archived(PROJECT_BEACON.into(), true, cx)
    });
    h.wait_for("Beacon archived", |s| {
        psettings(s, PROJECT_BEACON).is_some_and(|st| st.archived)
    });
    h.assert_archived_state(true, &before);

    h.session.update(&mut h.vcx, |s, cx| {
        s.toggle_project_archived(PROJECT_BEACON.into(), false, cx)
    });
    h.wait_for("Beacon unarchived", |s| {
        psettings(s, PROJECT_BEACON).is_some_and(|st| !st.archived)
    });
    h.assert_archived_state(false, &before);
    h.store.close();
}

#[gpui::test]
fn project_settings_validation_and_round_trip(cx: &mut TestAppContext) {
    let dir_api = TempDir::new("settings-api");
    let dir_web = TempDir::new("settings-web");
    let api_path = dir_api.path_str();
    let web_path = dir_web.path_str();

    let mut h = Harness::new(cx);
    let sid = h.session.entity_id();

    for (n, p) in [
        ("", ""),
        ("rel", "relative/path"),
        ("dot", "/w/../etc"),
        ("nul", "/w/bad\0p"),
    ] {
        assert!(validate_candidate_folder(&[], n, p).is_err());
    }
    let first = validate_candidate_folder(&[], "", &format!("{api_path}/")).expect("valid folder");
    assert_eq!(first.path, api_path);
    assert!(validate_candidate_folder(std::slice::from_ref(&first), "dup", &api_path).is_err());
    let max: Vec<_> = (0..128)
        .map(|i| v1::TrackedFolder {
            path: format!("/w/r-{i}"),
            name: format!("r-{i}"),
        })
        .collect();
    assert!(validate_candidate_folder(&max, "extra", "/w/r-128").is_err());

    h.session.update(&mut h.vcx, |s, cx| {
        s.open_project_settings(PROJECT_ATLAS.into(), cx)
    });
    h.vcx.run_until_parked();

    let second = validate_candidate_folder(std::slice::from_ref(&first), "Web UI", &web_path)
        .expect("second");
    h.session.update(&mut h.vcx, |_, cx| {
        mutate_draft(sid, cx, |d| d.favicon_path = "../secret.svg".into());
        assert!(validate_draft(&draft_for_session(sid, cx)).is_err());
        mutate_draft(sid, cx, |d| {
            d.mode = ProjectIconMode::Lucide;
            d.lucide_name = "orbit".into();
            d.color = ProjectColor::Violet;
            d.favicon_path = "brand/app-icon.svg".into();
            d.tracked_folders = vec![first.clone(), second.clone()];
            d.archived = true;
        });
    });
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, save_project_settings);
    h.wait_for("Atlas settings saved", |s| {
        psettings(s, PROJECT_ATLAS).is_some_and(|st| st.archived && st.tracked_folders.len() == 2)
    });
    h.pump_until("the page shows the saved settings", |h| {
        h.session.update(&mut h.vcx, |s, cx| {
            let draft = draft_for_session(sid, cx);
            s.settings_open && !draft.saving && !draft.is_unsaved()
        })
    });

    let persisted = h.store.snapshot().projects[PROJECT_ATLAS]
        .settings
        .clone()
        .expect("settings");
    assert!(persisted.archived && persisted.favicon_path == "brand/app-icon.svg");
    assert_eq!(persisted.tracked_folders, vec![first, second]);
    let expected_icon = v1::ProjectIcon {
        kind: Some(v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
            name: "orbit".into(),
            color: "violet".into(),
        })),
    };
    assert_eq!(persisted.icon, Some(expected_icon));
    h.store.close();
}

#[gpui::test]
fn project_settings_dirty_draft_partial_patch_and_conflict_keeps_the_draft(
    cx: &mut TestAppContext,
) {
    let dir_keep = TempDir::new("keep-folder");
    let keep_folder = v1::TrackedFolder {
        path: dir_keep.path_str(),
        name: "Keep".into(),
    };
    let mut h = Harness::new(cx);
    let sid = h.session.entity_id();

    let init_rev = h.rev(PROJECT_ATLAS);
    h.session.update(&mut h.vcx, |s, cx| {
        s.update_project_settings(
            PROJECT_ATLAS.into(),
            None,
            None,
            false,
            None,
            None,
            true,
            vec![keep_folder.clone()],
            Some(init_rev),
            cx,
        );
    });
    h.wait_for("initial tracked folder", |s| {
        psettings(s, PROJECT_ATLAS).is_some_and(|st| st.tracked_folders.len() == 1)
    });

    let base_rev = h.rev(PROJECT_ATLAS);
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_project_settings(PROJECT_ATLAS.into(), cx);
    });
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |_, cx| {
        mutate_draft(sid, cx, |d| {
            d.mode = ProjectIconMode::Lucide;
            d.lucide_name = "orbit".into();
            d.color = ProjectColor::Cyan;
        });
        let draft = draft_for_session(sid, cx);
        assert!(draft.icon_dirty && !draft.folders_dirty && !draft.archived_dirty);
        let patch = build_settings_patch(&draft)
            .expect("valid patch")
            .expect("dirty patch");
        assert!(patch.set_icon);
        assert!(!patch.set_tracked_folders);
        assert!(patch.tracked_folders.is_empty());
        assert!(patch.archived.is_none());
        assert!(patch.favicon_path.is_none());
    });

    // Simulate a remote revision bump while the user has unsaved edits.
    h.rt.block_on(async {
        let receipt = h
            .store
            .update_project(
                PROJECT_ATLAS,
                None,
                Some(true),
                false,
                None,
                None,
                false,
                vec![],
                Some(base_rev),
            )
            .await
            .expect("remote update");
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    });
    h.wait_for("remote revision bump", move |s| {
        s.projects[PROJECT_ATLAS]
            .r#ref
            .as_ref()
            .is_some_and(|r| r.revision > base_rev)
    });
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |_, cx| {
        let draft = draft_for_session(sid, cx);
        assert_eq!(draft.base_revision, base_rev);
        assert_eq!(draft.mode, ProjectIconMode::Lucide);
        assert_eq!(draft.lucide_name, "orbit");
        assert_eq!(draft.color, ProjectColor::Cyan);
        assert!(draft.stale_remote_notice.is_some());
    });

    // Saving with stale base_revision must be rejected and keep the draft, also while another page is open.
    h.session.update(&mut h.vcx, save_project_settings);
    h.pump_until("conflict rejection settles", |h| {
        h.session.update(&mut h.vcx, |_, cx| {
            let d = draft_for_session(sid, cx);
            !d.saving && d.error.is_some()
        })
    });
    h.session.update(&mut h.vcx, |s, cx| {
        let d = draft_for_session(sid, cx);
        assert_eq!(d.lucide_name, "orbit");
        assert!(d.error.is_some());
        s.close_settings(cx);
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_project_settings(PROJECT_ATLAS.into(), cx);
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        let d = draft_for_session(sid, cx);
        assert_eq!(d.lucide_name, "orbit", "leaving keeps the draft");
        assert_eq!(d.base_revision, base_rev, "and the revision it is based on");
        assert!(d.stale_remote_notice.is_some());
        discard_project_draft(s, cx);
        let d = draft_for_session(sid, cx);
        assert!(!d.is_unsaved() && d.archived && d.base_revision > base_rev);
    });

    // Reopen, make an icon-only edit, save at current revision, and verify folders untouched.
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_project_settings(PROJECT_ATLAS.into(), cx);
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |_, cx| {
        mutate_draft(sid, cx, |d| {
            d.mode = ProjectIconMode::Emoji;
            d.emoji = "⚡".into();
        });
    });
    h.session.update(&mut h.vcx, save_project_settings);
    h.pump_until("icon-only save is stored", |h| {
        h.session.update(&mut h.vcx, |_, cx| {
            let draft = draft_for_session(sid, cx);
            !draft.saving && !draft.is_unsaved() && draft.error.is_none()
        })
    });
    let final_settings = h.store.snapshot().projects[PROJECT_ATLAS]
        .settings
        .clone()
        .expect("settings");
    assert_eq!(final_settings.tracked_folders, vec![keep_folder]);
    h.store.close();
}

#[gpui::test]
fn new_thread_pins_project_id_preserves_primary_folder_order_and_blocks_archived(
    cx: &mut TestAppContext,
) {
    let dir_a = TempDir::new("a-first-alpha");
    let dir_b = TempDir::new("z-second-alpha");
    let path_a = dir_a.path_str();
    let path_b = dir_b.path_str();

    let mut h = Harness::new(cx);
    let folders = vec![
        v1::TrackedFolder {
            path: path_a.clone(),
            name: "Alpha".into(),
        },
        v1::TrackedFolder {
            path: path_b.clone(),
            name: "Zulu".into(),
        },
    ];
    let atlas_rev = h.rev(PROJECT_ATLAS);
    h.session.update(&mut h.vcx, |s, cx| {
        s.toggle_project_archived(PROJECT_BEACON.into(), true, cx);
        s.update_project_settings(
            PROJECT_ATLAS.into(),
            None,
            Some(false),
            false,
            None,
            None,
            true,
            folders,
            Some(atlas_rev),
            cx,
        );
    });
    h.upsert("proj-gamma", "Gamma", None);
    h.wait_for("projects updated", |s| {
        s.projects.contains_key("proj-gamma")
            && psettings(s, PROJECT_BEACON).is_some_and(|st| st.archived)
            && psettings(s, PROJECT_ATLAS).is_some_and(|st| st.tracked_folders.len() == 2)
    });

    h.session.read_with(&h.vcx, |s, _| {
        let choices = available_projects(s);
        assert!(choices.iter().all(|c| c.id != PROJECT_BEACON));
        assert!(choices.iter().any(|c| c.id == "proj-gamma"));
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.open_new_thread_popover_for(Some("proj-gamma".into()), cx)
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(selected_new_thread_project_id(s, cx), "proj-gamma");
        assert!(s.new_thread_initial_project_id.is_none());
    });

    // Adding a project sorting before Gamma must NOT shift the pinned selection.
    h.upsert("proj-aaa", "AAA First", None);
    h.wait_for("proj-aaa inserted", |s| s.projects.contains_key("proj-aaa"));
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(selected_new_thread_project_id(s, cx), "proj-gamma");
    });

    // Archiving the selected project while open blocks submission cleanly with an inline error.
    let before_blocked = h.store.snapshot().missions.len();
    h.session.update(&mut h.vcx, |s, cx| {
        s.toggle_project_archived("proj-gamma".into(), true, cx);
    });
    h.wait_for("proj-gamma archived", |s| {
        psettings(s, "proj-gamma").is_some_and(|st| st.archived)
    });
    h.session.update(&mut h.vcx, |s, cx| {
        submit_new_thread(s, "Should block".into(), cx);
        assert!(s.new_thread_popover_open);
        assert!(new_thread_error(cx).is_some());
    });
    assert_eq!(h.store.snapshot().missions.len(), before_blocked);

    // Select Zulu first, then Alpha: explicit Vec order must keep Zulu as Primary (index 0).
    let before_count = h.store.snapshot().missions.len();
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_new_thread_popover_for(Some(PROJECT_ATLAS.into()), cx)
    });
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(selected_new_thread_project_id(s, cx), PROJECT_ATLAS);
        toggle_new_thread_folder(&path_b, cx);
        toggle_new_thread_folder(&path_a, cx);
        let sel = selected_new_thread_folders(cx);
        assert_eq!(sel, vec![path_b.clone(), path_a.clone()]);
        // Removing a selected folder remotely must block submit rather than silently dropping it.
        toggle_new_thread_folder("/nonexistent/removed-folder", cx);
        submit_new_thread(s, "Should fail missing folder".into(), cx);
        assert!(s.new_thread_popover_open);
        assert!(new_thread_error(cx).is_some());
        toggle_new_thread_folder("/nonexistent/removed-folder", cx);
        submit_new_thread(s, "Multirepo sync".into(), cx);
    });

    h.wait_for("multirepo mission", move |s| {
        s.missions.len() > before_count
    });
    let created = h
        .store
        .snapshot()
        .missions
        .values()
        .find(|m| m.title == "Multirepo sync")
        .cloned()
        .expect("created");
    assert_eq!(created.project_id, PROJECT_ATLAS);
    assert_eq!(created.target_folders, vec![path_b, path_a]);
    h.store.close();
}

#[gpui::test]
fn sidebar_archived_disclosure_click_and_hydrated_deletion_without_resurrection(
    cx: &mut TestAppContext,
) {
    let mut h = Harness::new(cx);
    let beacon_missions = h.session.read_with(&h.vcx, |s, _| {
        let g = grouped_projects(s, false)
            .active
            .into_iter()
            .find(|g| g.id == PROJECT_BEACON)
            .expect("Beacon");
        mission_ids(&g)
    });
    assert!(!beacon_missions.is_empty());

    h.session.update(&mut h.vcx, |s, cx| {
        s.toggle_project_archived(PROJECT_BEACON.into(), true, cx);
    });
    h.wait_for("Beacon archived for sidebar click", |s| {
        psettings(s, PROJECT_BEACON).is_some_and(|st| st.archived)
    });

    let beacon_el: &'static str =
        Box::leak(format!("rail-project-{PROJECT_BEACON}").into_boxed_str());
    let mission_el: &'static str =
        Box::leak(format!("rail-mission-{}", beacon_missions[0]).into_boxed_str());

    // Collapsed by default: toggle is present, archived project header is hidden.
    let toggle_bounds = h
        .vcx
        .debug_bounds("rail-archived-projects-toggle")
        .expect("archived disclosure toggle rendered");
    assert!(h.vcx.debug_bounds(beacon_el).is_none());

    h.vcx
        .simulate_click(toggle_bounds.center(), Modifiers::none());
    h.vcx.run_until_parked();

    assert!(
        h.vcx.debug_bounds(beacon_el).is_some(),
        "clicking rail-archived-projects-toggle must reveal archived project"
    );
    assert!(
        h.vcx.debug_bounds(mission_el).is_some(),
        "expanding archived section must expose archived project threads"
    );

    // Once hydrated, removing a project from snapshot.projects must NOT resurrect via legacy self.projects.
    h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.projects_hydrated);
        let stale = v1::Project {
            r#ref: Some(v1::Ref {
                kind: "projects".into(),
                id: "proj-deleted-ghost".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            name: "Deleted Ghost".into(),
            workspace_ref: None,
            created_at: None,
            settings: None,
        };
        Arc::make_mut(&mut s.projects).push(stale);
        let mut next = (*s.snapshot).clone();
        let mut projects_map = (*next.projects).clone();
        projects_map.remove(PROJECT_BEACON);
        next.projects = Arc::new(projects_map);
        s.snapshot = Arc::new(next);
        cx.notify();
    });
    h.vcx.run_until_parked();

    h.session.read_with(&h.vcx, |s, _| {
        let ids: Vec<String> = s
            .all_projects()
            .into_iter()
            .filter_map(|p| p.r#ref.map(|r| r.id))
            .collect();
        assert!(!ids.iter().any(|id| id == "proj-deleted-ghost"));
        assert!(!ids.iter().any(|id| id == PROJECT_BEACON));
        assert!(s.project_by_id("proj-deleted-ghost").is_none());
        assert!(s.project_by_id(PROJECT_BEACON).is_none());
    });
    h.store.close();
}

#[gpui::test]
fn favicon_empty_completions_release_slots_and_wake_queued_favicons(cx: &mut TestAppContext) {
    let temp = TempDir::new("favicon-queued");
    std::fs::create_dir(temp.0.join(".git")).expect("mkdir .git");
    std::fs::write(temp.0.join("favicon.svg"), SAFE_SVG).expect("write svg");

    let mut h = Harness::new(cx);
    // Create 8 projects without favicons (filling MAX_CONCURRENT_FAVICON_LOADS) plus a 9th with one.
    for idx in 0..8 {
        let pid = format!("proj-empty-{idx}");
        h.upsert(&pid, &format!("Empty {idx}"), None);
    }
    let queued_pid = "proj-queued-real";
    h.upsert(queued_pid, "Queued Real", None);
    h.wait_for("queued projects visible", |s| {
        s.projects.contains_key("proj-queued-real") && s.projects.contains_key("proj-empty-7")
    });

    let repo_path = temp.path_str();
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_project_repo(queued_pid, &repo_path, cx);
    });
    h.pump_until("queued repo bound", |h| {
        h.rt.block_on(h.store.get_project_favicon(queued_pid))
            .is_ok_and(|resp| resp.found)
    });

    // The sidebar loads icons of the rows in view only; folded, every project is in view.
    h.session.update(&mut h.vcx, |s, cx| {
        s.sidebar_collapsed = true;
        cx.notify();
    });
    // Clear cache and pump renders so all 9 projects compete for the 8 slots.
    h.vcx
        .update(|_w, cx| cx.default_global::<FaviconCache>().clear());
    let queued_key = favicon_cache_key(h.rev(queued_pid), "");
    h.session.update(&mut h.vcx, |_, cx| cx.notify());
    h.pump_until(
        "queued favicon reaches Ready after empty slots finish",
        |h| {
            h.vcx.read(|cx| {
                matches!(
                    cx.try_global::<FaviconCache>()
                        .and_then(|c| c.state(queued_pid, &queued_key)),
                    Some(FaviconState::Ready(_))
                )
            })
        },
    );
    h.store.close();
}
