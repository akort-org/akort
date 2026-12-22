//! Where a conversation is scrolled to, and the pill that jumps to its end.

use super::*;

#[derive(Default)]
pub(crate) struct ThreadScrollEntry {
    pub(crate) handle: ScrollHandle,
    /// Set by the jump pill until the next sync, because the offset only moves at layout.
    pub(crate) jump_to_end: bool,
    pub(crate) last_item_count: usize,
    pub(crate) unread_count: usize,
}

#[derive(Default)]
pub(crate) struct TranscriptScrollState {
    pub(super) entries: HashMap<String, ThreadScrollEntry>,
}

impl Global for TranscriptScrollState {}

/// Distance from the end that still counts as the end; any more is a scroll away from it.
const TAIL_TOLERANCE: f32 = 1.0;

impl ThreadScrollEntry {
    fn is_at_end(&self) -> bool {
        let from_end = f32::from(self.handle.max_offset().y + self.handle.offset().y);
        self.jump_to_end || from_end <= TAIL_TOLERANCE
    }
}

/// Items added since the last sync while the reader is away from the end; the window must keep them all.
pub(super) fn items_added_while_reading(key: &str, item_count: usize, cx: &App) -> usize {
    cx.try_global::<TranscriptScrollState>()
        .and_then(|state| state.entries.get(key))
        .filter(|entry| !entry.is_at_end())
        .map_or(0, |entry| item_count.saturating_sub(entry.last_item_count))
}

/// Pins the next layout to the end unless the reader scrolled away or `jump_to` names a child to show.
pub(crate) fn sync_transcript_scroll(
    key: &str,
    item_count: usize,
    jump_to: Option<usize>,
    cx: &mut App,
) -> (ScrollHandle, bool, usize) {
    let state = cx.default_global::<TranscriptScrollState>();
    let entry = state.entries.entry(key.to_owned()).or_default();
    let max_h = f32::from(entry.handle.max_offset().y);
    let at_end = entry.is_at_end();
    entry.jump_to_end = false;
    if let Some(child_ix) = jump_to {
        entry.handle.scroll_to_item(child_ix);
    }
    let pinned = at_end && jump_to.is_none();
    if pinned {
        entry.handle.scroll_to_bottom();
        entry.unread_count = 0;
    } else {
        entry.unread_count += item_count.saturating_sub(entry.last_item_count);
    }
    entry.last_item_count = item_count;
    (
        entry.handle.clone(),
        !pinned && max_h > 0.0,
        entry.unread_count,
    )
}

pub(crate) fn jump_transcript_to_bottom(key: &str, cx: &mut App) {
    let state = cx.default_global::<TranscriptScrollState>();
    let entry = state.entries.entry(key.to_owned()).or_default();
    entry.jump_to_end = true;
}

pub(crate) fn render_new_messages_pill(
    scroll_key: &str,
    unread_count: usize,
    bump: f32,
    on_jump: impl Fn(&mut App) + 'static,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let label = if unread_count > 0 {
        format!("{unread_count} new")
    } else {
        "New messages".to_owned()
    };
    div()
        .id(SharedString::from(format!("jump-bottom-{scroll_key}")))
        .debug_selector(|| "jump-to-latest-message".to_owned())
        .absolute()
        .bottom(px(12.0))
        .right(px(16.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .h(px(26.0))
        .px(px(10.0))
        .rounded_full()
        .bg(theme::MENU)
        .border_1()
        .border_color(theme::LIP)
        .shadow_md()
        .hover(|s| s.bg(theme::PALETTE).border_color(theme::HOVER_EDGE))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .cursor_pointer()
        .child(components::icon("arrow-down", 12.0, theme::MUTED))
        .child(label)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            on_jump(cx);
            cx.notify();
        }))
        .into_any_element()
}
