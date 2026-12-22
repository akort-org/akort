//! Pure rich-markdown parsing, syntax highlighting, inert Mermaid/HTML/SVG blocks, and workspace file links.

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

use crate::components;
use crate::session::DesktopSession;
use crate::theme::{self, AgentState};
use crate::views::chat_view::{ChatView, CodeBlock};
use crate::views::design_inspector::akdesign::AkDesignSource;

use super::design_card;
use super::link_open;
use super::links;
use super::media;
use super::overlays;
use super::row_height::RowRef;
use super::sanitize::{self, InertHtmlResult, SanitizeViolation};
use super::selectable_text;

/// The message a body belongs to, and the conversation that keeps what the reader did in it.
#[derive(Clone, Copy)]
pub(crate) struct BodyRow<'a> {
    pub(crate) view: Option<&'a Entity<ChatView>>,
    pub(crate) thread_id: &'a str,
    pub(crate) item_key: &'a str,
    pub(crate) is_selectable: bool,
}

/// What a rendered body may act on: open links, fetch designs, show overlays. Inert bodies have none.
struct LiveScope<'a> {
    session: &'a DesktopSession,
    entity: Entity<DesktopSession>,
    target: Option<&'a crate::session::AgentTarget>,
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

struct RichTextCacheEntry {
    message: Arc<PreparedRichMessage>,
    last_used_gen: u64,
}

#[derive(Default)]
pub struct RichTextCache {
    entries: HashMap<(u64, usize, String), RichTextCacheEntry>,
    lru: Vec<(u64, usize, String)>,
    frame_gen: u64,
}

impl Global for RichTextCache {}

pub const MAX_RICH_TEXT_CACHE_ENTRIES: usize = 256;

