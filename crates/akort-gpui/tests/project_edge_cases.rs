use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{AkortStore, BackendMode, DeviceScope, StoreSnapshot, connect, v1};
use akort_gpui::RootView;
use akort_gpui::favicon_cache::{
    FaviconCache, FaviconState, FaviconSurface, MAX_CACHED_FAVICON_DIM, MAX_CACHED_FAVICONS,
    favicon_cache_key,
};
use akort_gpui::project_palette::ProjectColor;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::overlays::{
    new_thread_error, selected_new_thread_project_id, submit_new_thread,
};
use akort_gpui::views::project_settings::{
    ProjectIconMode, draft_for_session, mutate_draft, pending_save_attempt_id,
    project_settings_modal_instance_id, save_project_settings, sync_project_settings_lifecycle,
};
use akort_gpui::views::shortcuts::DismissTopLayer;
use akort_gpui::views::sidebar::grouped_projects;
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};

struct TempDir(PathBuf);
impl TempDir {
    fn new(label: &str) -> Self {
        let p = std::env::temp_dir().join(format!("akort-edge-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).expect("mkdir");
        Self(p)
    }
    fn path_str(&self) -> String {
        self.0.to_str().expect("utf8").to_owned()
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
                .unwrap(),
        );
        let (store, shadow, mid) = rt.block_on(async {
            let c = connect(BackendMode::Shadow).await.expect("shadow");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.into(),
                principal_id: "owner-test".into(),
                device_id: "desktop-local".into(),
            };
            let store = AkortStore::new(c.client.clone(), scope);
            let mid = bootstrap_store(&store).await.expect("bootstrap");
            (store, c.shadow, mid)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt.clone(), store.clone(), shadow, "Shadow", mid, false, cx)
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

    fn wait_until(&mut self, what: &str, pred: impl Fn(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        for _ in 0..200 {
            let snap = self.store.snapshot();
            self.session.update(&mut self.vcx, |s, cx| {
                s.snapshot = snap;
                cx.notify();
            });
            self.vcx.run_until_parked();
            if pred(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.rt
                .block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
        }
        panic!("condition {what} did not settle");
    }

    fn upsert(&self, id: &str, name: &str) {
        self.rt.block_on(async {
            let r = self
                .store
                .upsert_project(Some(id), name, None, Default::default(), None)
                .await
                .unwrap();
            assert_eq!(r.phase, Some(v1::ReceiptPhase::Completed as i32));
        });
    }
}

fn psettings<'a>(s: &'a StoreSnapshot, id: &str) -> Option<&'a v1::ProjectSettings> {
    s.projects.get(id).and_then(|p| p.settings.as_ref())
}

// 1-bit grayscale 1024x1024 PNG (~129 KiB < MAX_FAVICON_BYTES, decodes to 4 MiB RGBA).
fn make_1024_png() -> Vec<u8> {
    let mut raw = Vec::with_capacity(129 * 1024);
    for _ in 0..1024 {
        raw.push(0);
        raw.resize(raw.len() + 128, 0xAA);
    }
    let (mut s1, mut s2) = (1u32, 0u32);
    for &b in &raw {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    let mut zlib = vec![0x78, 0x01];
    for (i, blk) in raw.chunks(u16::MAX as usize).enumerate() {
        let len = blk.len() as u16;
        zlib.push(u8::from((i + 1) * (u16::MAX as usize) >= raw.len()));
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(blk);
    }
    zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let ihdr = [0, 0, 4, 0, 0, 0, 4, 0, 1, 0, 0, 0, 0];
    for (kind, data) in [
        (b"IHDR", &ihdr[..]),
        (b"IDAT", &zlib[..]),
        (b"IEND", &[][..]),
    ] {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in kind.iter().chain(data) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
        }
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        png.extend_from_slice(kind);
        png.extend_from_slice(data);
        png.extend_from_slice(&(!crc).to_be_bytes());
    }
    png
}

#[gpui::test]
fn settings_save_cancel_reopen_ignores_stale_receipt_and_blocks_saving_edits(
    cx: &mut TestAppContext,
) {
    let mut h = Harness::new(cx);
    let sid = h.session.entity_id();
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_project_settings(PROJECT_ATLAS.into(), cx)
    });
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |s, cx| {
        let inst = project_settings_modal_instance_id(sid, cx);
        assert!(inst > 0);
        mutate_draft(sid, cx, |d| {
            d.mode = ProjectIconMode::Emoji;
            d.emoji = "🔥".into();
        });
        save_project_settings(s, cx);
        assert!(pending_save_attempt_id(sid, cx).is_some() && draft_for_session(sid, cx).saving);

        // Mutations attempted while saving must be ignored so no edit is silently discarded.
        mutate_draft(sid, cx, |d| {
            d.mode = ProjectIconMode::Lucide;
            d.emoji = "💥".into();
            d.lucide_name = "flame".into();
            d.color = ProjectColor::Rose;
            d.archived = true;
        });
        let frozen = draft_for_session(sid, cx);
        assert_eq!(frozen.mode, ProjectIconMode::Emoji);
        assert_eq!(frozen.emoji, "🔥");
        assert!(!frozen.archived);

        // Cancel and reopen the SAME project before the first receipt arrives.
        s.close_project_settings(cx);
        sync_project_settings_lifecycle(s, cx);
        s.open_project_settings(PROJECT_ATLAS.into(), cx);
        sync_project_settings_lifecycle(s, cx);
        assert!(project_settings_modal_instance_id(sid, cx) > inst);
        assert!(pending_save_attempt_id(sid, cx).is_none() && !draft_for_session(sid, cx).saving);
        mutate_draft(sid, cx, |d| {
            d.mode = ProjectIconMode::Emoji;
            d.emoji = "🎯".into();
        });
    });

    h.wait_until("first save landed", |h| {
        psettings(&h.store.snapshot(), PROJECT_ATLAS)
            .and_then(|st| st.icon.as_ref())
            .and_then(|i| i.kind.as_ref())
            .is_some_and(|k| matches!(k, v1::project_icon::Kind::Emoji(e) if e.emoji == "🔥"))
    });
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(
            s.project_settings_project_id.as_deref(),
            Some(PROJECT_ATLAS)
        );
        let draft = draft_for_session(sid, cx);
        assert_eq!(draft.emoji, "🎯");
        assert!(!draft.saving && draft.error.is_none());
    });
    h.store.close();
}

