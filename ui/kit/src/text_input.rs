//! Shared GPUI 0.3.0 text input backed by `EntityInputHandler` and `Element::paint`.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;

use gpui::{
    App, AppContext as _, AvailableSpace, Bounds, ClipboardItem, ContentMask, Context, Corners,
    CursorStyle, Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, Font, Global, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, InteractiveElement, IntoElement, KeyDownEvent, Keystroke, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point,
    Render, SharedString, Style, Styled, TextAlign, TextRun, UTF16Selection, UnderlineStyle,
    Window, WrappedLine, div, fill, font, point, px, relative, size,
};

use crate::shortcuts::is_primary_mod;
use crate::theme;

const MAX_UNDO_STEPS: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub struct TextInputConfig {
    pub placeholder: SharedString,
    pub multiline: bool,
    pub min_lines: usize,
    pub max_lines: usize,
    pub font_size: f32,
    pub line_height: f32,
    pub monospace: bool,
    pub submit_on_enter: bool,
}

impl Default for TextInputConfig {
    fn default() -> Self {
        Self {
            placeholder: SharedString::default(),
            multiline: false,
            min_lines: 1,
            max_lines: 1,
            font_size: theme::size::CONVERSATION,
            line_height: theme::size::CONVERSATION_LINE,
            monospace: false,
            submit_on_enter: true,
        }
    }
}

impl TextInputConfig {
    pub fn single_line(placeholder: impl Into<SharedString>) -> Self {
        Self {
            placeholder: placeholder.into(),
            multiline: false,
            min_lines: 1,
            max_lines: 1,
            font_size: theme::size::CONVERSATION,
            line_height: theme::size::CONVERSATION_LINE,
            monospace: false,
            submit_on_enter: true,
        }
    }