fn hash_text_bytes(text: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

impl RichTextCache {
    pub fn begin_frame(&mut self) {
        self.frame_gen = self.frame_gen.wrapping_add(1);
    }

    fn get(&mut self, text: &str) -> Option<Arc<PreparedRichMessage>> {
        let key = (hash_text_bytes(text), text.len(), text.to_owned());
        let frame_gen = self.frame_gen;
        let entry = self.entries.get_mut(&key)?;
        entry.last_used_gen = frame_gen;
        let message = Arc::clone(&entry.message);
        self.touch(&key);
        Some(message)
    }

    fn touch(&mut self, key: &(u64, usize, String)) {
        if let Some(pos) = self.lru.iter().position(|existing| existing == key) {
            self.lru.remove(pos);
        }
        self.lru.insert(0, key.clone());
    }

    fn insert(&mut self, text: &str, message: Arc<PreparedRichMessage>) {
        let key = (hash_text_bytes(text), text.len(), text.to_owned());
        let frame_gen = self.frame_gen;
        self.entries.insert(
            key.clone(),
            RichTextCacheEntry {
                message,
                last_used_gen: frame_gen,
            },
        );
        self.touch(&key);
        while self.entries.len() > MAX_RICH_TEXT_CACHE_ENTRIES {
            let pos = self
                .lru
                .iter()
                .rposition(|candidate| {
                    self.entries
                        .get(candidate)
                        .is_some_and(|entry| entry.last_used_gen != frame_gen)
                })
                .unwrap_or_else(|| self.lru.len().saturating_sub(1));
            let evicted = self.lru.remove(pos);
            self.entries.remove(&evicted);
        }
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

pub fn begin_rich_text_frame(cx: &mut App) {
    cx.default_global::<RichTextCache>().begin_frame();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Hunk,
    Addition,
    Deletion,
    Context,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxTokenKind {
    Keyword,
    String,
    Comment,
    Number,
    Type,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MermaidNode {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MermaidEdge {
    pub from: String,
    pub to: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceMessage {
    pub from: String,
    pub to: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MermaidDiagram {
    Flowchart {
        direction: String,
        nodes: Vec<MermaidNode>,
        edges: Vec<MermaidEdge>,
    },
    Sequence {
        participants: Vec<String>,
        messages: Vec<SequenceMessage>,
    },
    State {
        transitions: Vec<MermaidEdge>,
    },
    RawInert {
        header: String,
        lines: Vec<String>,
    },
}

pub fn parse_rich_blocks(text: &str) -> Vec<RichBlock> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut idx = 0;

    let flush_paragraph = |paragraph: &mut Vec<&str>, blocks: &mut Vec<RichBlock>| {
        let joined = paragraph.join("\n");
        paragraph.clear();
        let trimmed = joined.trim_matches('\n').trim();
        if !trimmed.is_empty() {
            blocks.push(RichBlock::Paragraph(trimmed.to_owned()));
        }
    };

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();

        if trimmed.starts_with("```") {
            flush_paragraph(&mut paragraph, &mut blocks);
            let raw_lang = trimmed.trim_start_matches('`').trim();
            let language = raw_lang
                .split_whitespace()
                .next()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let mut code_lines = Vec::new();
            idx += 1;
            while idx < lines.len() && !lines[idx].trim().starts_with("```") {
                code_lines.push(lines[idx]);
                idx += 1;
            }
            if idx < lines.len() {
                idx += 1;
            }
            let lowered = language.as_deref().unwrap_or("").to_ascii_lowercase();
            let joined = code_lines.join("\n");
            match lowered.as_str() {
                "diff" | "patch" => blocks.push(RichBlock::DiffBlock {
                    lines: parse_diff_lines(&code_lines),
                }),
                "mermaid" => blocks.push(RichBlock::MermaidBlock { source: joined }),
                "html" => blocks.push(RichBlock::InertHtmlBlock { raw: joined }),
                "svg" => blocks.push(RichBlock::InertSvgBlock { raw: joined }),
                "akdesign" | "akd" => blocks.push(RichBlock::AkDesignBlock {
                    language: lowered,
                    source: joined,
                }),
                _ => blocks.push(RichBlock::CodeBlock {
                    language,
                    code: joined,
                }),
            }
            continue;
        }

        if is_raw_svg_start(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            let mut raw_lines = vec![line];
            let mut closed = line.to_ascii_lowercase().contains("</svg>");
            idx += 1;
            while idx < lines.len() && !closed {
                raw_lines.push(lines[idx]);
                if lines[idx].to_ascii_lowercase().contains("</svg>") {
                    closed = true;
                }
                idx += 1;
            }
            blocks.push(RichBlock::InertSvgBlock {
                raw: raw_lines.join("\n"),
            });
            continue;
        }

        if is_diff_start(&lines, idx) {
            flush_paragraph(&mut paragraph, &mut blocks);
            let mut diff_lines = Vec::new();
            while idx < lines.len() && is_diff_body_line(lines[idx]) {
                diff_lines.push(lines[idx]);
                idx += 1;
            }
            if !diff_lines.is_empty() {
                blocks.push(RichBlock::DiffBlock {
                    lines: parse_diff_lines(&diff_lines),
                });
            }
            continue;
        }

        if trimmed.contains('|')
            && idx + 1 < lines.len()
            && let Some(alignments) = parse_table_separator(lines[idx + 1])
        {
            let headers = split_table_row(trimmed);
            if !headers.is_empty() && headers.len() == alignments.len() {
                flush_paragraph(&mut paragraph, &mut blocks);
                let mut rows = Vec::new();
                idx += 2;
                while idx < lines.len() {
                    let row_line = lines[idx].trim();
                    if row_line.is_empty() || !row_line.contains('|') || row_line.starts_with("```")
                    {
                        break;
                    }
                    let mut cells = split_table_row(row_line);
                    cells.resize(headers.len(), String::new());
                    cells.truncate(headers.len());
                    rows.push(cells);
                    idx += 1;
                }
                blocks.push(RichBlock::TableBlock {
                    headers,
                    alignments,
                    rows,
                });
                continue;
            }
        }

        if trimmed.is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks);
            idx += 1;
            continue;
        }

        paragraph.push(line);
        idx += 1;
    }

    flush_paragraph(&mut paragraph, &mut blocks);
    blocks
}

fn is_raw_svg_start(trimmed: &str) -> bool {
    trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("<svg"))
}

fn is_diff_start(lines: &[&str], idx: usize) -> bool {
    let trimmed = lines[idx].trim_start();
    if trimmed.starts_with("diff --git ") || trimmed.starts_with("@@ ") {
        return true;
    }
    if trimmed.starts_with("--- ")
        && let Some(next) = lines.get(idx + 1)
    {
        return next.trim_start().starts_with("+++ ");
    }
    false
}

fn is_diff_body_line(line: &str) -> bool {
    if line.trim().is_empty() {
        return false;
    }
    let trimmed = line.trim_start();
    trimmed.starts_with("diff --git ")
        || trimmed.starts_with("index ")
        || trimmed.starts_with("--- ")
        || trimmed.starts_with("+++ ")
        || trimmed.starts_with("@@ ")
        || trimmed.starts_with("\\ No newline")
        || line.starts_with('+')
        || line.starts_with('-')
        || line.starts_with(' ')
}

fn parse_diff_lines(lines: &[&str]) -> Vec<DiffLine> {
    lines
        .iter()
        .map(|raw| {
            let kind = if raw.starts_with("@@") {
                DiffLineKind::Hunk
            } else if raw.starts_with('+') && !raw.starts_with("+++") {
                DiffLineKind::Addition
            } else if raw.starts_with('-') && !raw.starts_with("---") {
                DiffLineKind::Deletion
            } else {
                DiffLineKind::Context
            };
            DiffLine {
                kind,
                text: (*raw).to_owned(),
            }
        })
        .collect()
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let body = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or_else(|| trimmed.strip_prefix('|').unwrap_or(trimmed));
    body.split('|').map(|cell| cell.trim().to_owned()).collect()
}

fn parse_table_separator(line: &str) -> Option<Vec<TableAlign>> {
    if !line.contains('|') && !line.contains('-') {
        return None;
    }
    let cells = split_table_row(line);
    if cells.is_empty() {
        return None;
    }
    let mut alignments = Vec::with_capacity(cells.len());
    for cell in cells {
        let cell = cell.trim();
        if cell.is_empty() {
            return None;
        }
        let left = cell.starts_with(':');
        let right = cell.ends_with(':');
        let core = cell.trim_matches(':');
        if core.is_empty() || !core.chars().all(|c| c == '-') {
            return None;
        }
        alignments.push(match (left, right) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        });
    }
    Some(alignments)
}

fn tokenize_identifier(line: &str, start: usize) -> usize {
    let mut end = start;
    for (rel, ch) in line[start..].char_indices() {
        if ch.is_alphanumeric() || ch == '_' {
            end = start + rel + ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn language_family(language: Option<&str>) -> &'static str {
    match language.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => "rust",
        "ts" | "tsx" | "typescript" => "typescript",
        "js" | "jsx" | "javascript" | "mjs" | "cjs" => "javascript",
        "py" | "python" => "python",
        "go" | "golang" => "go",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "sql" => "sql",
        "bash" | "sh" | "shell" | "zsh" => "bash",
        "css" => "css",
        _ => "plain",
    }
}

fn is_keyword(family: &str, word: &str) -> bool {
    match family {
        "rust" => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "pub"
                | "use"
                | "mod"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "for"
                | "in"
                | "while"
                | "loop"
                | "match"
                | "if"
                | "else"
                | "return"
                | "break"
                | "continue"
                | "where"
                | "async"
                | "await"
                | "move"
                | "const"
                | "static"
                | "unsafe"
                | "extern"
                | "crate"
                | "super"
                | "self"
                | "as"
                | "ref"
                | "type"
                | "dyn"
                | "true"
                | "false"
                | "Some"
                | "None"
                | "Ok"
                | "Err"
        ),
        "typescript" | "javascript" => matches!(
            word,
            "const"
                | "let"
                | "var"
                | "function"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "break"
                | "continue"
                | "class"
                | "extends"
                | "new"
                | "this"
                | "super"
                | "import"
                | "export"
                | "from"
                | "default"
                | "async"
                | "await"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "typeof"
                | "instanceof"
                | "in"
                | "of"
                | "interface"
                | "type"
                | "enum"
                | "implements"
                | "public"
                | "private"
                | "protected"
                | "readonly"
                | "static"
                | "void"
                | "null"
                | "undefined"
                | "true"
                | "false"
                | "as"
                | "is"
                | "keyof"
                | "yield"
                | "delete"
        ),
        "python" => matches!(
            word,
            "def"
                | "class"
                | "return"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "in"
                | "not"
                | "and"
                | "or"
                | "is"
                | "None"
                | "True"
                | "False"
                | "import"
                | "from"
                | "as"
                | "with"
                | "try"
                | "except"
                | "finally"
                | "raise"
                | "lambda"
                | "yield"
                | "async"
                | "await"
                | "pass"
                | "break"
                | "continue"
                | "global"
                | "nonlocal"
                | "assert"
                | "del"
                | "match"
                | "case"
        ),
        "go" => matches!(
            word,
            "func"
                | "package"
                | "import"
                | "var"
                | "const"
                | "type"
                | "struct"
                | "interface"
                | "map"
                | "chan"
                | "go"
                | "defer"
                | "return"
                | "if"
                | "else"
                | "for"
                | "range"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "select"
                | "fallthrough"
                | "goto"
                | "nil"
                | "true"
                | "false"
        ),
        "json" | "toml" => matches!(word, "true" | "false" | "null"),
        "yaml" => matches!(
            word,
            "true" | "false" | "null" | "yes" | "no" | "on" | "off"
        ),
        "sql" => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "VALUES"
                | "UPDATE"
                | "SET"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "ALTER"
                | "DROP"
                | "INDEX"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "INNER"
                | "OUTER"
                | "ON"
                | "AND"
                | "OR"
                | "NOT"
                | "NULL"
                | "AS"
                | "ORDER"
                | "BY"
                | "GROUP"
                | "HAVING"
                | "LIMIT"
                | "OFFSET"
                | "DISTINCT"
                | "UNION"
                | "ALL"
                | "PRIMARY"
                | "KEY"
                | "FOREIGN"
                | "REFERENCES"
                | "DEFAULT"
                | "CASE"
                | "WHEN"
                | "THEN"
                | "ELSE"
                | "END"
        ),
        "bash" => matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "while"
                | "until"
                | "case"
                | "esac"
                | "function"
                | "return"
                | "local"
                | "export"
                | "echo"
                | "exit"
                | "set"
                | "unset"
                | "readonly"
                | "source"
        ),
        _ => false,
    }
}

