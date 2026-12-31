//! Pure rich-markdown parsing, syntax highlighting, inert Mermaid/HTML/SVG blocks, and workspace file links.

mod body;
mod cache;
mod code;
mod link_tooltip;
mod media_blocks;
mod mermaid;
mod paragraph;
mod parse;
mod prepare;
mod syntax;
mod table;
#[cfg(test)]
mod tests;

pub use cache::{MAX_RICH_TEXT_CACHE_ENTRIES, RichTextCache, begin_rich_text_frame};
pub use mermaid::parse_inert_mermaid;
pub use parse::{
    DiffLine, DiffLineKind, MermaidDiagram, MermaidEdge, MermaidNode, SequenceMessage,
    SyntaxTokenKind, TableAlign, parse_rich_blocks,
};
pub use syntax::highlight_code_line;

pub(crate) use body::BodyText;
pub(crate) use cache::message_source;
pub(crate) use parse::{
    After, Carry, MAX_PICTURE_BYTES, NOTHING_OPEN, Reading, RichPart, SeenLine, may_begin_pair,
    read_text,
};
#[cfg(test)]
pub(crate) use parse::{Joint, Open};

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Entity, FontWeight, Global, HighlightStyle,
    ImageSource, InteractiveElement, IntoElement, ObjectFit, ParentElement, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, StyledImage as _, StyledText, TextAlign,
    WindowId, div, img, prelude::FluentBuilder as _, px,
};

use crate::chat_view::{ChatView, CodeBlock};
use akort_ui_design::design_inspector::akdesign::AkDesignSource;
use akort_ui_kit::components;
use akort_ui_kit::markdown::{
    self, Block, Inline, Line, LineBreaks, Mark, MarkKind, Prose, SourceText,
};
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::DesktopSession;

use super::copy_button::CopyButton;
use super::design_card;
use super::link_open;
use super::links;
use super::media;
use super::overlays;
use super::row_height::RowRef;
use super::sanitize::{self, InertHtmlResult, SanitizeViolation};
use super::selectable_text;
use body::{Edges, PreparedFrom};
use cache::cached_rich_message;
use code::{code_scroll, render_code_block, render_diff_block};
use media_blocks::{render_inert_html_block, render_inline_svg_block, security_banner};
use mermaid::render_mermaid_inert;
use paragraph::{BodyStyle, build_selectable_text, render_plain, render_prose};
use prepare::{
    PreparedCode, PreparedDiff, PreparedRichBlock, PreparedRichMessage, PreparedTable, ProseKind,
    ProseText, prepare_rich_message,
};
use table::render_table_block;

/// The message a body belongs to, and the conversation that keeps what the reader did in it.
#[derive(Clone, Copy)]
pub(crate) struct BodyRow<'a> {
    pub(crate) view: &'a Entity<ChatView>,
    pub(crate) thread_id: &'a str,
    pub(crate) item_key: &'a str,
}

/// What a rendered body may act on: open links, fetch designs, show overlays. Inert bodies have none.
struct LiveScope<'a> {
    session: &'a DesktopSession,
    entity: Entity<DesktopSession>,
    target: Option<&'a akort_ui_session::session::AgentTarget>,
    root: Option<PathBuf>,
    window_id: Option<WindowId>,
    row: Option<BodyRow<'a>>,
}

impl LiveScope<'_> {
    fn row_ref(&self) -> Option<RowRef> {
        self.row.map(|row| RowRef::new(row.thread_id, row.item_key))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RichBlock {
    Paragraph(SourceText),
    Heading {
        level: usize,
        text: SourceText,
    },
    Item {
        depth: usize,
        /// As shown: a bullet, or the number with its dot.
        marker: String,
        text: SourceText,
    },
    Quote(SourceText),
    Rule,
    CodeBlock {
        language: Option<String>,
        code: SourceText,
    },
    DiffBlock {
        lines: Vec<DiffLine>,
    },
    TableBlock {
        headers: Vec<SourceText>,
        alignments: Vec<TableAlign>,
        rows: Vec<Vec<SourceText>>,
    },
    MermaidBlock {
        source: String,
    },
    InertHtmlBlock {
        raw: String,
    },
    InertSvgBlock {
        raw: String,
    },
    AkDesignBlock {
        language: String,
        source: String,
    },
}

/// The place of a block in its message, and how the message is drawn.
#[derive(Clone, Copy)]
struct BlockScope<'a> {
    live: Option<&'a LiveScope<'a>>,
    message_key: &'a str,
    block_idx: usize,
    style: BodyStyle,
}

impl<'a> BlockScope<'a> {
    /// The row whose text can be selected.
    fn selection(&self) -> Option<BodyRow<'a>> {
        self.live.and_then(|live| live.row)
    }
}

