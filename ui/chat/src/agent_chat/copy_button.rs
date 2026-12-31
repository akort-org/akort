//! The button that copies a message, a block of code or a diff.

use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{App, ClipboardItem, ElementId, IntoElement, SharedString, Task, Window, div, px};

use crate::chat_view::ReplySource;
use akort_ui_kit::theme::{self, radius};

const COPIED_FOR: Duration = Duration::from_secs(2);

type LookUp = Rc<dyn Fn(&App) -> Option<ReplySource>>;

enum CopiedText {
    Fixed(SharedString),
    /// Put together from several rows, so only for a click.
    LookedUp(LookUp),
}

#[derive(IntoElement)]
pub(crate) struct CopyButton {
    /// Names the button, also in tests.
    id: SharedString,
    text: CopiedText,
    bump: f32,
}

impl CopyButton {
    pub(crate) fn new(id: impl Into<SharedString>, text: SharedString, bump: f32) -> Self {
        Self {
            id: id.into(),
            text: CopiedText::Fixed(text),
            bump,
        }
    }

    /// Copies what `look_up` finds at the time of the click.
    pub(crate) fn looking_up(
        id: impl Into<SharedString>,
        look_up: impl Fn(&App) -> Option<ReplySource> + 'static,
        bump: f32,
    ) -> Self {
        Self {
            id: id.into(),
            text: CopiedText::LookedUp(Rc::new(look_up)),
            bump,
        }
    }
}

impl CopiedText {
    fn copy(&self, id: &str, cx: &mut App) -> &'static str {
        let source = match self {
            Self::Fixed(text) => ReplySource {
                text: text.to_string(),
                is_whole: true,
            },
            Self::LookedUp(look_up) => {
                let Some(source) = look_up(cx) else {
                    tracing::error!(code = "chat_copy_source_missing", id, "nothing was copied");
                    return "Couldn't copy";
                };
                source
            }
        };
        cx.write_to_clipboard(ClipboardItem::new_string(source.text));
        if source.is_whole {
            return "Copied";
        }
        tracing::warn!(
            code = "chat_reply_copied_in_part",
            id,
            "the start of the copied reply is not loaded"
        );
        "Copied the loaded part"
    }
}

#[derive(Default)]
struct Copied {
    notice: Option<&'static str>,
    /// A new click replaces it, so that the notice stays its full time.
    hide: Option<Task<()>>,
}

impl Copied {
    fn show(&mut self, notice: &'static str, cx: &mut Context<Self>) {
        self.notice = Some(notice);
        self.hide = Some(cx.spawn(async move |copied, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            let _ = copied.update(cx, |copied, cx| {
                copied.notice = None;
                cx.notify();
            });
        }));
        cx.notify();
    }
}

impl RenderOnce for CopyButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { id, text, bump } = self;
        let state_id = ElementId::Name(format!("{id}-state").into());
        let copied = window.use_keyed_state(state_id, cx, |_, _| Copied::default());
        let label = copied.read(cx).notice.unwrap_or("Copy");
        let selector = format!("{id}:{label}");
        let name = id.clone();
        div()
            .id(id)
            .debug_selector(|| selector)
            .flex()
            .flex_none()
            .items_center()
            .h(px(20.0))
            .px(px(6.0))
            .rounded(px(radius::CHIP))
            .font_family(theme::FONT_SANS)
            .text_size(px(theme::size::CHROME_SMALL + bump))
            .line_height(px(16.0 + bump))
            .text_color(theme::TERTIARY)
            .cursor_pointer()
            .hover(|style| style.bg(theme::SURFACE_ACTIVE).text_color(theme::INK))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let notice = text.copy(&name, cx);
                copied.update(cx, |copied, cx| copied.show(notice, cx));
            })
            .child(label)
    }
}
