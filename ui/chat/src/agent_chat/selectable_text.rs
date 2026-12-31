use std::cmp::Ordering;
use std::ops::Range;
use std::sync::Arc;

use akort_proto::{MAX_CITATION_CONTEXT_BYTES, MAX_CITATION_QUOTED_TEXT_BYTES};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Bounds, ClickEvent, CursorStyle, DispatchPhase, Element, ElementId, Entity, FontWeight,
    GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, InteractiveElement, IntoElement,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Point, SharedString, StatefulInteractiveElement, Styled, StyledText, TextLayout, Window,
    canvas, fill, point, px, size,
};

use crate::chat_view::registry;
use crate::chat_view::{ChatView, RowId};
use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::markdown::SourceText;
use akort_ui_kit::text_input::clamp_utf8_boundary;
use akort_ui_kit::theme;

const CONTEXT_CHAR_WINDOW: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAssistantSelection {
    pub thread_id: String,
    pub source_item_id: String,
    pub block_id: String,
    /// The text of the block as shown, with its places in the text of the row.
    pub full_text: SourceText,
    pub anchor_offset: usize,
    pub head_offset: usize,
    pub dragging: bool,
}

impl ActiveAssistantSelection {
    pub fn same_block(&self, other: &Self) -> bool {
        self.thread_id == other.thread_id
            && self.source_item_id == other.source_item_id
            && self.block_id == other.block_id
    }

    pub fn selected_range(&self) -> Option<Range<usize>> {
        let a = clamp_utf8_boundary(&self.full_text, self.anchor_offset);
        let b = clamp_utf8_boundary(&self.full_text, self.head_offset);
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        (start < end).then_some(start..end)
    }

    pub fn selected_text(&self) -> Option<String> {
        self.selected_range().map(|r| self.full_text[r].to_owned())
    }

    /// The bytes of the row's text from the first selected one to the last.
    pub(crate) fn selected_source(&self) -> Option<Range<usize>> {
        self.selected_range().map(|range| self.source_of(range))
    }

    fn source_of(&self, shown: Range<usize>) -> Range<usize> {
        let start = self.full_text.source_of(shown.start);
        let last = self.full_text.source_of(shown.end.saturating_sub(1));
        start..last.max(start) + 1
    }
}

/// The one selection there is, in whichever conversation holds it.
pub fn active_selection(cx: &App) -> Option<ActiveAssistantSelection> {
    registry::active_selection(cx).map(|(_, selection)| selection)
}

/// Selects in the conversation of the selection's thread that was opened last; false when none is open.
pub fn select_in_thread(selection: ActiveAssistantSelection, cx: &mut App) -> bool {
    let views = registry::views_of(&selection.thread_id, cx);
    let Some(view) = views.first() else {
        return false;
    };
    select_in(view, Some(selection), cx);
    true
}

pub fn clear_selection(cx: &mut App) {
    if let Some((view, _)) = registry::active_selection(cx) {
        select_in(&view, None, cx);
    }
}

/// Replaces the selection of `view`; one that another conversation held is gone.
fn select_in(view: &Entity<ChatView>, selection: Option<ActiveAssistantSelection>, cx: &mut App) {
    let held = registry::active_selection(cx);
    let changes_pill = |old: &ActiveAssistantSelection| {
        selection.as_ref().is_none_or(|new| {
            new.source_item_id != old.source_item_id
                || new.selected_range().is_some() != old.selected_range().is_some()
        })
    };
    let next_row = selection
        .as_ref()
        .filter(|_| held.as_ref().is_none_or(|(_, old)| changes_pill(old)))
        .map(row_of);
    if let Some((held, old)) = held.filter(|(_, old)| changes_pill(old)) {
        held.read(cx).remeasure_row(&row_of(&old));
    }
    registry::select(view, selection, cx);
    if let Some(row) = next_row {
        view.read(cx).remeasure_row(&row);
    }
}

/// The row that shows the quote pill, which is taller than the title it stands beside.
fn row_of(selection: &ActiveAssistantSelection) -> RowId {
    RowId::Item(selection.source_item_id.clone().into())
}

pub fn copy_active_selection(cx: &mut App) -> bool {
    let Some(text) = active_selection(cx).and_then(|selection| selection.selected_text()) else {
        return false;
    };
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
    true
}

