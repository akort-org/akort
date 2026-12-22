use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use akort_proto::{MAX_CITATION_COMMENT_BYTES, MAX_CITATIONS_PER_MESSAGE};
use gpui::{
    App, AppContext as _, Div, Entity, FontWeight, Global, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use super::row_height::RowRef;
use crate::components;
use crate::text_input::{TextInput, TextInputConfig, clamp_utf8_boundary};
use crate::theme::{self, Token, radius};
use crate::v1;

const HIGHLIGHT_DURATION: Duration = Duration::from_secs(2);
const CHIP_SNIPPET_CHARS: usize = 72;
const CARD_SNIPPET_CHARS: usize = 110;

#[derive(Clone)]
pub struct DraftCitation {
    pub id: String,
    pub source_item_id: String,
    pub quoted_text: String,
    pub comment: String,
    pub start_offset: u32,
    pub end_offset: u32,
    pub prefix: String,
    pub suffix: String,
    pub comment_input: Option<Entity<TextInput>>,
}

impl DraftCitation {
    fn to_proto(&self, comment: &str) -> v1::MessageCitation {
        v1::MessageCitation {
            id: self.id.clone(),
            source_item_id: self.source_item_id.clone(),
            quoted_text: self.quoted_text.clone(),
            comment: clamp_comment(comment),
            start_offset: self.start_offset,
            end_offset: self.end_offset,
            prefix: self.prefix.clone(),
            suffix: self.suffix.clone(),
        }
    }

    fn current_proto(&self, cx: &App) -> v1::MessageCitation {
        let live = self.comment_input.as_ref().map(|e| e.read(cx).text());
        self.to_proto(live.unwrap_or(&self.comment))
    }
}

fn citations_equal(a: &v1::MessageCitation, b: &v1::MessageCitation) -> bool {
    a.id == b.id
        && a.source_item_id == b.source_item_id
        && a.quoted_text == b.quoted_text
        && a.comment == b.comment
        && a.start_offset == b.start_offset
        && a.end_offset == b.end_offset
        && a.prefix == b.prefix
        && a.suffix == b.suffix
}

pub struct ThreadDraftCitations {
    pub next_seq: u32,
    pub items: Vec<DraftCitation>,
}

impl Default for ThreadDraftCitations {
    fn default() -> Self {
        Self {
            next_seq: 1,
            items: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct ComposerCitationsState {
    pub by_thread: HashMap<String, ThreadDraftCitations>,
}

impl Global for ComposerCitationsState {}

impl ComposerCitationsState {
    pub fn attach_citation(&mut self, thread_id: &str, c: v1::MessageCitation) -> Option<String> {
        let entry = self.by_thread.entry(thread_id.to_owned()).or_default();
        if entry.items.len() >= MAX_CITATIONS_PER_MESSAGE {
            return None;
        }
        let id = format!("assistant-quote-{}", entry.next_seq);
        entry.next_seq = entry.next_seq.saturating_add(1);
        entry.items.push(DraftCitation {
            id: id.clone(),
            source_item_id: c.source_item_id,
            quoted_text: c.quoted_text,
            comment: clamp_comment(&c.comment),
            start_offset: c.start_offset,
            end_offset: c.end_offset,
            prefix: c.prefix,
            suffix: c.suffix,
            comment_input: None,
        });
        Some(id)
    }

    pub fn remove_citation(&mut self, thread_id: &str, citation_id: &str) -> bool {
        self.by_thread.get_mut(thread_id).is_some_and(|e| {
            let n = e.items.len();
            e.items.retain(|i| i.id != citation_id);
            e.items.len() != n
        })
    }

    pub fn set_comment(&mut self, thread_id: &str, citation_id: &str, comment: String) -> bool {
        self.by_thread
            .get_mut(thread_id)
            .and_then(|e| e.items.iter_mut().find(|i| i.id == citation_id))
            .is_some_and(|i| {
                i.comment = clamp_comment(&comment);
                true
            })
    }

    pub fn take_proto_citations(&mut self, thread_id: &str) -> Vec<v1::MessageCitation> {
        self.by_thread.remove(thread_id).map_or_else(Vec::new, |e| {
            e.items
                .into_iter()
                .map(|i| i.to_proto(&i.comment))
                .collect()
        })
    }

    pub fn clear_thread(&mut self, thread_id: &str) {
        self.by_thread.remove(thread_id);
    }

    pub fn citations_for_thread(&self, thread_id: &str) -> &[DraftCitation] {
        self.by_thread
            .get(thread_id)
            .map_or(&[], |e| e.items.as_slice())
    }

    fn item_mut(&mut self, thread_id: &str, idx: usize) -> Option<&mut DraftCitation> {
        self.by_thread.get_mut(thread_id)?.items.get_mut(idx)
    }
}

pub fn snapshot_proto_citations_for_thread(thread_id: &str, cx: &App) -> Vec<v1::MessageCitation> {
    let Some(state) = cx.try_global::<ComposerCitationsState>() else {
        return Vec::new();
    };
    state
        .citations_for_thread(thread_id)
        .iter()
        .map(|i| i.current_proto(cx))
        .collect()
}

pub fn remove_matching_citations(thread_id: &str, submitted: &[v1::MessageCitation], cx: &mut App) {
    if submitted.is_empty() || !cx.has_global::<ComposerCitationsState>() {
        return;
    }
    let keep: Vec<bool> = cx
        .global::<ComposerCitationsState>()
        .citations_for_thread(thread_id)
        .iter()
        .map(|draft| {
            let live = draft.current_proto(cx);
            !submitted.iter().any(|sent| citations_equal(&live, sent))
        })
        .collect();
    if let Some(e) = cx
        .global_mut::<ComposerCitationsState>()
        .by_thread
        .get_mut(thread_id)
    {
        let mut iter = keep.into_iter();
        e.items.retain(|_| iter.next().unwrap_or(true));
    }
}

pub fn take_proto_citations_for_thread(thread_id: &str, cx: &mut App) -> Vec<v1::MessageCitation> {
    let protos = snapshot_proto_citations_for_thread(thread_id, cx);
    remove_matching_citations(thread_id, &protos, cx);
    protos
}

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
        cx.update(|cx| {
            highlight_changed(cx);
            cx.refresh_windows();
        });
    })
    .detach();
}

#[derive(Default)]
pub struct TranscriptCitationUiState {
    pub expanded_cards: HashSet<(String, String)>,
    pub pending_jump: Option<(String, String)>,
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

    pub fn request_jump(&mut self, thread_id: &str, source_item_id: &str) {
        let (t, s) = (thread_id.to_owned(), source_item_id.to_owned());
        self.highlighted_item = Some((t.clone(), s.clone(), Instant::now() + HIGHLIGHT_DURATION));
        self.pending_jump = Some((t, s));
    }

    pub fn take_pending_jump(&mut self, thread_id: &str) -> Option<String> {
        let hit = self
            .pending_jump
            .as_ref()
            .is_some_and(|(t, _)| t == thread_id);
        hit.then(|| self.pending_jump.take().map(|(_, id)| id))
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

fn clamp_comment(comment: &str) -> String {
    comment[..clamp_utf8_boundary(comment, MAX_CITATION_COMMENT_BYTES)].to_owned()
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

pub fn render_composer_citation_strip(
    thread_id: &str,
    _window: &mut Window,
    cx: &mut App,
) -> Option<Div> {
    render_composer_citation_strip_for_app(thread_id, cx)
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
            .on_click(move |_, w, cx| {
                if cx.has_global::<ComposerCitationsState>() {
                    cx.global_mut::<ComposerCitationsState>()
                        .remove_citation(&tid, &rm_id);
                }
                w.refresh();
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

pub fn render_message_citations(
    thread_id: &str,
    item_id: &str,
    citations: &[v1::MessageCitation],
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
        let body = if exp {
            c.quoted_text.clone()
        } else {
            truncate_snippet(&c.quoted_text, CARD_SNIPPET_CHARS)
        };
        let chevron = if exp { "chevron-down" } else { "chevron-right" };
        let toggle = hrow(5.0)
            .id(eid("citation-toggle", item_id, &c.id))
            .cursor_pointer()
            .on_click(move |_, w, cx| {
                cx.default_global::<TranscriptCitationUiState>()
                    .toggle_expanded(&ti, &tc);
                RowRef::new(&toggle_thread, &ti).height_changed(cx);
                w.refresh();
            })
            .child(components::icon(chevron, 11.0, theme::TERTIARY))
            .child(components::icon("quote", 12.0, theme::WAITING_DOT))
            .child(txt(theme::MUTED, "Quote"));
        let jump = components::pill_chip("Jump to source", false)
            .id(eid("citation-jump", item_id, &c.id))
            .h(px(20.0))
            .px(px(7.0))
            .gap(px(4.0))
            .cursor_pointer()
            .text_size(px(theme::size::TRAY_LABEL))
            .font_weight(FontWeight::MEDIUM)
            .on_click(move |_, w, cx| {
                highlight_changed(cx);
                cx.default_global::<TranscriptCitationUiState>()
                    .request_jump(&jt, &js);
                schedule_highlight_expiry_refresh(cx);
                w.refresh();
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
mod tests {
    use super::*;

    #[test]
    fn monotonic_numbering_cap_and_proto_conversion() {
        let sample = |source: &str, quote: &str| v1::MessageCitation {
            id: String::new(),
            source_item_id: source.into(),
            quoted_text: quote.into(),
            comment: String::new(),
            start_offset: 10,
            end_offset: 10 + quote.len() as u32,
            prefix: "before ".into(),
            suffix: " after".into(),
        };
        let mut s = ComposerCitationsState::default();
        let a = s.attach_citation("t-1", sample("m-1", "first")).unwrap();
        let b = s.attach_citation("t-1", sample("m-1", "second")).unwrap();
        assert_eq!(
            (a.as_str(), b.as_str()),
            ("assistant-quote-1", "assistant-quote-2")
        );
        assert!(s.remove_citation("t-1", &a) && !s.remove_citation("t-1", &a));
        assert_eq!(
            s.attach_citation("t-1", sample("m-2", "third")).as_deref(),
            Some("assistant-quote-3")
        );
        s.clear_thread("t-1");
        assert!(s.citations_for_thread("t-1").is_empty());
        for i in 0..MAX_CITATIONS_PER_MESSAGE {
            assert_eq!(
                s.attach_citation("t-cap", sample("src", &format!("q {i}"))),
                Some(format!("assistant-quote-{}", i + 1))
            );
        }
        assert!(
            s.attach_citation("t-cap", sample("src", "overflow"))
                .is_none()
        );
        assert!(s.set_comment("t-cap", "assistant-quote-1", "Clarify".into()));
        let protos = s.take_proto_citations("t-cap");
        assert_eq!(protos.len(), MAX_CITATIONS_PER_MESSAGE);
        assert_eq!(
            (protos[0].id.as_str(), protos[0].comment.as_str()),
            ("assistant-quote-1", "Clarify")
        );
        assert!(
            akort_proto::validate_citations(&protos).is_ok()
                && s.citations_for_thread("t-cap").is_empty()
        );
    }
}
