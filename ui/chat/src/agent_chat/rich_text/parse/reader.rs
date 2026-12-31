//! Reads one text line by line, from what the text before it left open.

use super::carry::{Take, closes_svg};
use super::*;

/// A block, or the part of one that stands in this text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RichPart {
    pub(crate) block: RichBlock,
    /// Set when the block began in an earlier text.
    pub(crate) joint: Option<Joint>,
    /// Its bytes in the text, without the fences around it.
    pub(crate) source: Range<usize>,
}

/// What is open after a line, as far as a cut behind it minds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum After {
    Nothing,
    Prose,
    Verbatim,
}

/// A line as it was read.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SeenLine<'a> {
    pub(crate) line: Line<'a>,
    /// Behind its line end.
    pub(crate) end: usize,
    pub(crate) has_line_end: bool,
    pub(crate) after: After,
    /// It did not go on with the block before it.
    pub(crate) is_change: bool,
}

#[derive(Debug)]
pub(crate) struct Reading<'a> {
    pub(crate) parts: Vec<RichPart>,
    pub(crate) lines: Vec<SeenLine<'a>>,
    pub(crate) open: Open,
    /// Where the verbatim block ended that was open before this text; `None` while it goes on.
    pub(crate) carried_end: Option<usize>,
}

impl Reading<'_> {
    /// What this text leaves to the next one of its reply.
    pub(crate) fn carry_out(&self, carry_in: &Carry) -> Carry {
        let Some(last) = self.lines.last() else {
            return carry_in.clone();
        };
        if last.has_line_end {
            let joint = match self.open {
                Open::None => Joint::BlankLine,
                _ => Joint::LineBreak,
            };
            let open = self.open.clone();
            return Carry { open, joint };
        }
        // The rest of a heading reads on as a paragraph.
        let is_heading = matches!(last.line.kind(), LineKind::Heading { .. });
        let open = match &self.open {
            Open::None if is_heading => Open::Prose(OpenProse::Paragraph),
            open => open.clone(),
        };
        let joint = Joint::MidLine;
        Carry { open, joint }
    }
}

/// An open block that takes lines as they stand.
struct Body<'a> {
    open: Open,
    joint: Option<Joint>,
    /// The head of a table and the line under it, or the place behind an opening fence.
    begin: Range<usize>,
    headers: Vec<SourceText>,
    lines: Vec<Line<'a>>,
}

impl Body<'_> {
    fn finish(self, is_closed: bool) -> Option<RichPart> {
        let goes_on = self.joint.is_some();
        if goes_on && self.lines.is_empty() {
            return None;
        }
        let last = self.lines.last();
        let end = last.map_or(self.begin.end, |line| line.start + line.text.len());
        let source = self.begin.start..end;
        let is_mid_line = self.joint == Some(Joint::MidLine);
        let is_whole = is_closed && !goes_on && source.len() <= MAX_PICTURE_BYTES;
        let block = match &self.open {
            Open::Table { columns } => table(self.headers, columns, &self.lines, is_mid_line),
            Open::Diff => diff(&self.lines, is_mid_line),
            open if open.language().is_some_and(is_diff_language) => diff(&self.lines, is_mid_line),
            open => is_whole
                .then(|| picture(open, &self.lines))
                .flatten()
                .unwrap_or_else(|| RichBlock::CodeBlock {
                    language: open.language().map(str::to_owned),
                    code: SourceText::from_lines(self.lines.iter().copied()),
                }),
        };
        Some(RichPart {
            block,
            joint: self.joint,
            source,
        })
    }
}

fn is_diff_language(language: &str) -> bool {
    language.eq_ignore_ascii_case("diff") || language.eq_ignore_ascii_case("patch")
}