pub fn word_range_at(text: &str, offset: usize) -> Range<usize> {
    let idx = clamp_utf8_boundary(text, offset);
    let cls = |c: char| (c.is_whitespace(), c.is_alphanumeric() || c == '_');
    let Some(ch) = text[idx..]
        .chars()
        .next()
        .or_else(|| text[..idx].chars().next_back())
    else {
        return idx..idx;
    };
    let kind = cls(ch);
    let start = text[..idx]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| cls(c) == kind)
        .last()
        .map_or(idx, |(p, _)| p);
    let end = text[idx..]
        .char_indices()
        .take_while(|&(_, c)| cls(c) == kind)
        .last()
        .map_or(idx, |(r, c)| idx + r + c.len_utf8());
    start..end
}

pub fn line_range_at(text: &str, offset: usize) -> Range<usize> {
    let idx = clamp_utf8_boundary(text, offset);
    text[..idx].rfind('\n').map_or(0, |nl| nl + 1)
        ..text[idx..].find('\n').map_or(text.len(), |r| idx + r)
}

pub fn extract_context_prefix(full_text: &str, start_offset: usize) -> String {
    let start = clamp_utf8_boundary(full_text, start_offset);
    let cut = full_text[..start]
        .char_indices()
        .rev()
        .take(CONTEXT_CHAR_WINDOW)
        .take_while(|&(i, _)| start - i <= MAX_CITATION_CONTEXT_BYTES)
        .last()
        .map_or(start, |(i, _)| i);
    full_text[cut..start].to_owned()
}

pub fn extract_context_suffix(full_text: &str, end_offset: usize) -> String {
    let end = clamp_utf8_boundary(full_text, end_offset);
    let after = &full_text[end..];
    let cut = after
        .char_indices()
        .take(CONTEXT_CHAR_WINDOW)
        .map(|(i, ch)| i + ch.len_utf8())
        .take_while(|&next| next <= MAX_CITATION_CONTEXT_BYTES)
        .last()
        .unwrap_or(0);
    after[..cut].to_owned()
}

/// `place_of` gives the message that holds a byte of the row's text, and the place in the text of that message.
pub fn build_citation_from_selection(
    sel: &ActiveAssistantSelection,
    id: String,
    place_of: impl FnOnce(usize) -> (SharedString, usize),
) -> Option<v1::MessageCitation> {
    let range = sel.selected_range()?;
    let raw = &sel.full_text[range.clone()];
    let quoted = &raw[..clamp_utf8_boundary(raw, MAX_CITATION_QUOTED_TEXT_BYTES)];
    if quoted.trim().is_empty() {
        return None;
    }
    let end = range.start + quoted.len();
    let source = sel.source_of(range.start..end);
    let (item, start_offset) = place_of(source.start);
    let end_offset = start_offset + source.len();
    Some(v1::MessageCitation {
        id,
        source_item_id: item.to_string(),
        quoted_text: quoted.to_owned(),
        comment: String::new(),
        start_offset: u32::try_from(start_offset).unwrap_or(u32::MAX),
        end_offset: u32::try_from(end_offset).unwrap_or(u32::MAX),
        prefix: extract_context_prefix(&sel.full_text, range.start),
        suffix: extract_context_suffix(&sel.full_text, end),
    })
}

pub type LinkClickHandler = Arc<dyn Fn(&str, &mut Window, &mut App) + 'static>;

pub fn link_at_offset(links: &[(Range<usize>, String)], offset: usize) -> Option<&str> {
    links
        .iter()
        .find(|(range, _)| range.contains(&offset))
        .map(|(_, target)| target.as_str())
}

pub(crate) struct SelectableText {
    id: ElementId,
    template: Arc<ActiveAssistantSelection>,
    styled: StyledText,
    link_ranges: Arc<[(Range<usize>, String)]>,
    on_link_click: Option<LinkClickHandler>,
    view: Entity<ChatView>,
}

impl SelectableText {
    /// `view` is the conversation the text belongs to; it keeps the selection.
    pub(crate) fn new(
        view: &Entity<ChatView>,
        id: impl Into<ElementId>,
        thread_id: impl Into<String>,
        source_item_id: impl Into<String>,
        block_id: impl Into<String>,
        styled: StyledText,
        full_text: impl Into<SourceText>,
    ) -> Self {
        Self {
            id: id.into(),
            template: Arc::new(ActiveAssistantSelection {
                thread_id: thread_id.into(),
                source_item_id: source_item_id.into(),
                block_id: block_id.into(),
                full_text: full_text.into(),
                anchor_offset: 0,
                head_offset: 0,
                dragging: false,
            }),
            styled,
            link_ranges: Arc::from([]),
            on_link_click: None,
            view: view.clone(),
        }
    }