fn is_type_word(word: &str) -> bool {
    if matches!(
        word,
        "i8" | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "f32"
            | "f64"
            | "usize"
            | "isize"
            | "bool"
            | "str"
            | "void"
            | "number"
            | "string"
            | "boolean"
            | "any"
            | "unknown"
    ) {
        return true;
    }
    word.chars().next().is_some_and(|c| c.is_uppercase())
}

fn comment_prefix(family: &str) -> &'static str {
    match family {
        "python" | "bash" | "yaml" | "toml" => "#",
        "sql" => "--",
        _ => "//",
    }
}

fn scans_block_comments(family: &str) -> bool {
    matches!(family, "rust" | "typescript" | "javascript" | "go" | "css")
}

pub fn highlight_code_line(
    language: Option<&str>,
    line: &str,
) -> Vec<(Range<usize>, SyntaxTokenKind)> {
    let family = language_family(language);
    let comment = comment_prefix(family);
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < line.len() {
        let ch = line[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if line[i..].starts_with(comment) {
            tokens.push((i..line.len(), SyntaxTokenKind::Comment));
            break;
        }
        if scans_block_comments(family)
            && line[i..].starts_with("/*")
            && let Some(end) = line[i + 2..].find("*/")
        {
            let finish = i + 2 + end + 2;
            tokens.push((i..finish, SyntaxTokenKind::Comment));
            i = finish;
            continue;
        }
        if family == "css" && ch == '@' {
            let end = tokenize_identifier(line, i + 1);
            let finish = end.max(i + 1);
            tokens.push((i..finish, SyntaxTokenKind::Keyword));
            i = finish;
            continue;
        }
        if family == "css" && ch == '#' {
            let mut end = i + 1;
            while end < line.len() {
                let c = line[end..].chars().next().unwrap();
                if c.is_ascii_hexdigit() {
                    end += c.len_utf8();
                } else {
                    break;
                }
            }
            if end > i + 1 {
                tokens.push((i..end, SyntaxTokenKind::Number));
                i = end;
                continue;
            }
        }
        if ch == '"' || ch == '\'' || (ch == '`' && family != "rust" && family != "python") {
            if ch == '\''
                && family == "rust"
                && let Some(next) = line[i + 1..].chars().next()
                && next.is_alphabetic()
                && !line[i + 1 + next.len_utf8()..].starts_with('\'')
            {
                i += 1;
                continue;
            }
            let start = i;
            i += ch.len_utf8();
            let mut escaped = false;
            while i < line.len() {
                let c = line[i..].chars().next().unwrap();
                i += c.len_utf8();
                if escaped {
                    escaped = false;
                    continue;
                }
                if c == '\\' {
                    escaped = true;
                    continue;
                }
                if c == ch {
                    break;
                }
            }
            tokens.push((start..i, SyntaxTokenKind::String));
            continue;
        }
        if ch.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < line.len() {
                let c = line[i..].chars().next().unwrap();
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | 'x' | 'X') {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            tokens.push((start..i, SyntaxTokenKind::Number));
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let end = tokenize_identifier(line, i);
            let word = &line[i..end];
            if is_keyword(family, word) {
                tokens.push((i..end, SyntaxTokenKind::Keyword));
            } else if is_type_word(word) {
                tokens.push((i..end, SyntaxTokenKind::Type));
            }
            i = end;
            continue;
        }
        i += ch.len_utf8();
    }
    tokens
}

fn highlight_style_for(kind: SyntaxTokenKind) -> HighlightStyle {
    let color = match kind {
        SyntaxTokenKind::Keyword => theme::ACCENT,
        SyntaxTokenKind::String => theme::BRAND,
        SyntaxTokenKind::Comment => theme::TERTIARY,
        SyntaxTokenKind::Number => AgentState::Running.color(),
        SyntaxTokenKind::Type => theme::FOCUS,
    };
    HighlightStyle {
        color: Some(color.hsla()),
        ..Default::default()
    }
}

fn inline_code_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`'
            && let Some(rel) = text[i + 1..].find('`')
        {
            let end = i + 1 + rel;
            if end > i + 1 {
                ranges.push(i + 1..end);
            }
            i = end + 1;
            continue;
        }
        i += text[i..].chars().next().unwrap().len_utf8();
    }
    ranges
}

fn activate_paragraph_link(
    raw: &str,
    resolve_root: Option<&Path>,
    click_target: Option<&crate::session::AgentTarget>,
    entity: &Entity<DesktopSession>,
    cx: &mut App,
) {
    if let Some(rel_path) = links::normalize_design_rel_path_for_root(resolve_root, raw) {
        let target_for_click = click_target.cloned();
        entity.update(cx, |session, cx| {
            let (scoped_target, project_id) =
                session.build_preview_target_for_agent(target_for_click.as_ref());
            crate::views::details::open_design_inspector_akdesign_with_target(
                session,
                AkDesignSource::WorkspaceFile {
                    project_id,
                    rel_path,
                },
                Some(scoped_target),
                cx,
            );
        });
        return;
    }
    let Some(root) = resolve_root else {
        return;
    };
    let root = root.to_path_buf();
    let raw = raw.to_owned();
    entity.update(cx, |_, cx| link_open::open_verified_link(root, raw, cx));
}

fn build_selectable_text(
    sel: BodyRow<'_>,
    block_id: String,
    styled: StyledText,
    full_text: &str,
) -> selectable_text::SelectableText {
    let eid = ElementId::Name(SharedString::from(format!(
        "selectable-text-{}-{block_id}",
        sel.thread_id
    )));
    selectable_text::SelectableText::new(
        eid,
        sel.thread_id,
        sel.item_key,
        block_id,
        styled,
        full_text,
    )
    .in_view(sel.view)
}

