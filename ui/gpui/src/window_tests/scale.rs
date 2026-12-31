//! A main window over a snapshot of any size, driven the way the store drives the app.

use akort_client::StoreSnapshot;
use gpui::{Context, Entity, TestAppContext, VisualTestContext, px, size};

use crate::RootView;
use akort_ui_kit::scale_counters::{self, Counts, REGIONS, Region};
use akort_ui_kit::shortcuts::register_keybindings;
use akort_ui_session::session::DesktopSession;
use akort_ui_session::test_support::scale::{Scale, ScaleSession};

/// The render counts of a step that drew each of `regions` once and no other.
pub(crate) fn once(regions: &[Region]) -> [usize; REGIONS] {
    let mut renders = [0; REGIONS];
    for region in regions {
        renders[*region as usize] += 1;
    }
    renders
}

/// A real `RootView` window on a generated snapshot, with thread 0 open.
pub(crate) struct ScaleApp {
    pub(crate) scale: Scale,
    pub(crate) session: Entity<DesktopSession>,
    pub(crate) root: Entity<RootView>,
    pub(crate) vcx: VisualTestContext,
}

impl ScaleApp {
    /// Opens the window and draws it; the counts hold the first frame.
    pub(crate) fn open(scale: Scale, cx: &mut TestAppContext) -> Self {
        cx.update(register_keybindings);
        let session = ScaleSession::open(scale, cx).session;
        scale_counters::take();
        let handle = cx.open_window(size(px(1512.0), px(960.0)), {
            let session = session.clone();
            move |window, cx| RootView::new(session, window, cx)
        });
        let root = handle.root(cx).expect("window has its root view");
        let vcx = VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();
        Self {
            scale,
            session,
            root,
            vcx,
        }
    }

    /// Publishes the next revision after `edit`, as the store listener does, and draws the result.
    pub(crate) fn publish(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.act(|session, cx| session.publish_edit_for_test(edit, cx));
    }

    /// Runs a session action and draws the result.
    pub(crate) fn act(
        &mut self,
        action: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>),
    ) {
        self.session.update(&mut self.vcx, action);
        self.vcx.run_until_parked();
    }

    pub(crate) fn window_id(&mut self) -> gpui::WindowId {
        self.vcx
            .update(|window, _| window.window_handle().window_id())
    }

    /// Work done since the last call.
    pub(crate) fn take_counts(&mut self) -> Counts {
        self.vcx.run_until_parked();
        scale_counters::take()
    }
}