    pub(crate) fn with_links(
        mut self,
        link_ranges: Vec<(Range<usize>, String)>,
        on_link_click: impl Fn(&str, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.link_ranges = link_ranges.into();
        self.on_link_click = Some(Arc::new(on_link_click));
        self
    }
}

fn resolved_offset(layout: &TextLayout, text: &str, pos: Point<Pixels>) -> usize {
    let (Ok(raw) | Err(raw)) = layout.index_for_position(pos);
    clamp_utf8_boundary(text, raw)
}

fn apply_mouse_down(
    view: &Entity<ChatView>,
    tpl: &ActiveAssistantSelection,
    ev: &MouseDownEvent,
    idx: usize,
    cx: &mut App,
) {
    let (anchor, head, dragging) = if ev.click_count >= 2 {
        let r = if ev.click_count >= 3 {
            line_range_at(&tpl.full_text, idx)
        } else {
            word_range_at(&tpl.full_text, idx)
        };
        (r.start, r.end, false)
    } else if ev.modifiers.shift
        && let Some(cur) = view.read(cx).selection().filter(|s| tpl.same_block(s))
    {
        (cur.anchor_offset, idx, true)
    } else {
        (idx, idx, true)
    };
    let mut next = tpl.clone();
    (next.anchor_offset, next.head_offset, next.dragging) = (anchor, head, dragging);
    select_in(view, Some(next), cx);
}

/// The selection of `view` while the mouse still extends it.
fn dragged(view: &Entity<ChatView>, cx: &App) -> Option<ActiveAssistantSelection> {
    view.read(cx).selection().filter(|s| s.dragging).cloned()
}

/// Ends a drag; returns the offset of one that selected nothing, which was a click.
fn end_drag(
    view: &Entity<ChatView>,
    mut selection: ActiveAssistantSelection,
    cx: &mut App,
) -> Option<usize> {
    let click = selection.anchor_offset == selection.head_offset;
    let offset = click.then_some(selection.anchor_offset);
    selection.dragging = false;
    select_in(view, (!click).then_some(selection), cx);
    offset
}

/// Carries on a drag whose text was scrolled away: its row is not drawn, so nothing else hears the mouse.
pub(crate) fn track_drag(view: Entity<ChatView>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, (), window, _| {
            let current = window.current_view();
            let moved = view.clone();
            window.on_mouse_event(move |_: &MouseMoveEvent, ph, _, cx| {
                if ph != DispatchPhase::Bubble {
                    return;
                }
                let Some(mut selection) = dragged(&moved, cx) else {
                    return;
                };
                let head = match moved.read(cx).side_of_row(&row_of(&selection)) {
                    Some(Ordering::Less) => selection.full_text.len(),
                    Some(Ordering::Greater) => 0,
                    Some(Ordering::Equal) | None => return,
                };
                if selection.head_offset != head {
                    selection.head_offset = head;
                    select_in(&moved, Some(selection), cx);
                    cx.notify(current);
                }
            });
            window.on_mouse_event(move |ev: &MouseUpEvent, ph, _, cx| {
                if ph == DispatchPhase::Bubble
                    && ev.button == MouseButton::Left
                    && let Some(selection) = dragged(&view, cx)
                {
                    end_drag(&view, selection, cx);
                    cx.notify(current);
                }
            });
        },
    )
    .absolute()
    .size_0()
}