#[gpui::test]
fn six_1024_favicons_downsample_and_fit_without_eviction_thrash(cx: &mut TestAppContext) {
    let png = make_1024_png();
    let dirs: Vec<TempDir> = (0..6)
        .map(|i| {
            let d = TempDir::new(&format!("hi-fav-{i}"));
            std::fs::create_dir(d.0.join(".git")).unwrap();
            std::fs::write(d.0.join("favicon.png"), &png).unwrap();
            d
        })
        .collect();
    let mut h = Harness::new(cx);
    let pids: Vec<String> = (0..6).map(|i| format!("proj-hi-fav-{i}")).collect();
    for (i, pid) in pids.iter().enumerate() {
        h.upsert(pid, &format!("HiRes {i}"));
    }
    h.wait_until("6 projects", |h| {
        pids.iter()
            .all(|p| h.store.snapshot().projects.contains_key(p))
    });
    for (pid, dir) in pids.iter().zip(dirs.iter()) {
        let repo = dir.path_str();
        h.session
            .update(&mut h.vcx, |s, cx| s.set_project_repo(pid, &repo, cx));
    }
    h.wait_until("6 favicons", |h| {
        pids.iter().all(|p| {
            h.rt.block_on(h.store.get_project_favicon(p))
                .is_ok_and(|r| r.found)
        })
    });
    h.vcx
        .update(|_w, cx| cx.default_global::<FaviconCache>().clear());
    let snap = h.store.snapshot();
    let keys: Vec<(String, String)> = pids
        .iter()
        .map(|p| {
            (
                p.clone(),
                favicon_cache_key(
                    snap.projects[p].r#ref.as_ref().map_or(0, |r| r.revision),
                    "",
                ),
            )
        })
        .collect();
    for (pid, key) in &keys {
        h.session.update(&mut h.vcx, |s, cx| {
            let _ = FaviconCache::ensure_loaded(FaviconSurface::Rail, pid, key, s, cx);
        });
    }
    h.wait_until("6 cached", |h| {
        h.vcx.read(|cx| {
            cx.try_global::<FaviconCache>().is_some_and(|c| {
                keys.iter()
                    .all(|(p, k)| matches!(c.state(p, k), Some(FaviconState::Ready(_))))
            })
        })
    });
    h.vcx.read(|cx| {
        let c = cx.global::<FaviconCache>();
        assert!(c.decoded_bytes() <= 6 * 65_536);
        for (p, k) in &keys {
            let sz = c.lookup(p, k).expect("cached").size(0);
            assert!(
                sz.width.0 as u32 <= MAX_CACHED_FAVICON_DIM
                    && sz.height.0 as u32 <= MAX_CACHED_FAVICON_DIM
            );
        }
    });
    h.store.close();
}