    pub fn composer(placeholder: impl Into<SharedString>) -> Self {
        Self {
            placeholder: placeholder.into(),
            multiline: true,
            min_lines: 1,
            max_lines: 6,
            font_size: theme::size::CONVERSATION,
            line_height: theme::size::CONVERSATION_LINE,
            monospace: false,
            submit_on_enter: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    Change(String),
    Submit,
    SecondarySubmit,
    TertiarySubmit,
    Up,
    Down,
    Tab(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditSnapshot {
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

struct ShapedParagraph {
    line: WrappedLine,
    byte_range: Range<usize>,
    origin_y: Pixels,
    height: Pixels,
}

struct TextInputLayout {
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    scroll_offset: Point<Pixels>,
    showing_placeholder: bool,
    paragraphs: Vec<ShapedParagraph>,
}

pub fn clamp_utf8_boundary(text: &str, offset: usize) -> usize {
    let mut idx = offset.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub fn utf8_to_utf16_offset(text: &str, utf8_offset: usize) -> usize {
    let clamped = clamp_utf8_boundary(text, utf8_offset);
    text[..clamped].encode_utf16().count()
}

pub fn utf16_to_utf8_offset(text: &str, utf16_offset: usize) -> usize {
    let mut utf16_pos = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if utf16_pos >= utf16_offset {
            return byte_idx;
        }
        let width = ch.len_utf16();
        if utf16_pos + width > utf16_offset {
            return byte_idx;
        }
        utf16_pos += width;
    }
    text.len()
}

pub fn utf8_range_to_utf16(text: &str, range: Range<usize>) -> Range<usize> {
    let start = utf8_to_utf16_offset(text, range.start);
    let end = utf8_to_utf16_offset(text, range.end.max(range.start));
    start..end
}

pub fn utf16_range_to_utf8(text: &str, range: Range<usize>) -> Range<usize> {
    let start = utf16_to_utf8_offset(text, range.start);
    let end = utf16_to_utf8_offset(text, range.end.max(range.start));
    start..end
}

fn prev_char_boundary(text: &str, offset: usize) -> usize {
    let idx = clamp_utf8_boundary(text, offset);
    text[..idx]
        .char_indices()
        .next_back()
        .map_or(0, |(pos, _)| pos)
}

fn next_char_boundary(text: &str, offset: usize) -> usize {
    let idx = clamp_utf8_boundary(text, offset);
    text[idx..]
        .chars()
        .next()
        .map_or(text.len(), |ch| idx + ch.len_utf8())
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn prev_word_boundary(text: &str, offset: usize) -> usize {
    let mut idx = clamp_utf8_boundary(text, offset);
    if idx == 0 {
        return 0;
    }
    let mut iter = text[..idx].char_indices().rev().peekable();
    while let Some(&(pos, ch)) = iter.peek() {
        if ch.is_whitespace() {
            idx = pos;
            iter.next();
        } else {
            break;
        }
    }
    if let Some(&(_, first)) = iter.peek() {
        let word = is_word_char(first);
        while let Some(&(pos, ch)) = iter.peek() {
            if !ch.is_whitespace() && is_word_char(ch) == word {
                idx = pos;
                iter.next();
            } else {
                break;
            }
        }
    }
    idx
}

fn next_word_boundary(text: &str, offset: usize) -> usize {
    let start = clamp_utf8_boundary(text, offset);
    if start >= text.len() {
        return text.len();
    }
    let mut idx = start;
    let mut iter = text[start..].char_indices().peekable();
    while let Some(&(rel, ch)) = iter.peek() {
        if ch.is_whitespace() {
            idx = start + rel + ch.len_utf8();
            iter.next();
        } else {
            break;
        }
    }
    if let Some(&(_, first)) = iter.peek() {
        let word = is_word_char(first);
        while let Some(&(rel, ch)) = iter.peek() {
            if !ch.is_whitespace() && is_word_char(ch) == word {
                idx = start + rel + ch.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
    }
    idx
}

fn word_range_at(text: &str, offset: usize) -> Range<usize> {
    let idx = clamp_utf8_boundary(text, offset);
    if text.is_empty() {
        return 0..0;
    }
    let target_char = text[idx..]
        .chars()
        .next()
        .or_else(|| text[..idx].chars().next_back());
    let Some(ch) = target_char else {
        return idx..idx;
    };
    let kind = if ch.is_whitespace() {
        0u8
    } else if is_word_char(ch) {
        1
    } else {
        2
    };
    let same = |c: char| -> bool {
        match kind {
            0 => c.is_whitespace(),
            1 => is_word_char(c),
            _ => !c.is_whitespace() && !is_word_char(c),
        }
    };
    let mut start = idx;
    for (pos, c) in text[..idx].char_indices().rev() {
        if same(c) {
            start = pos;
        } else {
            break;
        }
    }
    let mut end = idx;
    for (rel, c) in text[idx..].char_indices() {
        if same(c) {
            end = idx + rel + c.len_utf8();
        } else {
            break;
        }
    }
    start..end
}

fn line_start_at(text: &str, offset: usize) -> usize {
    let idx = clamp_utf8_boundary(text, offset);
    text[..idx].rfind('\n').map_or(0, |pos| pos + 1)
}

fn line_end_at(text: &str, offset: usize) -> usize {
    let idx = clamp_utf8_boundary(text, offset);
    text[idx..].find('\n').map_or(text.len(), |rel| idx + rel)
}

pub fn normalize_input_text(raw: &str, multiline: bool) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        if ch == '\n' {
            if multiline {
                out.push('\n');
            } else {
                out.push(' ');
            }
        } else if ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

pub fn is_bubbled_global_shortcut(ks: &Keystroke) -> bool {
    if ks.key == "escape" {
        return true;
    }
    if !(ks.modifiers.control || ks.modifiers.platform) || ks.modifiers.alt {
        return false;
    }
    let lower = ks.key.to_ascii_lowercase();
    if ks.modifiers.shift {
        matches!(lower.as_str(), "p" | "." | ">" | "o")
    } else {
        matches!(
            lower.as_str(),
            "k" | "b" | "n" | "m" | "," | "1" | "2" | "3" | "4" | "5" | "6" | "0" | "=" | "-"
        )
    }
}

pub struct TextInput {
    focus_handle: FocusHandle,
    config: TextInputConfig,
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    is_selecting: bool,
    preferred_x: Option<f32>,
    undo_stack: VecDeque<EditSnapshot>,
    redo_stack: VecDeque<EditSnapshot>,
    last_layout: Option<TextInputLayout>,
}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    pub fn new(config: TextInputConfig, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            config,
            content: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            is_selecting: false,
            preferred_x: None,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            last_layout: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn config(&self) -> &TextInputConfig {
        &self.config
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    pub fn selected_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }

    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let next = placeholder.into();
        if self.config.placeholder != next {
            self.config.placeholder = next;
            cx.notify();
        }
    }

    pub fn set_config(&mut self, config: TextInputConfig, cx: &mut Context<Self>) {
        if self.config != config {
            self.config = config;
            cx.notify();
        }
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let next = normalize_input_text(&text.into(), self.config.multiline);
        if self.content == next && self.marked_range.is_none() {
            return;
        }
        self.push_undo_snapshot();
        self.content = next;
        let len = self.content.len();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_x = None;
        cx.emit(TextInputEvent::Change(self.content.clone()));
        cx.notify();
    }

    pub fn sync_external(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.content == text {
            return;
        }
        self.content = normalize_input_text(text, self.config.multiline);
        let len = self.content.len();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_x = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.notify();
    }

    /// Empties the input for good: undo and redo cannot bring the text back.
    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.sync_external("", cx);
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.content.is_empty() && self.marked_range.is_none() {
            return;
        }
        self.push_undo_snapshot();
        self.content.clear();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_x = None;
        cx.emit(TextInputEvent::Change(String::new()));
        cx.notify();
    }

    fn caret_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn anchor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.end
        } else {
            self.selected_range.start
        }
    }

    fn push_undo_snapshot(&mut self) {
        let snap = EditSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        };
        if self.undo_stack.back() == Some(&snap) {
            return;
        }
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(snap);
        self.redo_stack.clear();
    }

    pub fn undo(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(prev) = self.undo_stack.pop_back() else {
            return false;
        };
        let current = EditSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        };
        if self.redo_stack.len() >= MAX_UNDO_STEPS {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(current);
        self.content = prev.content;
        self.selected_range = prev.selected_range;
        self.selection_reversed = prev.selection_reversed;
        self.marked_range = None;
        self.preferred_x = None;
        cx.emit(TextInputEvent::Change(self.content.clone()));
        cx.notify();
        true
    }

    pub fn redo(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(next) = self.redo_stack.pop_back() else {
            return false;
        };
        let current = EditSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        };
        if self.undo_stack.len() >= MAX_UNDO_STEPS {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(current);
        self.content = next.content;
        self.selected_range = next.selected_range;
        self.selection_reversed = next.selection_reversed;
        self.marked_range = None;
        self.preferred_x = None;
        cx.emit(TextInputEvent::Change(self.content.clone()));
        cx.notify();
        true
    }

    fn move_caret_to(&mut self, offset: usize, extend_selection: bool) {
        let pos = clamp_utf8_boundary(&self.content, offset);
        if extend_selection {
            let anchor = self.anchor_offset();
            if pos < anchor {
                self.selected_range = pos..anchor;
                self.selection_reversed = true;
            } else {
                self.selected_range = anchor..pos;
                self.selection_reversed = false;
            }
        } else {
            self.selected_range = pos..pos;
            self.selection_reversed = false;
        }
    }

    fn replace_utf8_range(
        &mut self,
        range: Range<usize>,
        replacement: &str,
        record_undo: bool,
        cx: &mut Context<Self>,
    ) {
        let start = clamp_utf8_boundary(&self.content, range.start);
        let end = clamp_utf8_boundary(&self.content, range.end.max(start));
        if record_undo {
            self.push_undo_snapshot();
        }
        let mut next =
            String::with_capacity(self.content.len() - (end - start) + replacement.len());
        next.push_str(&self.content[..start]);
        next.push_str(replacement);
        next.push_str(&self.content[end..]);
        self.content = next;
        let caret = start + replacement.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_x = None;
        cx.emit(TextInputEvent::Change(self.content.clone()));
        cx.notify();
    }

    fn delete_backward(&mut self, word: bool, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            let range = self.selected_range.clone();
            self.replace_utf8_range(range, "", true, cx);
            return;
        }
        let caret = self.caret_offset();
        if caret == 0 {
            return;
        }
        let start = if word {
            prev_word_boundary(&self.content, caret)
        } else {
            prev_char_boundary(&self.content, caret)
        };
        self.replace_utf8_range(start..caret, "", true, cx);
    }

    fn delete_forward(&mut self, word: bool, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            let range = self.selected_range.clone();
            self.replace_utf8_range(range, "", true, cx);
            return;
        }
        let caret = self.caret_offset();
        if caret >= self.content.len() {
            return;
        }
        let end = if word {
            next_word_boundary(&self.content, caret)
        } else {
            next_char_boundary(&self.content, caret)
        };
        self.replace_utf8_range(caret..end, "", true, cx);
    }

    fn move_vertical(&mut self, delta_lines: isize, extend_selection: bool) -> bool {
        let caret = self.caret_offset();
        if let Some(layout) = self.last_layout.as_ref()
            && !layout.showing_placeholder
            && !layout.paragraphs.is_empty()
            && let Some(pos) = position_for_byte_in_layout(layout, caret)
        {
            let target_x = self.preferred_x.unwrap_or_else(|| f32::from(pos.x));
            self.preferred_x = Some(target_x);
            let target_y = f32::from(pos.y) + delta_lines as f32 * f32::from(layout.line_height);
            let total_h = layout
                .paragraphs
                .last()
                .map_or(f32::from(layout.line_height), |p| {
                    f32::from(p.origin_y + p.height)
                });
            if target_y < 0.0 || target_y >= total_h {
                return false;
            }
            let local_pt = point(
                px(target_x),
                px(target_y + f32::from(layout.line_height) * 0.5),
            );
            let next_byte = byte_index_for_local_point(layout, &self.content, local_pt);
            self.move_caret_to(next_byte, extend_selection);
            return true;
        }
        let line_start = line_start_at(&self.content, caret);
        let col_chars = self.content[line_start..caret].chars().count();
        if delta_lines < 0 {
            if line_start == 0 {
                return false;
            }
            let prev_end = line_start - 1;
            let prev_start = line_start_at(&self.content, prev_end);
            let next_pos = advance_chars(&self.content, prev_start, prev_end, col_chars);
            self.move_caret_to(next_pos, extend_selection);
            true
        } else {
            let line_end = line_end_at(&self.content, caret);
            if line_end >= self.content.len() {
                return false;
            }
            let next_start = line_end + 1;
            let next_end = line_end_at(&self.content, next_start);
            let next_pos = advance_chars(&self.content, next_start, next_end, col_chars);
            self.move_caret_to(next_pos, extend_selection);
            true
        }
    }

    fn byte_index_for_point(&self, window_point: Point<Pixels>) -> usize {
        let Some(layout) = self.last_layout.as_ref() else {
            return self.content.len();
        };
        if layout.showing_placeholder || self.content.is_empty() {
            return 0;
        }
        let local = point(
            window_point.x - layout.bounds.origin.x + layout.scroll_offset.x,
            window_point.y - layout.bounds.origin.y + layout.scroll_offset.y,
        );
        byte_index_for_local_point(layout, &self.content, local)
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        if is_bubbled_global_shortcut(ks) {
            return;
        }
        let primary = is_primary_mod(&ks.modifiers);
        let word_mod = if cfg!(target_os = "macos") {
            ks.modifiers.alt
        } else {
            ks.modifiers.control || ks.modifiers.alt
        };
        let shift = ks.modifiers.shift;
        let key = ks.key.as_str();

        if key == "enter" {
            if primary && shift && !ks.modifiers.alt {
                cx.emit(TextInputEvent::TertiarySubmit);
                cx.stop_propagation();
                return;
            }
            if primary && !shift && !ks.modifiers.alt {
                cx.emit(TextInputEvent::SecondarySubmit);
                cx.stop_propagation();
                return;
            }
            if !ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt {
                if self.config.submit_on_enter {
                    if shift {
                        if self.config.multiline {
                            let range = self.selected_range.clone();
                            self.replace_utf8_range(range, "\n", true, cx);
                            window.notify_text_input_changed(&self.focus_handle);
                            window.notify_text_selection_changed(&self.focus_handle);
                        }
                    } else {
                        cx.emit(TextInputEvent::Submit);
                    }
                } else if self.config.multiline {
                    let range = self.selected_range.clone();
                    self.replace_utf8_range(range, "\n", true, cx);
                    window.notify_text_input_changed(&self.focus_handle);
                    window.notify_text_selection_changed(&self.focus_handle);
                } else {
                    cx.emit(TextInputEvent::Submit);
                }
                cx.stop_propagation();
                return;
            }
        }

        if primary && !ks.modifiers.alt {
            match key.to_ascii_lowercase().as_str() {
                "a" if !shift => {
                    self.selected_range = 0..self.content.len();
                    self.selection_reversed = false;
                    self.preferred_x = None;
                    window.notify_text_selection_changed(&self.focus_handle);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "c" if !shift => {
                    if !self.selected_range.is_empty() {
                        let copied = self.content[self.selected_range.clone()].to_owned();
                        cx.write_to_clipboard(ClipboardItem::new_string(copied));
                    }
                    cx.stop_propagation();
                    return;
                }
                "x" if !shift => {
                    if !self.selected_range.is_empty() {
                        let cut = self.content[self.selected_range.clone()].to_owned();
                        cx.write_to_clipboard(ClipboardItem::new_string(cut));
                        let range = self.selected_range.clone();
                        self.replace_utf8_range(range, "", true, cx);
                        window.notify_text_input_changed(&self.focus_handle);
                        window.notify_text_selection_changed(&self.focus_handle);
                    }
                    cx.stop_propagation();
                    return;
                }
                "v" if !shift => {
                    if let Some(item) = cx.read_from_clipboard() {
                        self.paste(item, window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "z" => {
                    let changed = if shift { self.redo(cx) } else { self.undo(cx) };
                    if changed {
                        window.notify_text_input_changed(&self.focus_handle);
                        window.notify_text_selection_changed(&self.focus_handle);
                    }
                    cx.stop_propagation();
                    return;
                }
                "y" if !shift && !cfg!(target_os = "macos") => {
                    if self.redo(cx) {
                        window.notify_text_input_changed(&self.focus_handle);
                        window.notify_text_selection_changed(&self.focus_handle);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        match key {
            "tab" if !primary && !ks.modifiers.alt => {
                cx.emit(TextInputEvent::Tab(shift));
                cx.stop_propagation();
            }
            "backspace" => {
                self.delete_backward(word_mod, cx);
                window.notify_text_input_changed(&self.focus_handle);
                window.notify_text_selection_changed(&self.focus_handle);
                cx.stop_propagation();
            }
            "delete" => {
                self.delete_forward(word_mod, cx);
                window.notify_text_input_changed(&self.focus_handle);
                window.notify_text_selection_changed(&self.focus_handle);
                cx.stop_propagation();
            }
            "left" => {
                self.preferred_x = None;
                let next = if cfg!(target_os = "macos") && ks.modifiers.platform {
                    line_start_at(&self.content, self.caret_offset())
                } else if !shift && !self.selected_range.is_empty() && !word_mod {
                    self.selected_range.start
                } else if word_mod {
                    prev_word_boundary(&self.content, self.caret_offset())
                } else {
                    prev_char_boundary(&self.content, self.caret_offset())
                };
                self.move_caret_to(next, shift);
                window.notify_text_selection_changed(&self.focus_handle);
                cx.notify();
                cx.stop_propagation();
            }
            "right" => {
                self.preferred_x = None;
                let next = if cfg!(target_os = "macos") && ks.modifiers.platform {
                    line_end_at(&self.content, self.caret_offset())
                } else if !shift && !self.selected_range.is_empty() && !word_mod {
                    self.selected_range.end
                } else if word_mod {
                    next_word_boundary(&self.content, self.caret_offset())
                } else {
                    next_char_boundary(&self.content, self.caret_offset())
                };
                self.move_caret_to(next, shift);
                window.notify_text_selection_changed(&self.focus_handle);
                cx.notify();
                cx.stop_propagation();
            }
            "home" => {
                self.preferred_x = None;
                let next = if primary {
                    0
                } else {
                    line_start_at(&self.content, self.caret_offset())
                };
                self.move_caret_to(next, shift);
                window.notify_text_selection_changed(&self.focus_handle);
                cx.notify();
                cx.stop_propagation();
            }
            "end" => {
                self.preferred_x = None;
                let next = if primary {
                    self.content.len()
                } else {
                    line_end_at(&self.content, self.caret_offset())
                };
                self.move_caret_to(next, shift);
                window.notify_text_selection_changed(&self.focus_handle);
                cx.notify();
                cx.stop_propagation();
            }
            "up" => {
                if !self.config.multiline {
                    cx.emit(TextInputEvent::Up);
                } else if cfg!(target_os = "macos") && ks.modifiers.platform {
                    self.preferred_x = None;
                    self.move_caret_to(0, shift);
                    window.notify_text_selection_changed(&self.focus_handle);
                    cx.notify();
                } else if self.move_vertical(-1, shift) {
                    window.notify_text_selection_changed(&self.focus_handle);
                    cx.notify();
                } else if !shift {
                    cx.emit(TextInputEvent::Up);
                }
                cx.stop_propagation();
            }
            "down" => {
                if !self.config.multiline {
                    cx.emit(TextInputEvent::Down);
                } else if cfg!(target_os = "macos") && ks.modifiers.platform {
                    self.preferred_x = None;
                    self.move_caret_to(self.content.len(), shift);
                    window.notify_text_selection_changed(&self.focus_handle);
                    cx.notify();
                } else if self.move_vertical(1, shift) {
                    window.notify_text_selection_changed(&self.focus_handle);
                    cx.notify();
                } else if !shift {
                    cx.emit(TextInputEvent::Down);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.preferred_x = None;
        let idx = self.byte_index_for_point(event.position);
        if event.click_count == 2 {
            self.selected_range = word_range_at(&self.content, idx);
            self.selection_reversed = false;
            self.is_selecting = false;
        } else if event.click_count >= 3 {
            let start = line_start_at(&self.content, idx);
            let end = line_end_at(&self.content, idx);
            self.selected_range = start..end;
            self.selection_reversed = false;
            self.is_selecting = false;
        } else {
            self.move_caret_to(idx, event.modifiers.shift);
            self.is_selecting = true;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
        cx.stop_propagation();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selecting {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.is_selecting = false;
            return;
        }
        let idx = self.byte_index_for_point(event.position);
        self.move_caret_to(idx, true);
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn on_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.is_selecting = false;
    }

    fn font(&self) -> Font {
        let family = if self.config.monospace {
            theme::FONT_MONO
        } else {
            theme::FONT_SANS
        };
        font(family)
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = utf16_range_to_utf8(&self.content, range_utf16);
        *adjusted_range = Some(utf8_range_to_utf16(&self.content, range.clone()));
        Some(self.content[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: utf8_range_to_utf16(&self.content, self.selected_range.clone()),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .clone()
            .map(|r| utf8_range_to_utf16(&self.content, r))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.take().is_some() {
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
        }
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(raw) = item.text() {
            let clean = normalize_input_text(&raw, self.config.multiline);
            self.replace_text_in_range(None, &clean, window, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .map(|r| utf16_range_to_utf8(&self.content, r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let normalized = normalize_input_text(new_text, self.config.multiline);
        self.replace_utf8_range(range, &normalized, true, cx);
        window.notify_text_input_changed(&self.focus_handle);
        window.notify_text_selection_changed(&self.focus_handle);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .map(|r| utf16_range_to_utf8(&self.content, r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());
        let normalized = normalize_input_text(new_text, self.config.multiline);
        let record_undo = self.marked_range.is_none();
        let start = clamp_utf8_boundary(&self.content, range.start);
        let end = clamp_utf8_boundary(&self.content, range.end.max(start));
        if record_undo {
            self.push_undo_snapshot();
        }
        let mut next = String::with_capacity(self.content.len() - (end - start) + normalized.len());
        next.push_str(&self.content[..start]);
        next.push_str(&normalized);
        next.push_str(&self.content[end..]);
        self.content = next;
        self.marked_range = (!normalized.is_empty()).then_some(start..(start + normalized.len()));
        self.selected_range = match new_selected_range_utf16 {
            Some(rel_utf16) => {
                let rel = utf16_range_to_utf8(&normalized, rel_utf16);
                (start + rel.start)..(start + rel.end)
            }
            None => (start + normalized.len())..(start + normalized.len()),
        };
        self.selection_reversed = false;
        self.preferred_x = None;
        window.notify_text_input_changed(&self.focus_handle);
        window.notify_text_selection_changed(&self.focus_handle);
        cx.emit(TextInputEvent::Change(self.content.clone()));
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let rects = self.selection_bounds_for_range(range_utf16, element_bounds, _window, _cx);
        if let Some(first) = rects.first() {
            return Some(*first);
        }
        Some(Bounds::new(
            element_bounds.origin,
            size(px(1.5), px(self.config.line_height)),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let range = utf16_range_to_utf8(&self.content, range_utf16);
        let Some(layout) = self.last_layout.as_ref() else {
            return vec![Bounds::new(
                element_bounds.origin,
                size(px(1.5), px(self.config.line_height)),
            )];
        };
        if layout.showing_placeholder {
            return vec![Bounds::new(
                element_bounds.origin,
                size(px(1.5), layout.line_height),
            )];
        }
        if range.is_empty() {
            let pos = position_for_byte_in_layout(layout, range.start).unwrap_or_default();
            return vec![Bounds::new(
                point(
                    element_bounds.origin.x + pos.x - layout.scroll_offset.x,
                    element_bounds.origin.y + pos.y - layout.scroll_offset.y,
                ),
                size(px(1.5), layout.line_height),
            )];
        }
        selection_rects_in_layout(layout, range, element_bounds)
    }

    fn character_index_for_point(
        &mut self,
        window_point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let byte_idx = self.byte_index_for_point(window_point);
        Some(utf8_to_utf16_offset(&self.content, byte_idx))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = utf16_range_to_utf8(&self.content, range_utf16);
        self.selection_reversed = false;
        self.preferred_x = None;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .min_w_0()
            .track_focus(&self.focus_handle)
            .key_context("AkortTextInput")
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .child(TextInputElement { input: cx.entity() })
    }
}

struct TextInputElement {
    input: Entity<TextInput>,
}

struct TextInputPrepaint {
    hitbox: Hitbox,
    focus_handle: FocusHandle,
    focused: bool,
    selected_range: Range<usize>,
    caret_offset: usize,
    layout: TextInputLayout,
}

impl Element for TextInputElement {
    type RequestLayoutState = ();
    type PrepaintState = TextInputPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        let input = self.input.clone();
        let layout_id =
            window.request_measured_layout(style, move |known, available, window, cx| {
                let (content, config, font_spec) = {
                    let guard = input.read(cx);
                    (guard.content.clone(), guard.config.clone(), guard.font())
                };
                let width = known
                    .width
                    .or(match available.width {
                        AvailableSpace::Definite(w) => Some(w),
                        AvailableSpace::MinContent | AvailableSpace::MaxContent => None,
                    })
                    .unwrap_or(px(240.0))
                    .max(px(16.0));
                let min_lines = config.min_lines.max(1);
                let max_lines = config.max_lines.max(min_lines);
                let visual_lines = if !config.multiline {
                    1
                } else {
                    let shaped = shape_paragraphs(
                        &content,
                        None,
                        &config,
                        font_spec,
                        theme::INK.hsla(),
                        Some(width),
                        window,
                    );
                    shaped
                        .iter()
                        .map(|p| p.line.wrap_boundaries().len() + 1)
                        .sum::<usize>()
                        .clamp(min_lines, max_lines)
                };
                let height = known
                    .height
                    .unwrap_or_else(|| px(visual_lines as f32 * config.line_height));
                size(width, height)
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let (focus_handle, content, config, marked_range, selected_range, caret_offset, font_spec) = {
            let guard = self.input.read(cx);
            (
                guard.focus_handle.clone(),
                guard.content.clone(),
                guard.config.clone(),
                guard.marked_range.clone(),
                guard.selected_range.clone(),
                guard.caret_offset(),
                guard.font(),
            )
        };
        let focused = focus_handle.is_focused(window);
        let showing_placeholder = content.is_empty() && marked_range.is_none();
        let display_text = if showing_placeholder {
            config.placeholder.as_ref()
        } else {
            content.as_str()
        };
        let text_color = if showing_placeholder {
            theme::TERTIARY.hsla()
        } else {
            theme::INK.hsla()
        };
        let wrap_width = config.multiline.then(|| bounds.size.width.max(px(16.0)));
        let paragraphs = shape_paragraphs(
            display_text,
            if showing_placeholder {
                None
            } else {
                marked_range.as_ref()
            },
            &config,
            font_spec,
            text_color,
            wrap_width,
            window,
        );
        let line_height = px(config.line_height);
        let mut layout = TextInputLayout {
            bounds,
            line_height,
            scroll_offset: Point::default(),
            showing_placeholder,
            paragraphs,
        };
        if !showing_placeholder
            && let Some(caret_pos) = position_for_byte_in_layout(&layout, caret_offset)
        {
            if config.multiline {
                let total_h = layout
                    .paragraphs
                    .last()
                    .map_or(line_height, |p| p.origin_y + p.height);
                let max_scroll_y = (total_h - bounds.size.height).max(px(0.0));
                if caret_pos.y + line_height > bounds.size.height {
                    layout.scroll_offset.y =
                        (caret_pos.y + line_height - bounds.size.height).min(max_scroll_y);
                }
            } else if caret_pos.x + px(4.0) > bounds.size.width {
                layout.scroll_offset.x = (caret_pos.x + px(4.0) - bounds.size.width).max(px(0.0));
            }
        }
        TextInputPrepaint {
            hitbox,
            focus_handle,
            focused,
            selected_range,
            caret_offset,
            layout,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Register GPUI ElementInputHandler strictly inside Element::paint.
        window.handle_input(
            &prepaint.focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        window.set_cursor_style(CursorStyle::IBeam, &prepaint.hitbox);

        let layout = &prepaint.layout;
        let selected_range = prepaint.selected_range.clone();
        let focused = prepaint.focused;
        let caret_offset = prepaint.caret_offset;

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if !layout.showing_placeholder && !selected_range.is_empty() {
                let sel_color = if focused {
                    theme::PRIMARY.alpha(0.35)
                } else {
                    theme::HIGHLIGHT.alpha(0.5)
                };
                for rect in selection_rects_in_layout(layout, selected_range.clone(), bounds) {
                    let mut quad = fill(rect, sel_color);
                    quad.corner_radii = Corners::all(px(2.0));
                    window.paint_quad(quad);
                }
            }

            for para in &layout.paragraphs {
                let origin = point(
                    bounds.origin.x - layout.scroll_offset.x,
                    bounds.origin.y + para.origin_y - layout.scroll_offset.y,
                );
                let _ = para.line.paint(
                    origin,
                    layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }

            if focused && selected_range.is_empty() {
                let caret_local = if layout.showing_placeholder {
                    Point::default()
                } else {
                    position_for_byte_in_layout(layout, caret_offset).unwrap_or_default()
                };
                let caret_h = (layout.line_height - px(4.0)).max(px(12.0));
                let caret_y = bounds.origin.y + caret_local.y - layout.scroll_offset.y
                    + (layout.line_height - caret_h) * 0.5;
                let max_x = (bounds.right() - px(1.5)).max(bounds.left());
                let caret_x = (bounds.origin.x + caret_local.x - layout.scroll_offset.x)
                    .clamp(bounds.left(), max_x);
                let mut quad = fill(
                    Bounds::new(point(caret_x, caret_y), size(px(1.5), caret_h)),
                    theme::ACCENT,
                );
                quad.corner_radii = Corners::all(px(0.75));
                window.paint_quad(quad);
            }
        });

        let saved_layout = std::mem::replace(
            &mut prepaint.layout,
            TextInputLayout {
                bounds,
                line_height: px(theme::size::CONVERSATION_LINE),
                scroll_offset: Point::default(),
                showing_placeholder: true,
                paragraphs: Vec::new(),
            },
        );
        self.input.update(cx, |input, _| {
            input.last_layout = Some(saved_layout);
        });
    }
}

fn shape_paragraphs(
    text: &str,
    marked_range: Option<&Range<usize>>,
    config: &TextInputConfig,
    font_spec: Font,
    color: gpui::Hsla,
    wrap_width: Option<Pixels>,
    window: &Window,
) -> Vec<ShapedParagraph> {
    let font_size = px(config.font_size);
    let line_height = px(config.line_height);
    let mut paragraphs = Vec::new();
    let mut byte_cursor = 0usize;
    let mut y_cursor = px(0.0);

    for raw_line in text.split('\n') {
        let start = byte_cursor;
        let end = start + raw_line.len();
        let runs = build_paragraph_runs(raw_line, start, marked_range, &font_spec, color);
        let shaped = window
            .text_system()
            .shape_text(
                SharedString::from(raw_line.to_owned()),
                font_size,
                &runs,
                wrap_width,
                None,
            )
            .ok()
            .and_then(|mut lines| lines.drain(..).next())
            .unwrap_or_default();
        let visual_count = shaped.wrap_boundaries().len() + 1;
        let height = line_height * visual_count as f32;
        paragraphs.push(ShapedParagraph {
            line: shaped,
            byte_range: start..end,
            origin_y: y_cursor,
            height,
        });
        y_cursor += height;
        byte_cursor = end + 1;
    }

    if paragraphs.is_empty() {
        paragraphs.push(ShapedParagraph {
            line: WrappedLine::default(),
            byte_range: 0..0,
            origin_y: px(0.0),
            height: line_height,
        });
    }

    paragraphs
}

fn build_paragraph_runs(
    line_text: &str,
    line_start: usize,
    marked_range: Option<&Range<usize>>,
    font_spec: &Font,
    color: gpui::Hsla,
) -> Vec<TextRun> {
    if line_text.is_empty() {
        return Vec::new();
    }
    let line_end = line_start + line_text.len();
    let base_run = |len: usize, underline: Option<UnderlineStyle>| TextRun {
        len,
        font: font_spec.clone(),
        color,
        background_color: None,
        underline,
        strikethrough: None,
    };
    let Some(marked) = marked_range else {
        return vec![base_run(line_text.len(), None)];
    };
    let overlap_start = marked.start.max(line_start);
    let overlap_end = marked.end.min(line_end);
    if overlap_start >= overlap_end {
        return vec![base_run(line_text.len(), None)];
    }
    let mut runs = Vec::with_capacity(3);
    if overlap_start > line_start {
        runs.push(base_run(overlap_start - line_start, None));
    }
    runs.push(base_run(
        overlap_end - overlap_start,
        Some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(theme::ACCENT.hsla()),
            wavy: false,
        }),
    ));
    if overlap_end < line_end {
        runs.push(base_run(line_end - overlap_end, None));
    }
    runs
}

fn position_for_byte_in_layout(
    layout: &TextInputLayout,
    byte_offset: usize,
) -> Option<Point<Pixels>> {
    for para in &layout.paragraphs {
        if byte_offset >= para.byte_range.start && byte_offset <= para.byte_range.end {
            let local_idx = byte_offset - para.byte_range.start;
            let local_pos = para
                .line
                .position_for_index(local_idx, layout.line_height)
                .unwrap_or_default();
            return Some(point(local_pos.x, para.origin_y + local_pos.y));
        }
    }
    layout
        .paragraphs
        .last()
        .map(|para| point(px(0.0), para.origin_y))
}

fn byte_index_for_local_point(
    layout: &TextInputLayout,
    content: &str,
    local_point: Point<Pixels>,
) -> usize {
    if layout.paragraphs.is_empty() || content.is_empty() {
        return 0;
    }
    if local_point.y < px(0.0) {
        return 0;
    }
    for para in &layout.paragraphs {
        if local_point.y < para.origin_y + para.height {
            let para_pt = point(
                local_point.x.max(px(0.0)),
                (local_point.y - para.origin_y).max(px(0.0)),
            );
            let local_idx = match para
                .line
                .closest_index_for_position(para_pt, layout.line_height)
            {
                Ok(i) | Err(i) => i,
            };
            return clamp_utf8_boundary(content, para.byte_range.start + local_idx);
        }
    }
    content.len()
}

fn selection_rects_in_layout(
    layout: &TextInputLayout,
    range: Range<usize>,
    bounds: Bounds<Pixels>,
) -> Vec<Bounds<Pixels>> {
    let mut rects = Vec::new();
    for para in &layout.paragraphs {
        if range.end <= para.byte_range.start || range.start > para.byte_range.end {
            continue;
        }
        let sel_start = range.start.max(para.byte_range.start) - para.byte_range.start;
        let sel_end = range.end.min(para.byte_range.end) - para.byte_range.start;
        let spans_newline = range.end > para.byte_range.end;
        if sel_start == sel_end && !spans_newline {
            continue;
        }
        let mut row_start_idx = 0usize;
        let mut row_ends: Vec<usize> = para
            .line
            .wrap_boundaries()
            .iter()
            .map(|wb| para.line.runs()[wb.run_ix].glyphs[wb.glyph_ix].index)
            .collect();
        row_ends.push(para.line.len());

        for (row_ix, row_end_idx) in row_ends.into_iter().enumerate() {
            let row_sel_start = sel_start.max(row_start_idx);
            let row_sel_end = sel_end.min(row_end_idx);
            let include_eol =
                spans_newline && row_end_idx == para.line.len() && sel_start <= row_end_idx;
            if row_sel_start < row_sel_end || include_eol {
                let row_origin_x = para.line.unwrapped_layout.x_for_index(row_start_idx);
                let x0 = para.line.unwrapped_layout.x_for_index(row_sel_start) - row_origin_x;
                let mut x1 = para.line.unwrapped_layout.x_for_index(row_sel_end) - row_origin_x;
                if include_eol {
                    x1 = (x1 + px(6.0)).max(x0 + px(6.0));
                }
                let y = bounds.origin.y + para.origin_y + layout.line_height * row_ix as f32
                    - layout.scroll_offset.y;
                rects.push(Bounds::new(
                    point(bounds.origin.x + x0 - layout.scroll_offset.x, y),
                    size((x1 - x0).max(px(2.0)), layout.line_height),
                ));
            }
            row_start_idx = row_end_idx;
        }
    }
    rects
}

fn advance_chars(text: &str, start: usize, end: usize, cols: usize) -> usize {
    let slice = &text[start..end];
    match slice.char_indices().nth(cols) {
        Some((rel, _)) => start + rel,
        None => end,
    }
}

#[derive(Default)]
struct TextInputRegistry {
    inputs: HashMap<String, Entity<TextInput>>,
}

impl Global for TextInputRegistry {}

pub fn input_for(key: &str, config: TextInputConfig, cx: &mut App) -> Entity<TextInput> {
    if let Some(existing) = cx
        .try_global::<TextInputRegistry>()
        .and_then(|reg| reg.inputs.get(key))
        .cloned()
    {
        if existing.read(cx).config != config {
            existing.update(cx, |input, cx| input.set_config(config, cx));
        }
        return existing;
    }
    let entity = cx.new(|cx| TextInput::new(config, cx));
    cx.default_global::<TextInputRegistry>()
        .inputs
        .insert(key.to_owned(), entity.clone());
    entity
}

pub fn is_any_text_input_focused(window: &Window, cx: &App) -> bool {
    cx.try_global::<TextInputRegistry>().is_some_and(|reg| {
        reg.inputs
            .values()
            .any(|entity| entity.read(cx).is_focused(window))
    })
}

pub fn prune_text_inputs(prefix: &str, keep_key: Option<&str>, cx: &mut App) {
    let has_stale = cx.try_global::<TextInputRegistry>().is_some_and(|reg| {
        reg.inputs
            .keys()
            .any(|key| key.starts_with(prefix) && keep_key != Some(key.as_str()))
    });
    if !has_stale {
        return;
    }
    cx.global_mut::<TextInputRegistry>()
        .inputs
        .retain(|key, _| !key.starts_with(prefix) || keep_key == Some(key.as_str()));
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    use super::*;

    #[test]
    fn utf16_utf8_round_trips_ascii_accented_cjk_and_emoji() {
        let sample = "Hi café 日本語 🚀 end";
        for (byte_idx, _) in sample.char_indices() {
            let utf16 = utf8_to_utf16_offset(sample, byte_idx);
            assert_eq!(utf16_to_utf8_offset(sample, utf16), byte_idx);
        }
        let full_u16 = sample.encode_utf16().count();
        assert_eq!(utf8_to_utf16_offset(sample, sample.len()), full_u16);
        assert_eq!(utf16_to_utf8_offset(sample, full_u16), sample.len());

        let rocket_byte = sample.find('🚀').unwrap();
        let rocket_u16 = utf8_to_utf16_offset(sample, rocket_byte);
        assert_eq!(
            utf8_range_to_utf16(sample, rocket_byte..(rocket_byte + '🚀'.len_utf8())),
            rocket_u16..(rocket_u16 + 2)
        );
        assert_eq!(
            utf16_range_to_utf8(sample, rocket_u16..(rocket_u16 + 2)),
            rocket_byte..(rocket_byte + '🚀'.len_utf8())
        );
        assert_eq!(utf16_to_utf8_offset(sample, rocket_u16 + 1), rocket_byte);
    }

    #[gpui::test]
    fn editing_word_delete_undo_redo_and_composer_key_rules(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_window, cx| {
            TextInput::new(TextInputConfig::composer("Ask anything…"), cx)
        });
        let mut events = cx.events(&input);
        focus_and_draw(&input, cx);

        cx.simulate_input("hello world");
        assert_eq!(
            input.read_with(cx, |i, _| i.text().to_owned()),
            "hello world"
        );

        cx.simulate_keystrokes("backspace");
        assert_eq!(
            input.read_with(cx, |i, _| i.text().to_owned()),
            "hello worl"
        );

        let word_bs = if cfg!(target_os = "macos") {
            "alt-backspace"
        } else {
            "ctrl-backspace"
        };
        cx.simulate_keystrokes(word_bs);
        assert_eq!(input.read_with(cx, |i, _| i.text().to_owned()), "hello ");

        let undo_key = if cfg!(target_os = "macos") {
            "cmd-z"
        } else {
            "ctrl-z"
        };
        let redo_key = if cfg!(target_os = "macos") {
            "cmd-shift-z"
        } else {
            "ctrl-shift-z"
        };
        cx.simulate_keystrokes(undo_key);
        assert_eq!(
            input.read_with(cx, |i, _| i.text().to_owned()),
            "hello worl"
        );
        cx.simulate_keystrokes(redo_key);
        assert_eq!(input.read_with(cx, |i, _| i.text().to_owned()), "hello ");

        // Drain Change events before asserting Enter/Shift+Enter/Ctrl+Enter events.
        while events.try_recv().is_ok() {}

        cx.simulate_keystrokes("shift-enter");
        assert_eq!(input.read_with(cx, |i, _| i.text().to_owned()), "hello \n");
        let shift_evts: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(shift_evts, vec![TextInputEvent::Change("hello \n".into())]);

        cx.simulate_keystrokes("enter");
        let enter_evts: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(enter_evts, vec![TextInputEvent::Submit]);

        let secondary_key = if cfg!(target_os = "macos") {
            "cmd-enter"
        } else {
            "ctrl-enter"
        };
        cx.simulate_keystrokes(secondary_key);
        let secondary_evts: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(secondary_evts, vec![TextInputEvent::SecondarySubmit]);

        let tertiary_key = if cfg!(target_os = "macos") {
            "cmd-shift-enter"
        } else {
            "ctrl-shift-enter"
        };
        cx.simulate_keystrokes(tertiary_key);
        let tertiary_evts: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert_eq!(tertiary_evts, vec![TextInputEvent::TertiarySubmit]);
    }

    struct HostView(Entity<TextInput>);

    impl Render for HostView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(320.0)).child(self.0.clone())
        }
    }

    #[gpui::test]
    fn single_line_flattens_paste_and_registry_tracks_focus_and_pruning(cx: &mut TestAppContext) {
        let (host, vcx) = cx.add_window_view(|_window, cx| {
            HostView(input_for(
                "search:main",
                TextInputConfig::single_line("Search…"),
                cx,
            ))
        });
        let input = host.read_with(vcx, |h, _| h.0.clone());
        focus_and_draw(&input, vcx);

        vcx.update(|window, cx| {
            assert!(is_any_text_input_focused(window, cx));
            input.update(cx, |i, cx| {
                i.paste(
                    ClipboardItem::new_string("line1\r\nline2\nline3".into()),
                    window,
                    cx,
                );
            });
            assert_eq!(input.read(cx).text(), "line1 line2 line3");

            let _other = input_for("search:stale", TextInputConfig::single_line("Old"), cx);
            prune_text_inputs("search:", Some("search:main"), cx);
            assert!(
                cx.global::<TextInputRegistry>()
                    .inputs
                    .contains_key("search:main")
            );
            assert!(
                !cx.global::<TextInputRegistry>()
                    .inputs
                    .contains_key("search:stale")
            );
        });
    }

    #[gpui::test]
    fn a_reset_input_cannot_be_undone(cx: &mut TestAppContext) {
        let config = TextInputConfig::single_line("Code");
        let input = cx.new(|cx| TextInput::new(config, cx));
        for emptied_first in [false, true] {
            input.update(cx, |input, cx| {
                input.set_text("secret", cx);
                if emptied_first {
                    input.clear(cx);
                }
                input.reset(cx);
                assert!(!input.undo(cx) && !input.redo(cx) && input.is_empty());
            });
        }
    }

    #[test]
    fn global_shortcuts_always_bubble() {
        for spec in [
            "escape",
            "ctrl-k",
            "cmd-k",
            "ctrl-b",
            "ctrl-n",
            "ctrl-m",
            "ctrl-,",
            "ctrl-1",
            "ctrl-6",
            "ctrl-0",
            "ctrl-=",
            "ctrl--",
            "ctrl-shift-p",
            "ctrl-shift-.",
            "ctrl-shift-o",
        ] {
            let ks = Keystroke::parse(spec).expect("valid keystroke");
            assert!(
                is_bubbled_global_shortcut(&ks),
                "`{spec}` must bubble to RootView"
            );
        }
        for spec in [
            "ctrl-a",
            "ctrl-c",
            "ctrl-v",
            "ctrl-x",
            "ctrl-z",
            "ctrl-enter",
        ] {
            let ks = Keystroke::parse(spec).expect("valid keystroke");
            assert!(
                !is_bubbled_global_shortcut(&ks),
                "`{spec}` is owned by TextInput"
            );
        }
    }

    fn focus_and_draw(input: &Entity<TextInput>, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            input.update(cx, |i, cx| i.focus(window, cx));
        });
        cx.run_until_parked();
    }
}
