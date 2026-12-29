//! Saving a project while the window has not heard of its new revision yet.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS, PROJECT_BEACON};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use akort_gpui::RootView;
use akort_gpui::session::DesktopSession;
use akort_gpui::views::project_settings::{
    ProjectSettingsDraft, discard_project_draft, draft_for_session, mutate_draft,
    save_project_settings,
};
use gpui::{AppContext as _, Context, Entity, TestAppContext, VisualTestContext, px, size};

const STALE: &str = "project-settings-stale-notice";

/// A window whose store has no event stream: it learns of a revision only from `deliver`.
struct Page {
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    elsewhere: AkortStore,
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
        let scope = |device: &str| DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: device.to_owned(),
        };
        let (store, elsewhere) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let store = AkortStore::new(connected.client.clone(), scope("desktop-local"));
            store.refresh_projects().await.expect("projects");
            let elsewhere = AkortStore::new(connected.client, scope("desktop-local"));
            (store, elsewhere)
        });
        let session = cx.new(|cx| {
            let mission = String::new();
            DesktopSession::new(rt.clone(), store.clone(), None, "Test", mission, false, cx)
        });
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1512.0), px(1400.0)));
        let mut page = Self {
            rt,
            store,
            elsewhere,
            session,
            vcx,
        };
        page.deliver();
        page.show(PROJECT_ATLAS);
        page
    }

    fn act(&mut self, f: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>)) {
        self.session.update(&mut self.vcx, f);
        self.vcx.run_until_parked();
    }

    fn show(&mut self, project_id: &str) {
        self.act(|s, cx| s.open_project_settings(project_id.to_owned(), cx));
    }

    fn draft(&mut self) -> ProjectSettingsDraft {
        let id = self.session.entity_id();
        self.session
            .update(&mut self.vcx, |_, cx| draft_for_session(id, cx))
    }

    fn edit(&mut self, f: impl FnOnce(&mut ProjectSettingsDraft)) {
        let id = self.session.entity_id();
        self.act(|_, cx| {
            mutate_draft(id, cx, f);
            cx.notify();
        });
    }

    fn rename(&mut self, name: &str) {
        self.edit(|d| d.name = name.to_owned());
    }

    fn shown_revision(&self) -> u64 {
        self.session.read_with(&self.vcx, |s, _| {
            let project = s.project_by_id(PROJECT_ATLAS).expect("known");
            project.r#ref.map_or(0, |r| r.revision)
        })
    }

    /// The first save, settled before the window reads the project again.
    fn save_unseen(&mut self) {
        let before = self.shown_revision();
        self.save();
        assert_eq!(self.shown_revision(), before, "the snapshot is still old");
    }

    fn save(&mut self) {
        self.act(save_project_settings);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut pass = 0u32;
        loop {
            if !self.draft().saving {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the save"
            );
            self.rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                if pass >= 32 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            });
            self.vcx.run_until_parked();
            pass = pass.saturating_add(1);
        }
    }

    /// Brings the window up to date with the host.
    fn deliver(&mut self) {
        self.rt
            .block_on(self.store.refresh_projects())
            .expect("projects");
        self.vcx.run_until_parked();
        for _ in 0..20 {
            self.rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            self.vcx.run_until_parked();
        }
    }

    fn change_elsewhere(&mut self, revision: u64) {
        let favicon = Some("public/favicon.svg".to_owned());
        let rpc = self.elsewhere.update_project(
            PROJECT_ATLAS,
            None,
            None,
            false,
            None,
            favicon,
            false,
            vec![],
            Some(revision),
        );
        self.rt.block_on(rpc).expect("the other change");
    }

    fn host(&self) -> (String, String, u64) {
        let listed = self
            .rt
            .block_on(self.elsewhere.refresh_projects())
            .expect("projects");
        let named = |p: &&akort_client::v1::Project| {
            p.r#ref.as_ref().is_some_and(|r| r.id == PROJECT_ATLAS)
        };
        let project = listed.rows.iter().find(named).expect("listed").clone();
        let favicon = project.settings.unwrap_or_default().favicon_path;
        (
            project.name,
            favicon,
            project.r#ref.map_or(0, |r| r.revision),
        )
    }

    fn stale(&mut self) -> bool {
        self.vcx.debug_bounds(STALE).is_some()
    }
}