#[gpui::test]
fn sidebar_archived_empty_row_opens_settings_and_new_thread_preserves_unavailable_id(
    cx: &mut TestAppContext,
) {
    let mut h = Harness::new(cx);
    let empty_pid = "proj-empty-arch";
    h.upsert(empty_pid, "Empty Archived");
    h.wait_until("empty project", |h| {
        h.store.snapshot().projects.contains_key(empty_pid)
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.toggle_project_archived(empty_pid.into(), true, cx);
        s.toggle_project_archived(PROJECT_BEACON.into(), true, cx);
    });
    h.wait_until("projects archived", |h| {
        let s = h.store.snapshot();
        psettings(&s, empty_pid).is_some_and(|st| st.archived)
            && psettings(&s, PROJECT_BEACON).is_some_and(|st| st.archived)
    });

    let click_id = |h: &mut Harness, id: &'static str| {
        let b = h.vcx.debug_bounds(id).expect(id);
        h.vcx.simulate_click(b.center(), Modifiers::none());
        h.vcx.run_until_parked();
    };
    click_id(&mut h, "rail-archived-projects-toggle");
    let row_id: &'static str =
        Box::leak(format!("rail-project-empty-{empty_pid}").into_boxed_str());
    click_id(&mut h, row_id);
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.project_settings_project_id.as_deref(), Some(empty_pid));
        assert!(!s.new_thread_popover_open);
    });

    let before = h.store.snapshot().missions.len();
    for unavailable_id in [PROJECT_BEACON, "proj-deleted-missing"] {
        h.session.update(&mut h.vcx, |s, cx| {
            s.open_new_thread_popover_for(Some(unavailable_id.into()), cx);
        });
        h.vcx.run_until_parked();
        h.session.update(&mut h.vcx, |s, cx| {
            assert_eq!(selected_new_thread_project_id(s, cx), unavailable_id);
            submit_new_thread(s, "Must block".into(), cx);
            assert!(s.new_thread_popover_open && new_thread_error(cx).is_some());
        });
        assert_eq!(h.store.snapshot().missions.len(), before);
    }

    click_id(&mut h, "new-thread-project-chip");
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(selected_new_thread_project_id(s, cx), PROJECT_ATLAS);
        assert!(new_thread_error(cx).is_none());
        submit_new_thread(s, "Allowed after switch".into(), cx);
    });
    h.wait_until("thread created after switch", |h| {
        h.store.snapshot().missions.len() > before
    });

    h.session
        .update(&mut h.vcx, |s, cx| s.open_new_thread_popover_for(None, cx));
    h.vcx.run_until_parked();
    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(selected_new_thread_project_id(s, cx), PROJECT_ATLAS);
    });
    h.store.close();
}