fn paint_selection_quads(text_layout: &TextLayout, range: Range<usize>, window: &mut Window) {
    let (bounds, lh) = (text_layout.bounds(), text_layout.line_height());
    let (mut line_y, mut line_start) = (bounds.origin.y, 0usize);
    for line in text_layout.line_layouts() {
        let (len, line_end) = (line.len(), line_start + line.len());
        let s0 = range.start.saturating_sub(line_start).min(len);
        let s1 = range.end.saturating_sub(line_start).min(len);
        let nl = range.end > line_end && range.start <= line_end;
        if range.end > line_start && (s0 < s1 || nl) {
            let mut r_start = 0usize;
            let ends = line
                .wrap_boundaries()
                .iter()
                .map(|wb| line.runs()[wb.run_ix].glyphs[wb.glyph_ix].index)
                .chain(std::iter::once(len));
            for (row_ix, r_end) in ends.enumerate() {
                let (a, b, eol) = (
                    s0.max(r_start),
                    s1.min(r_end),
                    nl && r_end == len && s0 <= r_end,
                );
                if a < b || eol {
                    let base = line.unwrapped_layout.x_for_index(r_start);
                    let x0 = line.unwrapped_layout.x_for_index(a) - base;
                    let raw_x1 = line.unwrapped_layout.x_for_index(b) - base;
                    let x1 = if eol {
                        (raw_x1 + px(6.0)).max(x0 + px(6.0))
                    } else {
                        raw_x1
                    };
                    let q = Bounds::new(
                        point(bounds.origin.x + x0, line_y + lh * row_ix as f32),
                        size((x1 - x0).max(px(2.0)), lh),
                    );
                    window.paint_quad(fill(q, theme::PRIMARY.alpha(0.35)));
                }
                r_start = r_end;
            }
        }
        line_y += line.size(lh).height;
        line_start = line_end + 1;
    }
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        insp: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        self.styled.request_layout(None, insp, window, cx)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        insp: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Hitbox {
        self.styled.prepaint(None, insp, bounds, state, window, cx);
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = self.styled.layout().clone();
        let on_link = layout
            .index_for_position(window.mouse_position())
            .ok()
            .and_then(|ix| link_at_offset(&self.link_ranges, ix))
            .is_some();
        let cursor = if on_link {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        };
        window.set_cursor_style(cursor, hitbox);
        let _ = layout.paint_background(window, cx);
        if let Some(range) = self
            .view
            .read(cx)
            .selection()
            .filter(|s| self.template.same_block(s))
            .and_then(ActiveAssistantSelection::selected_range)
        {
            paint_selection_quads(&layout, range, window);
        }
        let _ = layout.paint_foreground(window, cx);

        let current = window.current_view();
        let (hb, d_lay, d_t) = (hitbox.clone(), layout.clone(), self.template.clone());
        let d_view = self.view.clone();
        window.on_mouse_event(move |ev: &MouseDownEvent, ph, w, cx| {
            if ph == DispatchPhase::Bubble && ev.button == MouseButton::Left && hb.is_hovered(w) {
                let offset = resolved_offset(&d_lay, &d_t.full_text, ev.position);
                apply_mouse_down(&d_view, &d_t, ev, offset, cx);
                cx.notify(current);
            }
        });
        let (m_lay, m_t, m_view) = (layout, self.template.clone(), self.view.clone());
        window.on_mouse_event(move |ev: &MouseMoveEvent, ph, _, cx| {
            if ph == DispatchPhase::Bubble
                && let Some(mut selection) = dragged(&m_view, cx).filter(|s| m_t.same_block(s))
            {
                let idx = resolved_offset(&m_lay, &m_t.full_text, ev.position);
                if selection.head_offset != idx {
                    selection.head_offset = idx;
                    select_in(&m_view, Some(selection), cx);
                    cx.notify(current);
                }
            }
        });
        let (u_hb, u_t, u_view) = (hitbox.clone(), self.template.clone(), self.view.clone());
        let (u_links, u_cb) = (self.link_ranges.clone(), self.on_link_click.clone());
        window.on_mouse_event(move |ev: &MouseUpEvent, ph, w, cx| {
            if ph == DispatchPhase::Bubble
                && ev.button == MouseButton::Left
                && let Some(selection) = dragged(&u_view, cx).filter(|s| u_t.same_block(s))
            {
                let click_offset = end_drag(&u_view, selection, cx);
                cx.notify(current);
                if let Some(offset) = click_offset
                    && u_hb.is_hovered(w)
                    && let Some(target) = link_at_offset(&u_links, offset)
                    && let Some(cb) = u_cb.as_ref()
                {
                    cb(target, w, cx);
                }
            }
        });
    }
}