/// The second half of a line says nothing about its kind.
fn diff(lines: &[Line<'_>], is_mid_line: bool) -> RichBlock {
    let mut lines: Vec<DiffLine> = lines.iter().copied().map(diff_line).collect();
    if is_mid_line && let Some(first) = lines.first_mut() {
        first.kind = DiffLineKind::Context;
    }
    RichBlock::DiffBlock { lines }
}

fn table(
    headers: Vec<SourceText>,
    columns: &[TableAlign],
    lines: &[Line<'_>],
    is_mid_line: bool,
) -> RichBlock {
    let rows = lines.iter().enumerate().map(|(ix, line)| {
        let mut cells = if ix == 0 && is_mid_line {
            vec![(*line).into()]
        } else {
            split_table_row(*line)
        };
        cells.resize_with(columns.len(), SourceText::default);
        cells
    });
    RichBlock::TableBlock {
        headers,
        alignments: columns.to_vec(),
        rows: rows.collect(),
    }
}

struct Reader<'t, 'a> {
    opener: &'t SharedString,
    parts: Vec<RichPart>,
    prose: Prose,
    prose_joint: Option<Joint>,
    body: Option<Body<'a>>,
    carried_end: Option<usize>,
}

impl<'t, 'a> Reader<'t, 'a> {
    fn new(carry: &Carry, opener: &'t SharedString) -> Self {
        let body = carry.open.is_verbatim().then(|| Body {
            open: carry.open.clone(),
            joint: Some(carry.joint),
            begin: 0..0,
            headers: Vec::new(),
            lines: Vec::new(),
        });
        let prose = match carry.open {
            Open::Prose(open) => Prose::resume(open),
            _ => Prose::new(LineBreaks::Kept),
        };
        Self {
            opener,
            parts: Vec::new(),
            prose,
            prose_joint: Some(carry.joint),
            body,
            carried_end: None,
        }
    }

    fn take_prose(&mut self) {
        let blocks = self.prose.take();
        let resumed = self.prose.take_resumed().map(|block| (block, true));
        let blocks = blocks.into_iter().map(|block| (block, false));
        for (block, is_resumed) in resumed.into_iter().chain(blocks) {
            let source = match &block {
                Block::Heading { text, .. }
                | Block::Paragraph(text)
                | Block::Item { text, .. }
                | Block::Quote(text) => text.source_range(),
                Block::Rule => 0..0,
            };
            self.parts.push(RichPart {
                block: block.into(),
                joint: self.prose_joint.filter(|_| is_resumed),
                source,
            });
        }
    }

    fn close(&mut self, at: usize, is_closed: bool) {
        if let Some(body) = self.body.take() {
            if body.joint.is_some() {
                self.carried_end = Some(at);
            }
            self.parts.extend(body.finish(is_closed));
        }
    }

    fn begin(&mut self, open: Open, begin: Range<usize>, headers: Vec<SourceText>) {
        self.take_prose();
        self.body = Some(Body {
            open,
            joint: None,
            begin,
            headers,
            lines: Vec::new(),
        });
    }

    /// Takes a line, and the next one when both begin a table; returns how many.
    fn read(&mut self, line: Line<'a>, end: usize, next: Option<Line<'a>>) -> usize {
        if let Some(body) = &mut self.body {
            match body.open.take(line) {
                Take::Line => {
                    body.lines.push(line);
                    return 1;
                }
                Take::LastLine => {
                    body.lines.push(line);
                    self.close(end, true);
                    return 1;
                }
                Take::Fence => {
                    self.close(end, true);
                    return 1;
                }
                Take::No => self.close(line.start, true),
            }
        }
        let opener = self.opener.clone();
        if let Some(fence) = line.fence() {
            let open = Open::Fence {
                ticks: fence.ticks,
                language: fence.language.map(str::to_owned),
                opener,
            };
            self.begin(open, end..end, Vec::new());
            return 1;
        }
        let open = if is_raw_svg_start(line.text.trim()) {
            Open::Svg { opener }
        } else if is_diff_start(line, next) {
            Open::Diff
        } else if let Some((under, headers, columns)) = table_start(line, next) {
            let begin = line.start..under.start + under.text.len();
            self.begin(Open::Table { columns }, begin, headers);
            return 2;
        } else {
            return 0;
        };
        self.begin(open, line.start..line.start, Vec::new());
        self.push_verbatim(line, end);
        1
    }

    fn push_verbatim(&mut self, line: Line<'a>, end: usize) {
        if let Some(body) = &mut self.body {
            body.lines.push(line);
            if matches!(body.open, Open::Svg { .. }) && closes_svg(line.text) {
                self.close(end, true);
            }
        }
    }

    fn after(&self) -> After {
        match (&self.body, self.prose.open()) {
            (Some(_), _) => After::Verbatim,
            (None, Some(_)) => After::Prose,
            (None, None) => After::Nothing,
        }
    }

    fn open(&self) -> Open {
        match &self.body {
            Some(body) => body.open.clone(),
            None => self.prose.open().map_or(Open::None, Open::Prose),
        }
    }
}

/// Reads `text`, which goes on from `carry`. `opener` names the row in blocks that begin here.
///
/// `goes_on` says that another text follows, so that a space at the end counts.
pub(crate) fn read_text<'a>(
    text: &'a str,
    carry: &Carry,
    opener: &SharedString,
    goes_on: bool,
) -> Reading<'a> {
    let lines: Vec<Line<'a>> = markdown::lines(text).collect();
    let end_of = |ix: usize| lines.get(ix + 1).map_or(text.len(), |next| next.start);
    let has_line_end = |ix: usize| lines[ix].start + lines[ix].text.len() < end_of(ix);
    let mut reader = Reader::new(carry, opener);
    let mut seen: Vec<SeenLine<'a>> = Vec::with_capacity(lines.len());
    while let Some(&line) = lines.get(seen.len()) {
        let ix = seen.len();
        let end = end_of(ix);
        let mut see = |ix: usize, after, is_change| {
            seen.push(SeenLine {
                line: lines[ix],
                end: end_of(ix),
                has_line_end: has_line_end(ix),
                after,
                is_change,
            });
        };
        if ix == 0 && carry.joint == Joint::MidLine && carry.open != Open::None {
            if reader.body.is_some() {
                reader.push_verbatim(line, end);
            } else {
                reader.prose.push_rest(line);
            }
            see(ix, reader.after(), false);
            continue;
        }
        let next = lines.get(ix + 1).copied();
        match reader.read(line, end, next) {
            0 => {
                let is_change = !reader.prose.is_carried_on_by(line);
                if goes_on && !has_line_end(ix) {
                    reader.prose.push_unfinished(line);
                } else {
                    reader.prose.push(line);
                }
                see(ix, reader.after(), is_change);
            }
            1 => {
                // Alone, the first of a pair of lines is a paragraph.
                let is_pair = reader.body.as_ref().is_some_and(|body| {
                    body.open == Open::Diff && body.joint.is_none() && body.lines.len() == 1
                });
                let is_head = is_pair && line.text.trim_start().starts_with("--- ");
                let after = if is_head {
                    After::Prose
                } else {
                    reader.after()
                };
                see(ix, after, true);
            }
            _ => {
                see(ix, After::Prose, true);
                see(ix + 1, reader.after(), true);
            }
        }
    }
    let open = reader.open();
    reader.take_prose();
    let carried_end = reader.carried_end;
    let last = reader.body.take().and_then(|body| {
        // A diff and a table need no closing line.
        body.finish(false)
    });
    reader.parts.extend(last);
    Reading {
        parts: reader.parts,
        lines: seen,
        open,
        carried_end,
    }
}
