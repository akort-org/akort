use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Div, Entity, EntityId, FontWeight, Global, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use super::row_height::RowRef;
use crate::chat_view::registry;
use crate::chat_view::{ChatView, cancel_searches};
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::repaint;
use akort_ui_kit::text_input::{TextInput, TextInputConfig};
use akort_ui_kit::theme::{self, Token, radius};
use akort_ui_session::composer::citations::clamp_comment;

pub use akort_ui_session::composer::citations::{
    ComposerCitationsState, DraftCitation, ThreadDraftCitations,
    snapshot_proto_citations_for_thread,
};

pub(super) const HIGHLIGHT_DURATION: Duration = Duration::from_secs(2);
const CHIP_SNIPPET_CHARS: usize = 72;
const CARD_SNIPPET_CHARS: usize = 110;

/// The highlight has a border and padding, so the row changes height with it.
fn highlight_changed(cx: &mut App) {
    let ui = cx.try_global::<TranscriptCitationUiState>();
    let highlighted = ui.and_then(|ui| ui.highlighted_item.as_ref());
    if let Some(row) = highlighted.map(|(thread, item, _)| RowRef::new(thread, item)) {
        row.height_changed(cx);
    }
}

pub fn schedule_highlight_expiry_refresh(cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(HIGHLIGHT_DURATION + Duration::from_millis(25))
            .await;
        cx.update(highlight_changed);
    })
    .detach();
}

/// Redraws the surfaces that show `thread_id`, or the Coordinator of `window` when it shows no messages.
fn redraw_thread(thread_id: &str, window: &mut Window, cx: &mut App) {
    if !registry::is_shown(thread_id, cx) {
        return repaint::chat(window, cx);
    }
    for view in registry::views_of(thread_id, cx) {
        view.update(cx, |_, cx| cx.notify());
    }
}

/// Where a quote begins: a message, and the byte in its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotedPlace {
    pub item: String,
    pub offset: usize,
}

#[derive(Default)]
pub struct TranscriptCitationUiState {
    pub expanded_cards: HashSet<(String, String)>,
    pub pending_jump: Option<(String, QuotedPlace)>,
    /// The conversation that was clicked; without one, the first of the thread to draw jumps.
    jumps_in: Option<EntityId>,
    pub highlighted_item: Option<(String, String, Instant)>,
}

impl Global for TranscriptCitationUiState {}

impl TranscriptCitationUiState {
    pub fn toggle_expanded(&mut self, item_id: &str, citation_id: &str) {
        let key = (item_id.to_owned(), citation_id.to_owned());
        if !self.expanded_cards.remove(&key) {
            self.expanded_cards.insert(key);
        }
    }

    pub fn is_expanded(&self, item_id: &str, citation_id: &str) -> bool {
        self.expanded_cards
            .contains(&(item_id.to_owned(), citation_id.to_owned()))
    }

    /// The conversation that jumps finds the row that shows the place, and highlights it.
    pub fn request_jump(&mut self, thread_id: &str, source_item_id: &str, offset: usize) {
        let place = QuotedPlace {
            item: source_item_id.to_owned(),
            offset,
        };
        self.highlighted_item = None;
        self.pending_jump = Some((thread_id.to_owned(), place));
        self.jumps_in = None;
    }

    /// The jump that waits for the conversation `view` of `thread_id`.
    pub(crate) fn take_jump_of(&mut self, thread_id: &str, view: EntityId) -> Option<QuotedPlace> {
        let is_here = self.jumps_in.is_none_or(|clicked| clicked == view);
        is_here.then(|| self.take_pending_jump(thread_id)).flatten()
    }

    pub fn take_pending_jump(&mut self, thread_id: &str) -> Option<QuotedPlace> {
        let hit = self
            .pending_jump
            .as_ref()
            .is_some_and(|(t, _)| t == thread_id);
        hit.then(|| self.pending_jump.take().map(|(_, place)| place))
            .flatten()
    }

    pub fn mark_highlighted(&mut self, thread_id: &str, item_id: &str) {
        self.highlighted_item = Some((
            thread_id.to_owned(),
            item_id.to_owned(),
            Instant::now() + HIGHLIGHT_DURATION,
        ));
    }

    pub fn is_highlighted(&self, thread_id: &str, item_id: &str) -> bool {
        self.highlighted_item
            .as_ref()
            .is_some_and(|(t, i, exp)| t == thread_id && i == item_id && Instant::now() < *exp)
    }
}

fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", flat[..cut].trim_end()),
        None => flat,
    }
}

fn eid(prefix: &str, a: &str, b: &str) -> SharedString {
    format!("{prefix}-{a}-{b}").into()
}

fn txt(color: Token, s: impl Into<SharedString>) -> Div {
    components::text(theme::size::CHROME_SMALL, color, s)
}

fn vcol(gap: f32) -> Div {
    div().flex().flex_col().gap(px(gap))
}

fn hrow(gap: f32) -> Div {
    div().flex().flex_row().items_center().gap(px(gap))
}

fn card(left: impl IntoElement, right: impl IntoElement, body: impl IntoElement) -> Div {
    vcol(4.0)
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(radius::INPUT))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(hrow(6.0).justify_between().child(left).child(right))
        .child(body)
}