#[gpui::test]
fn a_second_edit_before_the_snapshot_arrives_can_be_saved(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let first = page.shown_revision();
    page.rename("Harbor");
    page.save_unseen();
    let draft = page.draft();
    assert_eq!(draft.error, None);
    assert_eq!(
        (draft.base_revision, draft.last_seen_revision),
        (first + 1, first + 1)
    );

    page.rename("Harbor two");
    assert!(!page.stale(), "the old snapshot is not a change");
    page.deliver();
    assert_eq!(page.shown_revision(), first + 1);
    assert!(!page.stale(), "our own save is not a change");
    assert_eq!(page.draft().name, "Harbor two");

    page.save();
    assert_eq!(page.draft().error, None);
    page.rename("Harbor three");
    page.save();
    assert_eq!(page.draft().error, None);
    page.deliver();
    assert_eq!(page.host().0, "Harbor three");
    assert!(!page.draft().is_unsaved() && !page.stale());
}

#[gpui::test]
fn a_folder_left_in_the_fields_does_not_make_our_save_foreign(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.edit(|d| {
        d.name = "Harbor".to_owned();
        d.new_folder_path = "/work/half-typed".to_owned();
    });
    page.save_unseen();
    page.deliver();
    assert!(!page.stale());
    assert_eq!(page.draft().new_folder_path, "/work/half-typed");

    page.rename("Harbor two");
    page.save();
    assert_eq!(page.draft().error, None);
    assert_eq!(page.host().0, "Harbor two");
}

#[gpui::test]
fn a_foreign_change_after_our_save_is_reported_and_kept(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let first = page.shown_revision();
    page.rename("Harbor");
    page.save_unseen();
    page.rename("Harbor two");
    page.change_elsewhere(first + 1);
    page.deliver();
    assert_eq!(page.shown_revision(), first + 2);
    assert!(page.stale());
    assert_eq!(page.draft().base_revision, first + 1);

    page.act(save_project_settings);
    page.deliver();
    let draft = page.draft();
    assert!(!draft.saving && draft.error.is_some());
    assert_eq!(draft.name, "Harbor two", "the edit is kept");
    let theirs = ("Harbor".to_owned(), "public/favicon.svg".to_owned());
    let (name, favicon, revision) = page.host();
    assert_eq!(((name, favicon), revision), (theirs, first + 2));
}

#[gpui::test]
fn a_foreign_change_the_window_has_not_seen_is_not_overwritten(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    let first = page.shown_revision();
    page.rename("Harbor");
    page.save_unseen();
    page.change_elsewhere(first + 1);
    page.edit(|d| d.favicon_path = "brand/logo.svg".to_owned());
    page.save();
    assert!(page.draft().error.is_some());
    assert_eq!(page.host().1, "public/favicon.svg");
}

#[gpui::test]
fn discarding_or_leaving_returns_to_our_save_not_the_old_snapshot(cx: &mut TestAppContext) {
    let mut page = Page::open(cx);
    page.rename("Harbor");
    page.save_unseen();
    page.rename("Harbor two");
    page.act(discard_project_draft);
    assert_eq!(page.draft().name, "Harbor");
    page.show(PROJECT_BEACON);
    page.show(PROJECT_ATLAS);
    assert_eq!(page.draft().name, "Harbor");

    page.rename("Harbor three");
    page.deliver();
    assert!(!page.stale());
    page.save();
    assert_eq!(page.draft().error, None);
    assert_eq!(page.host().0, "Harbor three");
}