pub fn render_floating_quote_pill(
    id: impl Into<ElementId>,
    shortcut_hint: Option<&'static str>,
    on_quote: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let lbl = components::text(theme::size::CHROME_SMALL, theme::INK, "Quote")
        .font_weight(FontWeight::MEDIUM);
    components::l5_surface()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(28.0))
        .px(px(10.0))
        .rounded_full()
        .border_color(theme::ACCENT.alpha(0.45))
        .cursor_pointer()
        .hover(|s| s.bg(theme::TINT).border_color(theme::PRIMARY))
        .active(|s| s.bg(theme::SURFACE_ACTIVE))
        .on_click(on_quote)
        .child(components::icon("quote", 12.0, theme::ACCENT))
        .child(lbl)
        .when_some(shortcut_hint, |el, hint| el.child(components::keycap(hint)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use akort_ui_kit::markdown;

    #[test]
    fn utf8_word_line_context_and_citation_builder() {
        let mk = |text: &str, a, b| ActiveAssistantSelection {
            thread_id: "t-1".into(),
            source_item_id: "i-42".into(),
            block_id: "b-0".into(),
            full_text: text.into(),
            anchor_offset: a,
            head_offset: b,
            dragging: false,
        };
        let quote = |sel: &ActiveAssistantSelection, id: &str| {
            let own = |position: usize| (sel.source_item_id.clone().into(), position);
            build_citation_from_selection(sel, id.to_owned(), own)
        };
        let s = "Hi café 日本語 🚀 end";
        let r = s.find('🚀').unwrap();
        assert_eq!(
            mk(s, r + 2, s.len()).selected_text().as_deref(),
            Some("🚀 end")
        );
        assert_eq!(mk(s, r + 4, r + 1).selected_text().as_deref(), Some("🚀"));
        let lines = "first_word second\nthird_line fourth";
        let sec = lines.find("second").unwrap();
        assert_eq!(&lines[word_range_at(lines, sec + 2)], "second");
        assert_eq!(&lines[line_range_at(lines, sec + 1)], "first_word second");
        let em = format!("{}MID{}", "🚀".repeat(80), "🔥".repeat(80));
        let (p, suf) = (
            extract_context_prefix(&em, 320),
            extract_context_suffix(&em, 323),
        );
        assert!(p.len() <= MAX_CITATION_CONTEXT_BYTES && suf.len() <= MAX_CITATION_CONTEXT_BYTES);
        assert!(p.chars().count() <= CONTEXT_CHAR_WINDOW && p.ends_with('🚀'));
        assert!(suf.chars().count() <= CONTEXT_CHAR_WINDOW && suf.starts_with('🔥'));
        let body = "Intro before quoted segment after.";
        let (q0, q1) = (body.find("quoted").unwrap(), body.find(" after").unwrap());
        let c = quote(&mk(body, q1, q0), "assistant-quote-1").unwrap();
        assert_eq!((c.start_offset, c.end_offset), (q0 as u32, q1 as u32));
        assert_eq!(c.quoted_text, "quoted segment");
        assert_eq!(
            (c.prefix.as_str(), c.suffix.as_str()),
            ("Intro before ", " after.")
        );
        assert!(akort_proto::validate_citations(&[c]).is_ok());
        assert!(quote(&mk(" \n\t ", 0, 4), "q-2").is_none());
        let huge = "é".repeat(MAX_CITATION_QUOTED_TEXT_BYTES);
        let cl = quote(&mk(&huge, 0, huge.len()), "q-3").unwrap();
        assert!(cl.quoted_text.len() <= MAX_CITATION_QUOTED_TEXT_BYTES);
        assert!(akort_proto::validate_citations(&[cl]).is_ok());
    }

    #[test]
    fn a_quote_counts_the_bytes_of_the_source() {
        let source = "one\r\nand **bold** end";
        let lines = SourceText::from_lines(markdown::lines(source));
        let shown = markdown::inline(&lines).text;
        let (from, to) = (shown.find("bold").unwrap(), shown.find(" end").unwrap());
        let sel = ActiveAssistantSelection {
            thread_id: "t-1".into(),
            source_item_id: "row".into(),
            block_id: "b-0".into(),
            full_text: shown,
            anchor_offset: from,
            head_offset: to,
            dragging: false,
        };
        let before = |position: usize| ("before".into(), position + 100);
        let quote = build_citation_from_selection(&sel, "q".into(), before).unwrap();
        assert_eq!(
            (&*quote.source_item_id, &*quote.quoted_text),
            ("before", "bold")
        );
        let range = quote.start_offset as usize - 100..quote.end_offset as usize - 100;
        assert_eq!(&source[range], "bold");
    }
}
