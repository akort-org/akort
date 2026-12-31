//! Opens a pop-out in its own OS window; the session decides whether one is due.

use gpui::{
    AppContext as _, Bounds, Context, TitlebarOptions, Window, WindowBounds, WindowOptions, px,
    size,
};

use akort_ui_session::session::{DesktopSession, Failure, WindowKey, WindowSlot};

use super::PopoutView;

/// Opens the window of `key`, whose registry slot is already `Opening`, and settles that slot.
pub fn open_popout_window(
    session: &mut DesktopSession,
    key: WindowKey,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    let title = session.popout_title(&key);
    let bounds = Bounds::centered(
        window.display(cx).map(|d| d.id()),
        size(px(1100.0), px(820.0)),
        cx,
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        app_id: Some("akort".to_owned()),
        ..Default::default()
    };
    let session = cx.entity();
    let view_key = key.clone();
    let task = cx.open_window(options, move |window, cx| {
        cx.new(|cx| PopoutView::new(session, view_key, window, cx))
    });
    cx.spawn(async move |this, cx| {
        let result = task.await;
        this.update(cx, |session, cx| {
            match result {
                Ok(handle) => {
                    session
                        .window_registry
                        .insert(key, WindowSlot::Open(handle.into()));
                }
                Err(error) => {
                    session.window_registry.remove(&key);
                    session
                        .report_failure(Failure::action(format!("open window: {error}"), None), cx);
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}
