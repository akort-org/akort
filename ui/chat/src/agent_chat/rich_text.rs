//! Pure rich-markdown parsing, syntax highlighting, inert Mermaid/HTML/SVG blocks, and workspace file links.

mod cache;
mod code;
mod media_blocks;
mod mermaid;
mod paragraph;
mod parse;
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

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Entity, FontWeight, Global, HighlightStyle,
    ImageSource, InteractiveElement, InteractiveText, IntoElement, ObjectFit, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, StyledImage as _, StyledText,
    TextAlign, UnderlineStyle, WindowId, div, img, prelude::FluentBuilder as _, px,
};

use crate::chat_view::{ChatView, CodeBlock};
use akort_ui_design::design_inspector::akdesign::AkDesignSource;
use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::DesktopSession;

use super::design_card;
use super::link_open;
use super::links;
use super::media;
use super::overlays;
use super::row_height::RowRef;
use super::sanitize::{self, InertHtmlResult, SanitizeViolation};
use super::selectable_text;
use code::{code_scroll, render_code_block, render_diff_block};
use media_blocks::{render_inert_html_block, render_inline_svg_block, security_banner};
use mermaid::render_mermaid_inert;
use paragraph::{build_selectable_text, render_paragraph};
use table::render_table_block;

/// The message a body belongs to, and the conversation that keeps what the reader did in it.
#[derive(Clone, Copy)]
pub(crate) struct BodyRow<'a> {
    pub(crate) view: &'a Entity<ChatView>,
    pub(crate) thread_id: &'a str,
    pub(crate) item_key: &'a str,
    pub(crate) is_selectable: bool,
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
    Paragraph(String),
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    DiffBlock {
        lines: Vec<DiffLine>,
    },
    TableBlock {
        headers: Vec<String>,
        alignments: Vec<TableAlign>,
        rows: Vec<Vec<String>>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreparedRichBlock {
    Plain(RichBlock),
    MermaidOk(MermaidDiagram),
    MermaidBlocked(String),
    Html(InertHtmlResult),
    SvgSanitized(Arc<sanitize::SanitizedSvg>),
    SvgBlocked(String),
    AkDesign(AkDesignSource),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreparedRichMessage {
    blocks: Vec<PreparedRichBlock>,
}

fn prepare_rich_block(block: RichBlock) -> PreparedRichBlock {
    match block {
        RichBlock::MermaidBlock { source } => match parse_inert_mermaid(&source) {
            Ok(diagram) => PreparedRichBlock::MermaidOk(diagram),
            Err(violation) => PreparedRichBlock::MermaidBlocked(violation.to_string()),
        },
        RichBlock::InertHtmlBlock { raw } => {
            PreparedRichBlock::Html(sanitize::inspect_html_inert(&raw))
        }
        RichBlock::InertSvgBlock { raw } => match sanitize::sanitize_svg(raw.as_bytes()) {
            Ok(sanitized) => PreparedRichBlock::SvgSanitized(Arc::new(sanitized)),
            Err(violation) => PreparedRichBlock::SvgBlocked(violation.to_string()),
        },
        RichBlock::AkDesignBlock { language, source } => {
            PreparedRichBlock::AkDesign(design_card::fence_design_source(&language, source))
        }
        other => PreparedRichBlock::Plain(other),
    }
}

fn prepare_rich_message(text: &str) -> PreparedRichMessage {
    PreparedRichMessage {
        blocks: parse_rich_blocks(text)
            .into_iter()
            .map(prepare_rich_block)
            .collect(),
    }
}

fn cached_rich_message(text: &str, cx: &mut App) -> Arc<PreparedRichMessage> {
    if let Some(message) = cx.default_global::<RichTextCache>().get(text) {
        return message;
    }
    let message = Arc::new(prepare_rich_message(text));
    cx.default_global::<RichTextCache>()
        .insert(text, Arc::clone(&message));
    message
}

#[allow(clippy::too_many_arguments)]
fn render_prepared_block(
    live: Option<&LiveScope<'_>>,
    message_key: &str,
    block_idx: usize,
    block: &PreparedRichBlock,
    body_color: theme::Token,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    match block {
        PreparedRichBlock::Plain(RichBlock::Paragraph(text)) => render_paragraph(
            live,
            message_key,
            block_idx,
            text,
            body_color,
            bump,
            selection,
            cx,
        ),
        PreparedRichBlock::Plain(RichBlock::CodeBlock { language, code }) => render_code_block(
            message_key,
            block_idx,
            language.as_deref(),
            code,
            bump,
            selection,
            code_scroll(live, block_idx, cx),
        ),
        PreparedRichBlock::Plain(RichBlock::DiffBlock { lines }) => {
            let scroll = code_scroll(live, block_idx, cx);
            render_diff_block(message_key, block_idx, lines, bump, selection, scroll)
        }
        PreparedRichBlock::Plain(RichBlock::TableBlock {
            headers,
            alignments,
            rows,
        }) => render_table_block(block_idx, headers, alignments, rows, bump, selection),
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
        PreparedRichBlock::Plain(
            RichBlock::MermaidBlock { .. }
            | RichBlock::InertHtmlBlock { .. }
            | RichBlock::InertSvgBlock { .. }
            | RichBlock::AkDesignBlock { .. },
        ) => unreachable!("rich media blocks are prepared before render"),
    }
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn has_markdown_or_rich_syntax(text: &str) -> bool {
    if text.contains('\n')
        || text.contains('`')
        || text.contains('|')
        || text.contains('<')
        || text.contains('>')
    {
        return true;
    }
    let trimmed = text.trim_start();
    if trimmed.starts_with("diff --git ")
        || trimmed.starts_with("--- ")
        || trimmed.starts_with("@@ ")
    {
        return true;
    }
    contains_ascii_case_insensitive(text, b".akd")
        || !links::extract_file_line_tokens(text).is_empty()
        || !links::extract_design_file_tokens(text).is_empty()
}

fn selectable_paragraph_element(
    sel: BodyRow<'_>,
    block_id: String,
    styled: StyledText,
    full_text: &str,
    body_color: theme::Token,
    bump: f32,
) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(14.0 + bump))
        .line_height(px(21.7 + bump))
        .text_color(body_color)
        .child(build_selectable_text(sel, block_id, styled, full_text))
        .into_any_element()
}

fn plain_body_element(
    text: &str,
    body_color: theme::Token,
    bump: f32,
    selection: Option<BodyRow<'_>>,
) -> AnyElement {
    if let Some(sel) = selection {
        return selectable_paragraph_element(
            sel,
            format!("{}:p:0", sel.item_key),
            StyledText::new(SharedString::from(text.to_owned())),
            text,
            body_color,
            bump,
        );
    }
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(14.0 + bump))
        .line_height(px(21.7 + bump))
        .text_color(body_color)
        .child(SharedString::from(text.to_owned()))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_body_in_row(
    session: &DesktopSession,
    target: Option<&akort_ui_session::session::AgentTarget>,
    message_key: &str,
    row: BodyRow<'_>,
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
fn render_rich_message_body_inner(
    session: &DesktopSession,
    target: Option<&akort_ui_session::session::AgentTarget>,
    message_key: &str,
    text: &str,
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
    render_body(
        Some(&live),
        message_key,
        text,
        body_color,
        bump,
        row.filter(|row| row.is_selectable),
        cx,
    )
}

/// Text from outside a conversation: nothing in it may reach the daemon, a thread, or the agent's workspace.
pub fn render_inert_rich_body(
    message_key: &str,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_body(None, message_key, text, body_color, bump, None, cx)
}

fn render_body(
    live: Option<&LiveScope<'_>>,
    message_key: &str,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if !has_markdown_or_rich_syntax(text) {
        return plain_body_element(text, body_color, bump, selection);
    }

    let prepared = cached_rich_message(text, cx);
    if prepared.blocks.is_empty() {
        return plain_body_element(text, body_color, bump, selection);
    }

    let mut column = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .text_size(px(14.0 + bump))
        .line_height(px(21.7 + bump))
        .text_color(body_color);
    for (idx, block) in prepared.blocks.iter().enumerate() {
        column = column.child(render_prepared_block(
            live,
            message_key,
            idx,
            block,
            body_color,
            bump,
            selection,
            cx,
        ));
    }
    column.into_any_element()
}