#[allow(clippy::too_many_arguments)]
fn render_paragraph(
    live: Option<&LiveScope<'_>>,
    message_key: &str,
    block_idx: usize,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let code_ranges = inline_code_ranges(text);
    let mut clickable: Vec<(Range<usize>, String)> = Vec::new();
    let mut design_paths: Vec<String> = Vec::new();
    let root = live.and_then(|live| live.root.as_deref());
    if let Some(root) = root {
        for (range, token) in links::extract_file_line_tokens(text) {
            if code_ranges
                .iter()
                .any(|code| code.start < range.end && range.start < code.end)
            {
                continue;
            }
            if links::validate_workspace_file_link_lexical(root, &token).is_ok() {
                clickable.push((range, token));
            }
        }
    }
    let design_tokens = live
        .map(|_| links::extract_design_file_tokens_for_root(text, root))
        .unwrap_or_default();
    for (range, token) in design_tokens {
        let Some(rel) = links::normalize_design_rel_path_for_root(root, &token) else {
            continue;
        };
        if !design_paths.contains(&rel) {
            design_paths.push(rel);
        }
        let overlaps_code = code_ranges
            .iter()
            .any(|code| code.start < range.end && range.start < code.end);
        let overlaps_click = clickable
            .iter()
            .any(|(existing, _)| existing.start < range.end && range.start < existing.end);
        if !overlaps_code && !overlaps_click {
            clickable.push((range, token));
        }
    }

    let wrapper = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(14.0 + bump))
        .line_height(px(21.7 + bump))
        .text_color(body_color);

    if code_ranges.is_empty() && clickable.is_empty() && design_paths.is_empty() {
        if let Some(sel) = selection {
            let styled = StyledText::new(SharedString::from(text.to_owned()));
            return selectable_paragraph_element(
                sel,
                format!("{}:p:{block_idx}", sel.item_key),
                styled,
                text,
                body_color,
                bump,
            );
        }
        return wrapper.child(text.to_owned()).into_any_element();
    }

    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    for range in &code_ranges {
        highlights.push((
            range.clone(),
            HighlightStyle {
                color: Some(theme::INK.hsla()),
                background_color: Some(theme::RAISED.hsla()),
                ..Default::default()
            },
        ));
    }
    for (range, _) in &clickable {
        highlights.push((
            range.clone(),
            HighlightStyle {
                color: Some(theme::ACCENT.hsla()),
                underline: Some(UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(theme::ACCENT.hsla()),
                    wavy: false,
                }),
                ..Default::default()
            },
        ));
    }
    highlights.sort_by_key(|(range, _)| range.start);

    let styled = StyledText::new(SharedString::from(text.to_owned())).with_highlights(highlights);
    let styled = if code_ranges.is_empty() {
        styled
    } else {
        styled.with_font_family_overrides(
            code_ranges
                .iter()
                .cloned()
                .map(|range| (range, SharedString::from(theme::FONT_MONO))),
        )
    };

    let Some(live) = live else {
        return wrapper.child(styled).into_any_element();
    };
    let paragraph_el = if clickable.is_empty() {
        if let Some(sel) = selection {
            selectable_paragraph_element(
                sel,
                format!("{}:p:{block_idx}", sel.item_key),
                styled,
                text,
                body_color,
                bump,
            )
        } else {
            wrapper.child(styled).into_any_element()
        }
    } else {
        let entity = live.entity.clone();
        let click_target = live.target.cloned();
        let resolve_root = root.map(Path::to_path_buf);
        if let Some(sel) = selection {
            let block_id = format!("{}:p:{block_idx}", sel.item_key);
            let selectable = build_selectable_text(sel, block_id, styled, text).with_links(
                clickable,
                move |raw, _window, cx| {
                    activate_paragraph_link(
                        raw,
                        resolve_root.as_deref(),
                        click_target.as_ref(),
                        &entity,
                        cx,
                    );
                },
            );
            wrapper.child(selectable).into_any_element()
        } else {
            let click_ranges: Vec<Range<usize>> =
                clickable.iter().map(|(range, _)| range.clone()).collect();
            let linked: Vec<String> = clickable.into_iter().map(|(_, raw)| raw).collect();
            let element_id = ElementId::Name(SharedString::from(format!(
                "rich-link-{message_key}-{block_idx}"
            )));
            let interactive = InteractiveText::new(element_id, styled).on_click(
                click_ranges,
                move |index, _window, cx| {
                    let Some(raw) = linked.get(index).cloned() else {
                        return;
                    };
                    activate_paragraph_link(
                        &raw,
                        resolve_root.as_deref(),
                        click_target.as_ref(),
                        &entity,
                        cx,
                    );
                },
            );
            wrapper.child(interactive).into_any_element()
        }
    };

    if design_paths.is_empty() {
        return paragraph_el;
    }

    let (_, project_id) = live.session.build_preview_target_for_agent(live.target);
    let mut stack = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(paragraph_el);
    for (link_idx, rel_path) in design_paths.into_iter().take(4).enumerate() {
        let card_key = format!("link-{message_key}-{block_idx}-{link_idx}");
        let source = AkDesignSource::WorkspaceFile {
            project_id: project_id.clone(),
            rel_path,
        };
        stack = stack.child(design_card::render_inline_design_card(
            live.session,
            &live.entity,
            live.target,
            card_key,
            live.row_ref(),
            &source,
            bump,
            cx,
        ));
    }
    stack.into_any_element()
}

fn security_banner(
    icon_name: &'static str,
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    bump: f32,
) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::STATUS_RED)
        .border_1()
        .border_color(theme::DANGER.alpha(0.45))
        .child(div().flex_none().pt(px(1.0)).child(components::icon(
            icon_name,
            14.0,
            theme::DANGER,
        )))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, title)
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(components::metadata(theme::size::TRAY_LABEL + bump, detail)),
        )
        .into_any_element()
}

/// Shows lines wider than the block by scrolling; a vertical wheel stays with the conversation.
fn sideways(id: String, lines: gpui::Div, scroll: Option<ScrollHandle>) -> impl IntoElement {
    div()
        .id(SharedString::from(id))
        .flex()
        .w_full()
        .min_w_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .when_some(scroll, |el, scroll| el.track_scroll(&scroll))
        .child(lines)
}

/// The sideways scroll of a block, kept by the conversation while the row is off screen.
fn code_scroll(live: Option<&LiveScope<'_>>, block: usize, cx: &mut App) -> Option<ScrollHandle> {
    let row = live?.row?;
    let item = SharedString::from(row.item_key.to_owned());
    let view = row.view?;
    Some(view.update(cx, |view, _| view.code_scroll(CodeBlock { item, block })))
}