fn render_prepared_block(
    scope: BlockScope<'_>,
    block: &PreparedRichBlock,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let BlockScope {
        live,
        message_key,
        block_idx,
        style: BodyStyle { bump, .. },
    } = scope;
    let selection = scope.selection();
    match block {
        PreparedRichBlock::Prose(kind, text) => render_prose(scope, kind, text, cx),
        PreparedRichBlock::Rule => div()
            .debug_selector(|| format!("rich-rule-{message_key}-{block_idx}"))
            .py(px(4.0))
            .child(components::hairline_h())
            .into_any_element(),
        PreparedRichBlock::Code(code) => {
            let scroll = code_scroll(live, block_idx, cx);
            render_code_block(message_key, block_idx, code, bump, selection, scroll)
        }
        PreparedRichBlock::Diff(diff) => {
            let scroll = code_scroll(live, block_idx, cx);
            render_diff_block(message_key, block_idx, diff, bump, selection, scroll)
        }
        PreparedRichBlock::Table(table) => render_table_block(block_idx, table, bump, selection),
        PreparedRichBlock::MermaidOk(diagram) => render_mermaid_inert(diagram, bump),
        PreparedRichBlock::MermaidBlocked(reason) => {
            security_banner("circle-x", "Mermaid blocked", reason.clone(), bump)
        }
        PreparedRichBlock::Html(inspected) => render_inert_html_block(inspected, bump),
        PreparedRichBlock::SvgSanitized(sanitized) => {
            render_inline_svg_block(message_key, block_idx, sanitized, bump, live, cx)
        }
        PreparedRichBlock::SvgBlocked(reason) => {
            security_banner("circle-x", "SVG blocked", reason.clone(), bump)
        }
        PreparedRichBlock::AkDesign(src) => match live {
            Some(live) => design_card::render_inline_design_card(
                live.session,
                &live.entity,
                live.target,
                format!("fence-{message_key}-{block_idx}"),
                live.row_ref(),
                src,
                bump,
                cx,
            ),
            None => design_card::render_inert_design_card(
                format!("fence-{message_key}-{block_idx}"),
                src,
                bump,
            ),
        },
    }
}

/// Space above a block: items of one list stand close together, a heading apart from what it ends.
fn block_gap(previous: &PreparedRichBlock, block: &PreparedRichBlock) -> f32 {
    use PreparedRichBlock::Prose;
    match (previous, block) {
        (Prose(ProseKind::Item { .. }, _), Prose(ProseKind::Item { .. }, _)) => 4.0,
        (_, Prose(ProseKind::Heading { .. }, _)) => 14.0,
        _ => 8.0,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_body_in_row<'a>(
    session: &DesktopSession,
    target: Option<&akort_ui_session::session::AgentTarget>,
    message_key: &str,
    row: BodyRow<'_>,
    text: impl Into<BodyText<'a>>,
    body_color: theme::Token,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_rich_message_body_inner(
        session,
        target,
        message_key,
        text,
        body_color,
        bump,
        window_id,
        Some(row),
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn render_rich_message_body_for_target(
    session: &DesktopSession,
    target: Option<&akort_ui_session::session::AgentTarget>,
    message_key: &str,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_rich_message_body_inner(
        session,
        target,
        message_key,
        text,
        body_color,
        bump,
        window_id,
        None,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_rich_message_body_inner<'a>(
    session: &DesktopSession,
    target: Option<&akort_ui_session::session::AgentTarget>,
    message_key: &str,
    text: impl Into<BodyText<'a>>,
    body_color: theme::Token,
    bump: f32,
    window_id: Option<WindowId>,
    row: Option<BodyRow<'_>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let live = LiveScope {
        session,
        entity: cx.entity(),
        target,
        root: links::workspace_root_for_target(session, target, cx),
        window_id,
        row,
    };
    render_body(Some(&live), message_key, text, body_color, bump, cx)
}

/// Text from outside a conversation: nothing in it may reach the daemon, a thread, or the agent's workspace.
pub fn render_inert_rich_body(
    message_key: &str,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_body(None, message_key, text, body_color, bump, cx)
}

fn render_body<'a>(
    live: Option<&LiveScope<'_>>,
    message_key: &str,
    text: impl Into<BodyText<'a>>,
    body_color: theme::Token,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let prepared = cached_rich_message(message_key, text, cx);
    let style = BodyStyle { body_color, bump };
    if let Some(text) = prepared.plain() {
        let selection = live.and_then(|live| live.row);
        return render_plain(message_key, &text, style, selection);
    }

    let mut column = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .text_size(px(14.0 + bump))
        .line_height(px(21.7 + bump))
        .text_color(body_color);
    for (idx, block) in prepared.blocks.iter().enumerate() {
        let before = idx.checked_sub(1).map(|before| &prepared.blocks[before]);
        let gap = before.map_or(0.0, |before| block_gap(before, block));
        let scope = BlockScope {
            live,
            message_key,
            block_idx: idx,
            style,
        };
        let block = render_prepared_block(scope, block, cx);
        let slot = div().w_full().min_w_0().pt(px(gap));
        column = column.child(slot.child(block));
    }
    column.into_any_element()
}