#[gpui::test]
fn settings_escape_close_and_immediate_reopen_without_render_ignores_stale_receipt(
    cx: &mut TestAppContext,
) {
    let mut h = Harness::new(cx);
    let sid = h.session.entity_id();
    h.session.update(&mut h.vcx, |s, cx| {
        s.open_project_settings(PROJECT_ATLAS.into(), cx);
    });
    h.vcx.run_until_parked();

    let (first_inst, seq_before_close) = h.session.update(&mut h.vcx, |s, cx| {
        let inst = project_settings_modal_instance_id(sid, cx);
        let seq = s.project_settings_session_seq;
        assert!(inst > 0 && seq > 0);
        mutate_draft(sid, cx, |d| {
            d.mode = ProjectIconMode::Emoji;
            d.emoji = "🔥".into();
        });
        save_project_settings(s, cx);
        assert!(pending_save_attempt_id(sid, cx).is_some() && draft_for_session(sid, cx).saving);
        (inst, seq)
    });

    // Escape close via production RootView::handle_dismiss_top_layer + immediate reopen with ZERO renders.
    h.vcx.update(|window, cx| {
        window.dispatch_action(Box::new(DismissTopLayer), cx);
    });
    h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.project_settings_project_id.is_none());
        assert_eq!(project_settings_modal_instance_id(sid, cx), 0);
        assert!(pending_save_attempt_id(sid, cx).is_none());
        s.open_project_settings(PROJECT_ATLAS.into(), cx);
        assert_eq!(
            s.project_settings_project_id.as_deref(),
            Some(PROJECT_ATLAS)
        );
        assert!(s.project_settings_session_seq > seq_before_close);
        assert_eq!(project_settings_modal_instance_id(sid, cx), 0);
        assert!(pending_save_attempt_id(sid, cx).is_none());
        assert!(!draft_for_session(sid, cx).saving);
    });

    h.wait_until("stale save receipt delivered", |h| {
        psettings(&h.store.snapshot(), PROJECT_ATLAS)
            .and_then(|st| st.icon.as_ref())
            .and_then(|i| i.kind.as_ref())
            .is_some_and(|k| matches!(k, v1::project_icon::Kind::Emoji(e) if e.emoji == "🔥"))
    });

    h.session.update(&mut h.vcx, |s, cx| {
        assert_eq!(
            s.project_settings_project_id.as_deref(),
            Some(PROJECT_ATLAS)
        );
        assert!(s.project_settings_session_seq > seq_before_close);
        assert!(project_settings_modal_instance_id(sid, cx) > first_inst);
        assert!(pending_save_attempt_id(sid, cx).is_none());
        let draft = draft_for_session(sid, cx);
        assert!(draft.was_open);
        assert_eq!(draft.project_id, PROJECT_ATLAS);
        assert!(!draft.saving);
        assert!(draft.error.is_none());
    });
    h.store.close();
}

