//! A main window over a snapshot of any size, driven the way the store drives the app.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{Context, Entity, TestAppContext, VisualTestContext, px, size};

use crate::RootView;
use crate::scale_counters::{self, Counts};
use crate::session::DesktopSession;
use crate::session::test_support::COORDINATOR_TRANSCRIPT;
use crate::shortcuts::register_keybindings;
use crate::test_support::scale::{Scale, mission_id, thread_id};
use crate::test_support::test_session;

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
        let session = test_session(cx, true);
        session.update(cx, |session, cx| {
            session.detach_store_feed();
            session.active_mission_id = mission_id(0);
            session.composer_draft.clear();
            session.projects_loaded = true;
            session.assume_transcript_interest(COORDINATOR_TRANSCRIPT, &thread_id(0));
            session.receive_store_snapshot(Arc::new(scale.snapshot()), cx);
        });
        cx.run_until_parked();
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
        self.act(|session, cx| {
            let mut next = (*session.snapshot).clone();
            next.revision += 1;
            edit(&mut next);
            session.receive_store_snapshot(Arc::new(next), cx);
        });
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
