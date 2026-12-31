//! Splits markdown text into blocks.

use super::*;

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