fn render_code_block(
    message_key: &str,
    block_idx: usize,
    language: Option<&str>,
    code: &str,
    bump: f32,
    selection: Option<BodyRow<'_>>,
    scroll: Option<ScrollHandle>,
) -> AnyElement {
    let label = language
        .filter(|s| !s.is_empty())
        .map_or_else(|| "Code".to_owned(), str::to_owned);
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .h(px(26.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(components::icon("file-code", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            label,
        ));

    let mut lines = div()
        .flex_none()
        .min_w_full()
        .flex()
        .flex_col()
        .px(px(10.0))
        .py(px(8.0));

    for (line_idx, line) in code.split('\n').enumerate() {
        let highlights: Vec<(Range<usize>, HighlightStyle)> = highlight_code_line(language, line)
            .into_iter()
            .map(|(range, kind)| (range, highlight_style_for(kind)))
            .collect();
        let styled = if highlights.is_empty() {
            StyledText::new(SharedString::from(line.to_owned()))
        } else {
            StyledText::new(SharedString::from(line.to_owned())).with_highlights(highlights)
        };
        let row = div()
            .flex_none()
            .whitespace_nowrap()
            .font_family(theme::FONT_MONO)
            .text_size(px(theme::size::MONO_LOG + bump))
            .line_height(px(theme::size::MONO_LOG_LINE + bump))
            .text_color(theme::BODY);
        let row = if let Some(sel) = selection {
            let block_id = format!("{}:code:{block_idx}:{line_idx}", sel.item_key);
            row.child(build_selectable_text(sel, block_id, styled, line))
        } else {
            row.child(styled)
        };
        lines = lines.child(row);
    }

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(sideways(
            format!("rich-code-{message_key}-{block_idx}"),
            lines,
            scroll,
        ))
        .into_any_element()
}

fn render_diff_block(
    message_key: &str,
    block_idx: usize,
    lines: &[DiffLine],
    bump: f32,
    selection: Option<BodyRow<'_>>,
    scroll: Option<ScrollHandle>,
) -> AnyElement {
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .h(px(26.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(components::icon("file-diff", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            "Diff",
        ));

    let mut rows = div().flex_none().min_w_full().flex().flex_col().py(px(6.0));

    for (line_idx, line) in lines.iter().enumerate() {
        let (bg, fg) = match line.kind {
            DiffLineKind::Hunk => (None, theme::ACCENT),
            DiffLineKind::Addition => (Some(theme::STATUS_POSITIVE), AgentState::Running.color()),
            DiffLineKind::Deletion => (Some(theme::STATUS_RED), theme::DANGER),
            DiffLineKind::Context => (None, theme::BODY),
        };
        let mut row = div()
            .flex_none()
            .w_full()
            .px(px(10.0))
            .py(px(1.0))
            .whitespace_nowrap()
            .font_family(theme::FONT_MONO)
            .text_size(px(theme::size::MONO_LOG + bump - 0.5))
            .line_height(px(theme::size::MONO_LOG_LINE + bump - 0.5))
            .text_color(fg);
        row = if let Some(sel) = selection {
            let block_id = format!("{}:diff:{block_idx}:{line_idx}", sel.item_key);
            let styled = StyledText::new(SharedString::from(line.text.clone()));
            row.child(build_selectable_text(sel, block_id, styled, &line.text))
        } else {
            row.child(SharedString::from(line.text.clone()))
        };
        if let Some(bg) = bg {
            row = row.bg(bg);
        }
        rows = rows.child(row);
    }

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(sideways(
            format!("rich-diff-{message_key}-{block_idx}"),
            rows,
            scroll,
        ))
        .into_any_element()
}

fn table_align(align: TableAlign) -> TextAlign {
    match align {
        TableAlign::Left => TextAlign::Left,
        TableAlign::Center => TextAlign::Center,
        TableAlign::Right => TextAlign::Right,
    }
}

fn render_table_block(
    block_idx: usize,
    headers: &[String],
    alignments: &[TableAlign],
    rows: &[Vec<String>],
    bump: f32,
    selection: Option<BodyRow<'_>>,
) -> AnyElement {
    let mut header_row = div()
        .flex()
        .flex_row()
        .w_full()
        .min_w_0()
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE);
    for (col, header) in headers.iter().enumerate() {
        let align = alignments
            .get(col)
            .copied()
            .map(table_align)
            .unwrap_or(TextAlign::Left);
        let cell = div()
            .flex_1()
            .min_w_0()
            .px(px(10.0))
            .py(px(6.0))
            .overflow_hidden()
            .text_align(align)
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(theme::size::CHROME_SMALL + bump))
            .line_height(px(16.0 + bump))
            .text_color(theme::INK);
        let cell = if let Some(sel) = selection {
            let block_id = format!("{}:tbl:{block_idx}:h:{col}", sel.item_key);
            let styled = StyledText::new(SharedString::from(header.clone()));
            cell.child(build_selectable_text(sel, block_id, styled, header))
        } else {
            cell.child(SharedString::from(header.clone()))
        };
        header_row = header_row.child(cell);
    }

    let mut body = div().flex().flex_col().w_full().min_w_0();
    for (row_idx, row) in rows.iter().enumerate() {
        let mut row_el = div()
            .flex()
            .flex_row()
            .w_full()
            .min_w_0()
            .bg(if row_idx % 2 == 0 {
                theme::PANEL
            } else {
                theme::RAISED
            });
        for col in 0..headers.len() {
            let cell_text = row.get(col).cloned().unwrap_or_default();
            let align = alignments
                .get(col)
                .copied()
                .map(table_align)
                .unwrap_or(TextAlign::Left);
            let cell = div()
                .flex_1()
                .min_w_0()
                .px(px(10.0))
                .py(px(5.0))
                .overflow_hidden()
                .text_align(align)
                .text_size(px(theme::size::CHROME_SMALL + bump))
                .line_height(px(16.0 + bump))
                .text_color(theme::BODY);
            let cell = if let Some(sel) = selection {
                let block_id = format!("{}:tbl:{block_idx}:{row_idx}:{col}", sel.item_key);
                let styled = StyledText::new(SharedString::from(cell_text.clone()));
                cell.child(build_selectable_text(sel, block_id, styled, &cell_text))
            } else {
                cell.child(SharedString::from(cell_text))
            };
            row_el = row_el.child(cell);
        }
        body = body.child(row_el);
    }

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header_row)
        .child(body)
        .into_any_element()
}

fn mermaid_header_card(title: &str, bump: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .h(px(26.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(components::icon("workflow", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            title.to_owned(),
        ))
}

fn render_mermaid_node_pill(label: &str, bump: f32) -> AnyElement {
    div()
        .flex_none()
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::LINE)
        .text_size(px(theme::size::CHROME_SMALL + bump))
        .text_color(theme::INK)
        .child(SharedString::from(label.to_owned()))
        .into_any_element()
}

fn render_mermaid_edge_row(edge: &MermaidEdge, bump: f32) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .min_w_0()
        .text_size(px(theme::size::CHROME_SMALL + bump))
        .text_color(theme::BODY)
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            edge.from.clone(),
        ))
        .child(components::icon("arrow-right", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            edge.to.clone(),
        ));
    if let Some(label) = edge.label.as_deref().filter(|s| !s.is_empty()) {
        row = row.child(
            div()
                .flex_none()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .bg(theme::RAISED)
                .text_size(px(theme::size::TRAY_LABEL + bump))
                .text_color(theme::MUTED)
                .child(SharedString::from(label.to_owned())),
        );
    }
    row.into_any_element()
}

fn render_mermaid_inert(diagram: &MermaidDiagram, bump: f32) -> AnyElement {
    let card = div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden();

    match diagram {
        MermaidDiagram::Flowchart {
            direction,
            nodes,
            edges,
        } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .p(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::icon("shapes", 12.0, theme::MUTED))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            format!("flowchart {direction}"),
                        )),
                );
            if !nodes.is_empty() {
                let mut pills = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0();
                for node in nodes {
                    pills = pills.child(render_mermaid_node_pill(&node.label, bump));
                }
                body = body.child(pills);
            }
            for edge in edges {
                body = body.child(render_mermaid_edge_row(edge, bump));
            }
            card.child(mermaid_header_card("Mermaid · flowchart", bump))
                .child(body)
                .into_any_element()
        }
        MermaidDiagram::Sequence {
            participants,
            messages,
        } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .min_w_0()
                .p(px(10.0));
            if !participants.is_empty() {
                let mut pills = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0();
                for participant in participants {
                    pills = pills.child(render_mermaid_node_pill(participant, bump));
                }
                body = body.child(pills);
            }
            for message in messages {
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .min_w_0()
                    .text_size(px(theme::size::CHROME_SMALL + bump))
                    .text_color(theme::BODY)
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        message.from.clone(),
                    ))
                    .child(components::icon("arrow-right", 12.0, theme::ACCENT))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        message.to.clone(),
                    ));
                if !message.label.is_empty() {
                    row = row.child(
                        div()
                            .min_w_0()
                            .text_color(theme::MUTED)
                            .child(SharedString::from(message.label.clone())),
                    );
                }
                body = body.child(row);
            }
            card.child(mermaid_header_card("Mermaid · sequence", bump))
                .child(body)
                .into_any_element()
        }
        MermaidDiagram::State { transitions } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .w_full()
                .min_w_0()
                .p(px(10.0));
            for transition in transitions {
                body = body.child(render_mermaid_edge_row(transition, bump));
            }
            card.child(mermaid_header_card("Mermaid · state", bump))
                .child(body)
                .into_any_element()
        }
        MermaidDiagram::RawInert { header, lines } => {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .w_full()
                .min_w_0()
                .p(px(10.0))
                .font_family(theme::FONT_MONO)
                .text_size(px(theme::size::MONO_COUNTER + bump))
                .line_height(px(theme::size::MONO_COUNTER_LINE + bump))
                .text_color(theme::MUTED)
                .child(SharedString::from(truncate_chars(header, 120)));
            for line in lines {
                body = body.child(SharedString::from(truncate_chars(line, 200)));
            }
            card.child(mermaid_header_card("Mermaid · inert source", bump))
                .child(body)
                .into_any_element()
        }
    }
}