#[gpui::test]
fn sidebar_700_projects_settles_without_favicon_refetch_cycle(cx: &mut TestAppContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let (store, shadow, mid) = rt.block_on(async {
        let c = connect(BackendMode::Shadow).await.expect("shadow");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.into(),
            principal_id: "owner-test".into(),
            device_id: "desktop-local".into(),
        };
        let store = AkortStore::new(c.client.clone(), scope);
        let mid = bootstrap_store(&store).await.expect("bootstrap");
        for idx in 0..700 {
            let pid = format!("proj-bulk-{idx:04}");
            let r = store
                .upsert_project(
                    Some(&pid),
                    format!("Bulk Project {idx:04}"),
                    None,
                    Default::default(),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(r.phase, Some(v1::ReceiptPhase::Completed as i32));
        }
        (store, c.shadow, mid)
    });

    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store.clone(), shadow, "Shadow", mid, false, cx));
    let deadline = Instant::now() + Duration::from_secs(5);
    while store.snapshot().projects.len() < 700 {
        assert!(Instant::now() < deadline, "700 projects did not hydrate");
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(10)).await });
    }
    session.update(cx, |s, cx| {
        s.snapshot = store.snapshot();
        s.projects_hydrated = true;
        cx.default_global::<FaviconCache>().clear();
    });

    let groups = session.read_with(cx, |s, _| grouped_projects(s, false).active);
    assert!(groups.len() >= 700);
    let mut settled = false;
    for _pass in 0..64 {
        let before = cx.read(|cx| cx.global::<FaviconCache>().fetch_dispatches());
        session.update(cx, |s, cx| {
            cx.default_global::<FaviconCache>()
                .begin_render_pass(FaviconSurface::Rail);
            for group in &groups {
                let path = group
                    .settings
                    .as_ref()
                    .map_or("", |st| st.favicon_path.as_str());
                let key = favicon_cache_key(group.revision, path);
                let _ = FaviconCache::ensure_loaded(FaviconSurface::Rail, &group.id, &key, s, cx);
            }
        });
        let started = cx.read(|cx| cx.global::<FaviconCache>().fetch_dispatches() > before);
        let drain_deadline = Instant::now() + Duration::from_secs(5);
        while cx.read(|cx| cx.global::<FaviconCache>().in_flight_len() > 0) {
            cx.run_until_parked();
            if cx.read(|cx| cx.global::<FaviconCache>().in_flight_len() == 0) {
                break;
            }
            assert!(Instant::now() < drain_deadline, "favicon batch timed out");
            rt.block_on(async { tokio::time::sleep(Duration::from_millis(5)).await });
        }
        if !started {
            settled = true;
            break;
        }
    }
    assert!(settled, "700-row sidebar must settle");

    let dispatches_after_settle = cx.read(|cx| {
        let cache = cx.global::<FaviconCache>();
        assert_eq!(cache.len(), MAX_CACHED_FAVICONS);
        assert_eq!(cache.evictions(), 0);
        assert_eq!(cache.in_flight_len(), 0);
        assert_eq!(cache.fetch_dispatches(), MAX_CACHED_FAVICONS as u64);
        cache.fetch_dispatches()
    });

    // Mount real RootView and render both expanded and folded sidebar passes over all 700 rows.
    let (_win, vcx) = cx.add_window_view({
        let s = session.clone();
        move |w, cx| RootView::new(s, w, cx)
    });
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    session.update(&mut vcx.clone(), |s, cx| {
        s.sidebar_collapsed = true;
        cx.notify();
    });
    vcx.run_until_parked();

    vcx.read(|cx| {
        let cache = cx.global::<FaviconCache>();
        assert_eq!(cache.fetch_dispatches(), dispatches_after_settle);
        assert_eq!(cache.evictions(), 0);
        assert_eq!(cache.in_flight_len(), 0);
        assert_eq!(cache.len(), MAX_CACHED_FAVICONS);
    });

    // Opening Project Settings for project #129 while 128 sidebar rows are pinned dispatches immediately.
    let preview_group = &groups[MAX_CACHED_FAVICONS];
    let preview_path = preview_group
        .settings
        .as_ref()
        .map_or("", |st| st.favicon_path.as_str());
    let preview_key = favicon_cache_key(preview_group.revision, preview_path);
    session.update(&mut vcx.clone(), |s, cx| {
        s.open_project_settings(preview_group.id.clone(), cx);
    });
    vcx.run_until_parked();
    let preview_deadline = Instant::now() + Duration::from_secs(5);
    while !vcx.read(|cx| {
        let cache = cx.global::<FaviconCache>();
        cache.in_flight_len() == 0
            && matches!(
                cache.state(&preview_group.id, &preview_key),
                Some(FaviconState::Empty | FaviconState::Ready(_))
            )
    }) {
        vcx.run_until_parked();
        assert!(
            Instant::now() < preview_deadline,
            "priority preview favicon did not load"
        );
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(5)).await });
    }

    // Switching sidebar filter to a single uncached project dispatches on its very first render pass.
    let filtered_group = &groups[MAX_CACHED_FAVICONS + 1];
    let filtered_path = filtered_group
        .settings
        .as_ref()
        .map_or("", |st| st.favicon_path.as_str());
    let filtered_key = favicon_cache_key(filtered_group.revision, filtered_path);
    let dispatches_before_filter = vcx.read(|cx| cx.global::<FaviconCache>().fetch_dispatches());
    session.update(&mut vcx.clone(), |s, cx| {
        cx.default_global::<FaviconCache>()
            .begin_render_pass(FaviconSurface::Rail);
        let _ = FaviconCache::ensure_loaded(
            FaviconSurface::Rail,
            &filtered_group.id,
            &filtered_key,
            s,
            cx,
        );
    });
    vcx.read(|cx| {
        let cache = cx.global::<FaviconCache>();
        assert_eq!(cache.fetch_dispatches(), dispatches_before_filter + 1);
    });
    store.close();
}