fn ensure_input(tid: &str, idx: usize, cx: &mut App) -> (String, String, Entity<TextInput>) {
    let it = &cx
        .global::<ComposerCitationsState>()
        .citations_for_thread(tid)[idx];
    let (id, quoted, init) = (it.id.clone(), it.quoted_text.clone(), it.comment.clone());
    let entity = if let Some(e) = it.comment_input.clone() {
        let t = clamp_comment(e.read(cx).text());
        if let Some(s) = cx.global_mut::<ComposerCitationsState>().item_mut(tid, idx) {
            s.comment = t;
        }
        e
    } else {
        let cfg = TextInputConfig {
            font_size: theme::size::CHROME_SMALL,
            line_height: 17.0,
            ..TextInputConfig::single_line("Add comment...")
        };
        let e = cx.new(|cx| {
            let mut ti = TextInput::new(cfg, cx);
            if !init.is_empty() {
                ti.set_text(init, cx);
            }
            ti
        });
        if let Some(s) = cx.global_mut::<ComposerCitationsState>().item_mut(tid, idx) {
            s.comment_input = Some(e.clone());
        }
        e
    };
    (id, quoted, entity)
}

pub fn render_composer_citation_strip_for_app(thread_id: &str, cx: &mut App) -> Option<Div> {
    let n = cx
        .try_global::<ComposerCitationsState>()
        .map_or(0, |s| s.citations_for_thread(thread_id).len());
    if n == 0 {
        return None;
    }
    let chips: Vec<_> = (0..n).map(|i| ensure_input(thread_id, i, cx)).collect();
    let mut strip = vcol(6.0).w_full();
    for (cid, quoted, input) in chips {
        let (tid, rm_id) = (thread_id.to_owned(), cid.clone());
        let snip = format!("“{}”", truncate_snippet(&quoted, CHIP_SNIPPET_CHARS));
        let title = hrow(6.0)
            .min_w_0()
            .flex_1()
            .child(components::icon("quote", 12.0, theme::WAITING_DOT))
            .child(txt(theme::MUTED, snip).truncate());
        let rm = hrow(0.0)
            .id(eid("citation-rm", thread_id, &cid))
            .justify_center()
            .size(px(18.0))
            .rounded(px(radius::CHIP))
            .cursor_pointer()
            .hover(|s| s.bg(theme::SURFACE_ACTIVE))
            .on_click(move |_, window, cx| {
                if cx.has_global::<ComposerCitationsState>() {
                    cx.global_mut::<ComposerCitationsState>()
                        .remove_citation(&tid, &rm_id);
                }
                redraw_thread(&tid, window, cx);
            })
            .child(components::icon("x", 11.0, theme::MUTED));
        let input_box = div()
            .w_full()
            .px(px(7.0))
            .py(px(3.0))
            .rounded(px(radius::BTN))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::LINE)
            .child(input);
        strip = strip.child(card(title, rm, input_box));
    }
    Some(strip)
}

pub(crate) fn render_message_citations(
    thread_id: &str,
    item_id: &str,
    citations: &[v1::MessageCitation],
    view: &Entity<ChatView>,
    cx: &App,
) -> Option<Div> {
    if citations.is_empty() {
        return None;
    }
    let mut stack = vcol(6.0).w_full().mb(px(6.0));
    for c in citations {
        let exp = cx
            .try_global::<TranscriptCitationUiState>()
            .is_some_and(|s| s.is_expanded(item_id, &c.id));
        let (ti, tc, jt, js) = (
            item_id.to_owned(),
            c.id.clone(),
            thread_id.to_owned(),
            c.source_item_id.clone(),
        );
        let toggle_thread = thread_id.to_owned();
        let offset = c.start_offset as usize;
        let view = view.clone();
        let body = if exp {
            c.quoted_text.clone()
        } else {
            truncate_snippet(&c.quoted_text, CARD_SNIPPET_CHARS)
        };
        let chevron = if exp { "chevron-down" } else { "chevron-right" };
        let toggle = hrow(5.0)
            .id(eid("citation-toggle", item_id, &c.id))
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                cx.default_global::<TranscriptCitationUiState>()
                    .toggle_expanded(&ti, &tc);
                RowRef::new(&toggle_thread, &ti).height_changed(cx);
            })
            .child(components::icon(chevron, 11.0, theme::TERTIARY))
            .child(components::icon("quote", 12.0, theme::WAITING_DOT))
            .child(txt(theme::MUTED, "Quote"));
        let jump = components::pill_chip("Jump to source", false)
            .id(eid("citation-jump", item_id, &c.id))
            .debug_selector(|| format!("citation-jump-{item_id}"))
            .h(px(20.0))
            .px(px(7.0))
            .gap(px(4.0))
            .cursor_pointer()
            .text_size(px(theme::size::TRAY_LABEL))
            .font_weight(FontWeight::MEDIUM)
            .on_click(move |_, _, cx| {
                highlight_changed(cx);
                cancel_searches(cx);
                let ui = cx.default_global::<TranscriptCitationUiState>();
                ui.request_jump(&jt, &js, offset);
                ui.jumps_in = Some(view.entity_id());
                view.update(cx, |_, cx| cx.notify());
            })
            .child(components::icon("arrow-up-right", 11.0, theme::MUTED));
        let quote = div()
            .pl(px(8.0))
            .border_l(px(2.0))
            .border_color(theme::HOVER_EDGE)
            .child(txt(theme::MUTED, body));
        let mut el = card(toggle, jump, quote);
        if !c.comment.trim().is_empty() {
            el = el.child(txt(theme::BODY, c.comment.clone()));
        }
        stack = stack.child(el);
    }
    Some(stack)
}

#[cfg(test)]
#[path = "citations_tests.rs"]
mod tests;