fn render_inert_html_block(inspected: &InertHtmlResult, bump: f32) -> AnyElement {
    let violation_count = inspected.violations.len();
    let (header_icon, header_color, badge) = if violation_count == 0 {
        (
            "shield-check",
            theme::ACCENT,
            format!("Inert HTML · {violation_count} violations"),
        )
    } else {
        (
            "triangle",
            theme::RECONNECT,
            format!("Inert HTML · {violation_count} violation(s) blocked in preview"),
        )
    };
    let badge = if violation_count == 0 {
        "Inert HTML · no active content".to_owned()
    } else {
        badge
    };

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w_full()
        .min_w_0()
        .p(px(10.0));
    if !inspected.violations.is_empty() {
        for violation in inspected.violations.iter().take(3) {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .min_w_0()
                    .child(components::icon("circle-x", 11.0, theme::DANGER))
                    .child(
                        components::metadata(theme::size::TRAY_LABEL + bump, violation.to_string())
                            .min_w_0()
                            .truncate(),
                    ),
            );
        }
    }
    let preview_text = if inspected.plain_preview.trim().is_empty() {
        "(no text preview)".to_owned()
    } else {
        truncate_chars(inspected.plain_preview.trim(), 1200)
    };
    body = body.child(
        div()
            .w_full()
            .min_w_0()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(theme::BG)
            .font_family(theme::FONT_MONO)
            .text_size(px(theme::size::MONO_COUNTER + bump))
            .line_height(px(theme::size::MONO_COUNTER_LINE + bump))
            .text_color(theme::BODY)
            .child(SharedString::from(preview_text)),
    );

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .w_full()
        .h(px(26.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(components::icon(header_icon, 12.0, header_color))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    badge,
                )),
        )
        .child(components::icon("code-xml", 12.0, theme::TERTIARY));

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn fit_dimensions(width: u32, height: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let scale = (max_w / w).min(max_h / h).min(1.0);
    ((w * scale).max(1.0), (h * scale).max(1.0))
}

#[allow(clippy::too_many_arguments)]
fn render_inline_svg_block(
    message_key: &str,
    block_idx: usize,
    sanitized: &sanitize::SanitizedSvg,
    bump: f32,
    live: Option<&LiveScope<'_>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let cache_key = media::inline_svg_cache_key(&sanitized.bytes);
    let state =
        media::ensure_inline_svg_decoded(&cache_key, "Inline SVG", sanitized.bytes.clone(), cx);

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .w_full()
        .h(px(26.0))
        .px(px(10.0))
        .bg(theme::RAISED)
        .border_b_1()
        .border_color(theme::LINE)
        .child(components::icon("shapes", 12.0, theme::ACCENT))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            "SVG · sanitized",
        ));

    let body: AnyElement = match state {
        Some(media::MediaLoadState::Ready(item)) => {
            let (dw, dh) = fit_dimensions(item.width, item.height, 420.0, 240.0);
            let preview = item.clone();
            if let Some(image) = item.image.clone() {
                let window_id = live.map(|live| live.window_id);
                div()
                    .id(SharedString::from(format!(
                        "rich-svg-{message_key}-{block_idx}"
                    )))
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(10.0))
                    .when_some(window_id, |el, window_id| {
                        el.cursor_pointer().on_click(cx.listener(
                            move |_, _: &ClickEvent, _, cx| {
                                overlays::open_lightbox_for_window(window_id, preview.clone(), cx);
                                cx.notify();
                            },
                        ))
                    })
                    .child(
                        img(ImageSource::from(image))
                            .w(px(dw))
                            .h(px(dh))
                            .object_fit(ObjectFit::Contain),
                    )
                    .into_any_element()
            } else {
                div()
                    .p(px(10.0))
                    .child(components::metadata(
                        theme::size::TRAY_LABEL + bump,
                        format!(
                            "Decoded preview unavailable · {}×{}",
                            item.width, item.height
                        ),
                    ))
                    .into_any_element()
            }
        }
        Some(media::MediaLoadState::Blocked { name, reason }) => {
            security_banner("circle-x", format!("SVG blocked · {name}"), reason, bump)
        }
        Some(media::MediaLoadState::Failed { name, reason }) => {
            security_banner("circle-x", format!("SVG failed · {name}"), reason, bump)
        }
        Some(media::MediaLoadState::InertHtml { name, preview }) => security_banner(
            "circle-x",
            format!("SVG preview unavailable · {name}"),
            truncate_chars(preview.plain_preview.trim(), 120),
            bump,
        ),
        Some(media::MediaLoadState::Loading) | None => div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .p(px(10.0))
            .child(components::icon("scan-eye", 13.0, theme::MUTED))
            .child(components::metadata(
                theme::size::TRAY_LABEL + bump,
                "Decoding sanitized SVG…",
            ))
            .into_any_element(),
    };

    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE)
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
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

