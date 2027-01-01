//! What the window shows until the session is there, or why there is none.

use std::cell::Cell;
use std::rc::Rc;

use akort_gpui::components::{heading, metadata, primary_button};
use akort_gpui::theme;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyWindowHandle, App, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, div, px,
};

use super::{Ready, Stop};

const LOADING: &str = "Starting Akort…";
const MESSAGE_WIDTH: f32 = 520.0;

/// Owns the start-up, so it ends with the window and nothing arrives for a closed one.
pub struct StartupView {
    failure: Option<SharedString>,
    /// `None` once the window is asked to close: what the start-up already has to say is not heard then.
    startup: Option<Task<()>>,
}

impl StartupView {
    /// `open` gets the window with what `startup` made ready; a failure stays in it if it `has_reader`, and any other stop closes it.
    pub fn new(
        startup: impl Future<Output = Result<Ready, Stop>> + 'static,
        open: impl FnOnce(AnyWindowHandle, Ready, &mut App) + 'static,
        has_reader: bool,
        exit: Rc<Cell<u8>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let closing = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            // After the swap this view is gone, and there is nothing to end.
            closing.update(cx, |view, _| view.startup = None).ok();
            true
        });
        let window = window.window_handle();
        let startup = cx.spawn(async move |view, cx| {
            let stop = match startup.await {
                Ok(ready) => return cx.update(|cx| open(window, ready, cx)),
                Err(stop) => stop,
            };
            exit.set(stop.conclude());
            let ended = window.update(cx, |_, window, cx| match stop {
                Stop::Failed(message) if has_reader => view.update(cx, |view, cx| {
                    view.failure = Some(message.into());
                    cx.notify();
                }),
                Stop::Failed(_) | Stop::Quit => {
                    window.remove_window();
                    Ok(())
                }
            });
            if let Err(error) = ended.flatten() {
                tracing::error!(code = "desktop_stop_not_shown", %error);
            }
        });
        Self {
            failure: None,
            startup: Some(startup),
        }
    }

    pub fn message(&self) -> SharedString {
        self.failure.clone().unwrap_or_else(|| LOADING.into())
    }
}

impl Render for StartupView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let has_failed = self.failure.is_some();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.0))
            .p(px(24.0))
            .bg(theme::BG)
            .when(has_failed, |page| {
                page.child(heading(theme::size::HEADING, "Akort could not start"))
            })
            .child(
                metadata(theme::size::CHROME, self.message())
                    .debug_selector(|| "startup-message".to_owned())
                    .max_w(px(MESSAGE_WIDTH))
                    .text_center(),
            )
            .when(has_failed, |page| {
                page.child(
                    primary_button("startup-quit", "Quit")
                        .debug_selector(|| "startup-quit".to_owned())
                        .on_click(|_, window, _| window.remove_window()),
                )
            })
    }
}
