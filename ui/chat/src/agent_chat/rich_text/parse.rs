//! Splits markdown text into blocks.

mod carry;
mod reader;

use super::*;
use akort_ui_kit::markdown::{Fence, LineKind, OpenProse};

pub(crate) use carry::{Carry, Joint, NOTHING_OPEN, Open};
pub(crate) use reader::{After, Reading, RichPart, SeenLine, read_text};

/// A larger diagram, page or design is shown as code.
pub(crate) const MAX_PICTURE_BYTES: usize = 512 * 1024;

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
    /// The byte position of the line in the message.
    pub source: usize,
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

/// Prose goes to the shared parser; fences, SVG, diffs and tables are taken out before.
pub fn parse_rich_blocks(text: &str) -> Vec<RichBlock> {
    let reading = read_text(text, &NOTHING_OPEN, &SharedString::default(), false);
    reading.parts.into_iter().map(|part| part.block).collect()
}

impl From<Block> for RichBlock {
    fn from(block: Block) -> Self {
        match block {
            Block::Heading { level, text } => Self::Heading { level, text },
            Block::Paragraph(text) => Self::Paragraph(text),
            Block::Item {
                depth,
                marker,
                text,
            } => Self::Item {
                depth,
                marker,
                text,
            },
            Block::Quote(text) => Self::Quote(text),
            Block::Rule => Self::Rule,
        }
    }
}

fn joined(lines: &[Line<'_>]) -> String {
    let lines: Vec<&str> = lines.iter().map(|line| line.text).collect();
    lines.join("\n")
}

/// The block that `lines` draw as a whole; `None` when they are code.
fn picture(open: &Open, lines: &[Line<'_>]) -> Option<RichBlock> {
    open.picture_opener()?;
    let language = open.language()?.to_ascii_lowercase();
    let source = joined(lines);
    Some(match language.as_str() {
        "mermaid" => RichBlock::MermaidBlock { source },
        "html" => RichBlock::InertHtmlBlock { raw: source },
        "svg" => RichBlock::InertSvgBlock { raw: source },
        _ => RichBlock::AkDesignBlock { language, source },
    })
}

/// The picture whose source several rows hold together.
pub(super) fn whole_picture(open: &Open, source: &str) -> Option<RichBlock> {
    let lines: Vec<Line<'_>> = markdown::lines(source).collect();
    picture(open, &lines)
}

type TableStart<'a> = (Line<'a>, Vec<SourceText>, Vec<TableAlign>);

/// The line under the head, the head and the columns.
fn table_start<'a>(head: Line<'a>, under: Option<Line<'a>>) -> Option<TableStart<'a>> {
    let under = under.filter(|_| head.text.contains('|'))?;
    let columns = parse_table_separator(under)?;
    let headers = split_table_row(head);
    (headers.len() == columns.len()).then_some((under, headers, columns))
}

/// Whether two lines begin a table or a diff together. An `under` that `is_cut_off` counts as long as it still could.
pub(crate) fn may_begin_pair(line: Line<'_>, under: Line<'_>, is_cut_off: bool) -> bool {
    let plus = under.text.trim_start();
    let may_be_diff = line.text.trim_start().starts_with("--- ")
        && (plus.starts_with("+++ ") || (is_cut_off && "+++ ".starts_with(plus)));
    let is_bare = |c: char| c.is_whitespace() || matches!(c, '|' | ':' | '-');
    let may_be_table = if is_cut_off {
        line.text.contains('|') && under.text.chars().all(is_bare)
    } else {
        table_start(line, Some(under)).is_some()
    };
    may_be_diff || may_be_table
}

fn is_raw_svg_start(trimmed: &str) -> bool {
    trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("<svg"))
}

fn is_diff_start(line: Line<'_>, next: Option<Line<'_>>) -> bool {
    let text = line.text.trim_start();
    let has_plus = || next.is_some_and(|next| next.text.trim_start().starts_with("+++ "));
    text.starts_with("diff --git ")
        || text.starts_with("@@ ")
        || (text.starts_with("--- ") && has_plus())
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

fn diff_line(line: Line<'_>) -> DiffLine {
    let raw = line.text;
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
        text: raw.to_owned(),
        source: line.start,
    }
}

fn split_table_row(line: Line<'_>) -> Vec<SourceText> {
    let row = line.trim();
    let row = row.strip_prefix('|').unwrap_or(row);
    let row = row.strip_suffix('|').unwrap_or(row);
    let mut start = 0;
    let cells = row.text.split('|').map(|cell| {
        let range = start..start + cell.len();
        start = range.end + 1;
        row.slice(range).trim().into()
    });
    cells.collect()
}

fn parse_table_separator(line: Line<'_>) -> Option<Vec<TableAlign>> {
    if !line.text.contains(['|', '-']) {
        return None;
    }
    let align = |cell: &SourceText| {
        let dashes = cell.trim_matches(':');
        if dashes.is_empty() || !dashes.bytes().all(|b| b == b'-') {
            return None;
        }
        Some(match (cell.starts_with(':'), cell.ends_with(':')) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        })
    };
    split_table_row(line).iter().map(align).collect()
}