pub fn render_rich_message_body(
    session: &DesktopSession,
    message_key: &str,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_rich_message_body_for_target(
        session,
        None,
        message_key,
        text,
        body_color,
        bump,
        None,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn render_rich_message_body_for_window(
    session: &DesktopSession,
    message_key: &str,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_rich_message_body_inner(
        session,
        None,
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
pub fn render_selectable_assistant_body_for_window(
    session: &DesktopSession,
    message_key: &str,
    thread_id: &str,
    source_item_id: &str,
    text: &str,
    body_color: theme::Token,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let row = BodyRow {
        view: None,
        thread_id,
        item_key: source_item_id,
        is_selectable: true,
    };
    render_body_in_row(
        session,
        None,
        message_key,
        row,
        text,
        body_color,
        bump,
        window_id,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_body_in_row(
    session: &DesktopSession,
    target: Option<&crate::session::AgentTarget>,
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
    target: Option<&crate::session::AgentTarget>,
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
    target: Option<&crate::session::AgentTarget>,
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

pub fn parse_inert_mermaid(source: &str) -> Result<MermaidDiagram, SanitizeViolation> {
    sanitize::sanitize_mermaid_source(source)?;
    let normalized = source.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("%%"))
        .collect();
    let Some((&header, rest)) = lines.split_first() else {
        return Ok(MermaidDiagram::RawInert {
            header: String::new(),
            lines: Vec::new(),
        });
    };
    let lowered = header.to_ascii_lowercase();
    if lowered.starts_with("graph") || lowered.starts_with("flowchart") {
        let direction = header
            .split_whitespace()
            .nth(1)
            .unwrap_or("TD")
            .to_ascii_uppercase();
        let (nodes, edges) = parse_flowchart_lines(&lines[1..]);
        return Ok(MermaidDiagram::Flowchart {
            direction,
            nodes,
            edges,
        });
    }
    if lowered == "sequencediagram" {
        let (participants, messages) = parse_sequence_lines(&lines[1..]);
        return Ok(MermaidDiagram::Sequence {
            participants,
            messages,
        });
    }
    if lowered == "statediagram" || lowered == "statediagram-v2" {
        let transitions = parse_state_lines(&lines[1..]);
        return Ok(MermaidDiagram::State { transitions });
    }
    let _ = rest;
    Ok(MermaidDiagram::RawInert {
        header: header.to_owned(),
        lines: lines[1..].iter().map(|line| (*line).to_owned()).collect(),
    })
}

fn parse_mermaid_node_spec(text: &str) -> (String, String) {
    let trimmed = text.trim();
    let mut id_end = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.') {
            id_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let id = trimmed[..id_end].to_owned();
    let rest = trimmed[id_end..].trim();
    let label = if let Some(open) = rest.chars().next()
        && matches!(open, '[' | '(' | '{' | '>' | '/')
    {
        let close = match open {
            '[' => ']',
            '(' => ')',
            '{' => '}',
            '>' => ']',
            '/' => '/',
            _ => ']',
        };
        let body =
            rest[open.len_utf8()..].trim_end_matches(|c: char| c == close || c.is_whitespace());
        let body = body
            .trim_start_matches(['[', '(', '{', '>', '/'])
            .trim_end_matches([']', ')', '}', '>', '/']);
        let body = body.trim_matches(|c| c == '"' || c == '\'');
        if body.is_empty() {
            id.clone()
        } else {
            body.to_owned()
        }
    } else {
        id.clone()
    };
    (id, label)
}

fn register_mermaid_node(nodes: &mut Vec<MermaidNode>, id: &str, label: &str) {
    if id.is_empty() {
        return;
    }
    if let Some(existing) = nodes.iter_mut().find(|node| node.id == id) {
        if existing.label == existing.id && label != id {
            existing.label = label.to_owned();
        }
        return;
    }
    nodes.push(MermaidNode {
        id: id.to_owned(),
        label: label.to_owned(),
    });
}

fn parse_flowchart_lines(lines: &[&str]) -> (Vec<MermaidNode>, Vec<MermaidEdge>) {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for raw_line in lines {
        let line = raw_line.trim();
        if line.starts_with("subgraph") || line == "end" {
            continue;
        }
        if line.starts_with("click ")
            || line.starts_with("style ")
            || line.starts_with("classDef ")
            || line.starts_with("class ")
            || line.starts_with("linkStyle ")
            || line.starts_with("direction ")
        {
            continue;
        }
        if let Some((left, right)) = split_mermaid_edge(line) {
            let (from, from_label) = parse_mermaid_node_spec(&left.0);
            if !from.is_empty() {
                register_mermaid_node(&mut nodes, &from, &from_label);
            }
            let mut current_from = from;
            let mut current_to = right.0;
            let mut current_label = right
                .1
                .or_else(|| (!left.1.is_empty()).then(|| left.1.clone()));
            loop {
                let (to, to_label) = parse_mermaid_node_spec(&current_to);
                if !to.is_empty() {
                    register_mermaid_node(&mut nodes, &to, &to_label);
                }
                if !current_from.is_empty() && !to.is_empty() {
                    edges.push(MermaidEdge {
                        from: current_from.clone(),
                        to: to.clone(),
                        label: current_label.clone(),
                    });
                }
                let Some((next_left, next_right)) = split_mermaid_edge(&current_to) else {
                    break;
                };
                let (next_from, next_from_label) = parse_mermaid_node_spec(&next_left.0);
                current_from = if next_from.is_empty() { to } else { next_from };
                current_label = next_right
                    .1
                    .or_else(|| (!next_from_label.is_empty()).then_some(next_from_label))
                    .or_else(|| (!next_left.1.is_empty()).then_some(next_left.1.clone()));
                current_to = next_right.0;
            }
            continue;
        }
        let (id, label) = parse_mermaid_node_spec(line);
        register_mermaid_node(&mut nodes, &id, &label);
    }
    (nodes, edges)
}

#[allow(clippy::type_complexity)]
fn split_mermaid_edge(line: &str) -> Option<((String, String), (String, Option<String>))> {
    let patterns = [("-.->", 4usize), ("==>", 3usize), ("-->", 3usize)];
    let mut best: Option<(usize, usize)> = None;
    for (pat, len) in patterns {
        if let Some(pos) = line.find(pat) {
            let replace = best.is_none_or(|(b, _)| pos < b);
            if replace {
                best = Some((pos, len));
            }
        }
    }
    let (pos, len) = best?;
    let left_raw = line[..pos].trim();
    let (from_raw, from_label) = extract_inline_edge_label(left_raw);
    if from_raw.trim().is_empty() {
        return None;
    }
    let mut right_raw = line[pos + len..].trim();
    let mut label: Option<String> = None;
    if right_raw.starts_with('|')
        && let Some(end) = right_raw[1..].find('|')
    {
        let raw_label = right_raw[1..1 + end].trim().trim_matches('"');
        if !raw_label.is_empty() {
            label = Some(raw_label.to_owned());
        }
        right_raw = right_raw[2 + end..].trim();
    }
    Some((
        (from_raw.trim().to_owned(), from_label),
        (right_raw.to_owned(), label),
    ))
}

fn extract_inline_edge_label(raw: &str) -> (String, String) {
    if let Some(start) = raw.find('|')
        && let Some(rel_end) = raw[start + 1..].find('|')
    {
        let end = start + 1 + rel_end;
        let label = raw[start + 1..end].trim().trim_matches('"').to_owned();
        let node = format!("{}{}", &raw[..start], &raw[end + 1..]);
        return (node.trim().to_owned(), label);
    }
    (raw.trim().to_owned(), String::new())
}

fn parse_sequence_lines(lines: &[&str]) -> (Vec<String>, Vec<SequenceMessage>) {
    let mut participants: Vec<String> = Vec::new();
    let mut messages = Vec::new();
    let register = |participants: &mut Vec<String>, name: &str| {
        let name = name.trim();
        if !name.is_empty() && !participants.iter().any(|p| p == name) {
            participants.push(name.to_owned());
        }
    };
    for raw_line in lines {
        let line = raw_line.trim();
        if let Some(rest) = line
            .strip_prefix("participant ")
            .or_else(|| line.strip_prefix("actor "))
        {
            let label = rest
                .split_once(" as ")
                .map_or(rest.trim(), |(_, label)| label.trim());
            register(&mut participants, label);
            continue;
        }
        if line.starts_with("Note ") || line.starts_with("loop ") || line.starts_with("end") {
            continue;
        }
        let patterns = ["-->>", "->>", "-->", "->"];
        let mut found: Option<(usize, usize)> = None;
        for pat in patterns {
            if let Some(pos) = line.find(pat)
                && found.is_none_or(|(best, _)| pos < best)
            {
                found = Some((pos, pat.len()));
            }
        }
        if let Some((pos, len)) = found {
            let from = line[..pos].trim();
            let rest = line[pos + len..].trim();
            let (to_raw, label) = match rest.split_once(':') {
                Some((to, label)) => (to.trim(), label.trim().to_owned()),
                None => (rest, String::new()),
            };
            let to = to_raw.trim();
            if from.is_empty() || to.is_empty() {
                continue;
            }
            register(&mut participants, from);
            register(&mut participants, to);
            messages.push(SequenceMessage {
                from: from.to_owned(),
                to: to.to_owned(),
                label,
            });
        }
    }
    (participants, messages)
}

fn parse_state_lines(lines: &[&str]) -> Vec<MermaidEdge> {
    let mut transitions = Vec::new();
    for raw_line in lines {
        let line = raw_line.trim();
        if line.starts_with("note ") || line.starts_with("state ") || line == "}" {
            continue;
        }
        let Some((from, rest)) = line.split_once("-->") else {
            continue;
        };
        let from = from.trim();
        let (to_raw, label) = match rest.split_once(':') {
            Some((to, label)) => (to.trim(), Some(label.trim().to_owned())),
            None => (rest.trim(), None),
        };
        if from.is_empty() || to_raw.is_empty() {
            continue;
        }
        let label = label.filter(|s| !s.is_empty());
        transitions.push(MermaidEdge {
            from: from.to_owned(),
            to: to_raw.to_owned(),
            label,
        });
    }
    transitions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paragraphs_code_diff_tables_mermaid_html_svg() {
        let text = "Hello `world` at src/lib.rs:12.\n\n```rust\nfn main() {}\n```\n\n```diff\n@@ -1 +1 @@\n-old\n+new\n```\n\n| Name | Count |\n| :--- | ---: |\n| a | 1 |\n\n```mermaid\ngraph TD\nA[Start] -->|go| B(End)\n```\n\n```html\n<p>Hi</p>\n```\n\n```svg\n<svg width=\"10\" height=\"10\"><rect /></svg>\n```";
        let blocks = parse_rich_blocks(text);
        assert!(matches!(blocks[0], RichBlock::Paragraph(_)));
        assert!(matches!(
            blocks[1],
            RichBlock::CodeBlock {
                language: Some(_),
                ..
            }
        ));
        assert!(matches!(blocks[2], RichBlock::DiffBlock { .. }));
        assert!(matches!(blocks[3], RichBlock::TableBlock { .. }));
        assert!(matches!(blocks[4], RichBlock::MermaidBlock { .. }));
        assert!(matches!(blocks[5], RichBlock::InertHtmlBlock { .. }));
        assert!(matches!(blocks[6], RichBlock::InertSvgBlock { .. }));
    }

    #[test]
    fn standalone_diff_and_raw_svg_parse() {
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new";
        let blocks = parse_rich_blocks(diff);
        assert_eq!(blocks.len(), 1);
        let RichBlock::DiffBlock { lines } = &blocks[0] else {
            panic!("expected diff block");
        };
        assert!(lines.iter().any(|l| l.kind == DiffLineKind::Addition));
        assert!(lines.iter().any(|l| l.kind == DiffLineKind::Deletion));

        let svg = "<svg width=\"4\" height=\"4\"><rect /></svg>";
        let blocks = parse_rich_blocks(svg);
        assert!(matches!(blocks[0], RichBlock::InertSvgBlock { .. }));
    }

    #[test]
    fn table_alignment_parses() {
        let blocks = parse_rich_blocks("| a | b | c |\n| :--- | :---: | ---: |\n| 1 | 2 | 3 |");
        let RichBlock::TableBlock {
            headers,
            alignments,
            rows,
        } = &blocks[0]
        else {
            panic!("expected table");
        };
        assert_eq!(
            headers,
            &vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]
        );
        assert_eq!(
            alignments,
            &vec![TableAlign::Left, TableAlign::Center, TableAlign::Right]
        );
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn highlight_handles_multibyte_and_languages() {
        let line = "let s = \"héllo 🚀\"; // ok";
        let tokens = highlight_code_line(Some("rust"), line);
        assert!(tokens.iter().any(|(_, k)| *k == SyntaxTokenKind::Keyword));
        assert!(tokens.iter().any(|(_, k)| *k == SyntaxTokenKind::String));
        assert!(tokens.iter().any(|(_, k)| *k == SyntaxTokenKind::Comment));
        for (range, _) in &tokens {
            assert!(line.is_char_boundary(range.start));
            assert!(line.is_char_boundary(range.end));
        }
        let json = highlight_code_line(Some("json"), "{\"a\": 12, \"b\": true}");
        assert!(json.iter().any(|(_, k)| *k == SyntaxTokenKind::String));
        assert!(json.iter().any(|(_, k)| *k == SyntaxTokenKind::Number));
        let sql = highlight_code_line(Some("sql"), "SELECT * FROM users WHERE id = 1");
        assert!(sql.iter().any(|(_, k)| *k == SyntaxTokenKind::Keyword));
        let py = highlight_code_line(Some("python"), "def f(x): return x # note");
        assert!(py.iter().any(|(_, k)| *k == SyntaxTokenKind::Comment));
    }

    #[test]
    fn mermaid_parser_handles_flow_sequence_state_and_blocks_unsafe() {
        let flow = parse_inert_mermaid("graph TD\nA[Start] -->|go| B(End)").expect("valid");
        let MermaidDiagram::Flowchart { edges, nodes, .. } = flow else {
            panic!("expected flowchart");
        };
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].label.as_deref(), Some("go"));
        assert_eq!(nodes.len(), 2);

        let seq = parse_inert_mermaid("sequenceDiagram\nparticipant A as Alice\nA->>B: hi")
            .expect("valid");
        let MermaidDiagram::Sequence { messages, .. } = seq else {
            panic!("expected sequence");
        };
        assert_eq!(messages.len(), 1);

        let state = parse_inert_mermaid("stateDiagram-v2\nIdle --> Busy : start").expect("valid");
        let MermaidDiagram::State { transitions } = state else {
            panic!("expected state");
        };
        assert_eq!(transitions.len(), 1);

        let raw = parse_inert_mermaid("pie title Pets\n\"Dogs\" : 386").expect("valid");
        assert!(matches!(raw, MermaidDiagram::RawInert { .. }));

        assert!(matches!(
            parse_inert_mermaid("graph TD\nclick A href \"javascript:alert(1)\""),
            Err(SanitizeViolation::DangerousUriScheme(_))
        ));
        assert!(matches!(
            parse_inert_mermaid("graph TD\nA[\"<script>x</script>\"]"),
            Err(SanitizeViolation::ScriptElement)
        ));
    }

    #[test]
    fn inline_code_ranges_do_not_panic() {
        let ranges = inline_code_ranges("a `b 🚀 c` d `unclosed");
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].end - ranges[0].start, "b 🚀 c".len());
    }
}
