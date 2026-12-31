//! The one Markdown parser of the app: lines, prose blocks and inline marks, each with its place in the source.

mod inline;
#[cfg(test)]
mod resume_tests;
mod source;
#[cfg(test)]
mod tests;
mod view;

pub use inline::{Inline, Mark, MarkKind, MarkPlaces, inline, mark_places, web_url};
pub use source::{Line, Run, SourceText, lines};
pub use view::{linked_text, open_web_link, styled_text, url_tooltip};

use source::Builder;

/// What a line begins or carries on, seen by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind<'a> {
    Blank,
    Heading {
        level: usize,
        text: Line<'a>,
    },
    Rule,
    Item {
        depth: usize,
        /// As typed: `-`, `*`, `+` or a number with its dot.
        marker: &'a str,
        text: Line<'a>,
    },
    Quote(Line<'a>),
    Text(Line<'a>),
}

/// The line that opens a block of code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence<'a> {
    pub ticks: usize,
    pub language: Option<&'a str>,
}

impl Fence<'_> {
    /// A closing line has at least as many backticks and nothing else.
    pub fn is_closed_by(&self, line: Line<'_>) -> bool {
        let line = line.text.trim();
        line.len() >= self.ticks && line.bytes().all(|b| b == b'`')
    }
}

impl<'a> Line<'a> {
    pub fn kind(self) -> LineKind<'a> {
        let trimmed = self.trim();
        if trimmed.text.is_empty() {
            return LineKind::Blank;
        }
        heading(trimmed)
            .or_else(|| is_rule(trimmed.text).then_some(LineKind::Rule))
            .or_else(|| list_item(self))
            .or_else(|| {
                let quoted = trimmed.strip_prefix('>')?;
                Some(LineKind::Quote(quoted.trim()))
            })
            .unwrap_or(LineKind::Text(self))
    }

    pub fn fence(self) -> Option<Fence<'a>> {
        let trimmed = self.text.trim();
        let info = trimmed.trim_start_matches('`');
        let ticks = trimmed.len() - info.len();
        // Three backticks around words on one line are inline code.
        (ticks >= 3 && !info.contains('`')).then(|| Fence {
            ticks,
            language: info.split_whitespace().next(),
        })
    }
}

fn heading(line: Line<'_>) -> Option<LineKind<'_>> {
    let level = line.text.bytes().take_while(|b| *b == b'#').count();
    let text = line.slice(level..line.text.len()).strip_prefix(' ')?;
    (1..=6).contains(&level).then(|| LineKind::Heading {
        level,
        text: text.trim(),
    })
}

fn is_rule(line: &str) -> bool {
    let is_all = |mark: u8| line.bytes().all(|b| b == mark);
    line.len() >= 3 && (is_all(b'-') || is_all(b'*') || is_all(b'_'))
}

fn list_item(line: Line<'_>) -> Option<LineKind<'_>> {
    let item = line.trim_start();
    let indent = &line.text[..line.text.len() - item.text.len()];
    let columns: usize = indent.chars().map(|c| if c == '\t' { 2 } else { 1 }).sum();
    let end = item.text.find(' ')?;
    let marker = &item.text[..end];
    let digits = marker.strip_suffix('.').unwrap_or("");
    let is_number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    (is_number || matches!(marker, "-" | "*" | "+")).then(|| LineKind::Item {
        depth: columns / 2,
        marker,
        text: item.slice(end..item.text.len()).trim(),
    })
}

/// A block of code at the start of some lines.
#[derive(Debug, Clone, Copy)]
pub struct Fenced<'l, 'a> {
    pub fence: Fence<'a>,
    /// The lines between the fences, up to the end when nothing closes it.
    pub body: &'l [Line<'a>],
    /// How many lines it takes, its fences included.
    pub used: usize,
}

pub fn take_fenced<'l, 'a>(lines: &'l [Line<'a>]) -> Option<Fenced<'l, 'a>> {
    let (first, rest) = lines.split_first()?;
    let fence = first.fence()?;
    let close = rest.iter().position(|line| fence.is_closed_by(*line));
    Some(Fenced {
        fence,
        body: &rest[..close.unwrap_or(rest.len())],
        used: close.map_or(lines.len(), |close| close + 2),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading {
        level: usize,
        text: SourceText,
    },
    Paragraph(SourceText),
    Item {
        depth: usize,
        /// As shown: a bullet, or the number with its dot.
        marker: String,
        text: SourceText,
    },
    Quote(SourceText),
    Rule,
}

/// What becomes of a line break inside a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineBreaks {
    Kept,
    Joined,
}

#[derive(Debug, PartialEq, Eq)]
enum OpenKind {
    Paragraph,
    Item { depth: usize, marker: String },
    Quote,
}

/// Prose that the next line may carry on, also when that line stands in another text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenProse {
    Paragraph,
    Item {
        depth: usize,
    },
    Quote {
        /// Empty lines since its last words.
        empty: usize,
    },
}

/// A block that the next line may carry on.
#[derive(Debug)]
struct OpenBlock {
    kind: OpenKind,
    text: Builder,
    /// Line breaks since the last words.
    breaks: usize,
    /// It began in another text, which this one goes on from.
    is_resumed: bool,
    /// No line was added yet, so the line break before the next one stands in the other text.
    is_at_joint: bool,
}

impl OpenBlock {
    fn new(kind: OpenKind, text: Line<'_>) -> Self {
        let mut first = Builder::default();
        first.copy(text.text, text.start);
        Self {
            kind,
            text: first,
            breaks: 0,
            is_resumed: false,
            is_at_joint: false,
        }
    }

    fn resume(open: OpenProse) -> Self {
        let (kind, breaks) = match open {
            OpenProse::Paragraph => (OpenKind::Paragraph, 0),
            OpenProse::Item { depth } => {
                let marker = String::new();
                (OpenKind::Item { depth, marker }, 0)
            }
            OpenProse::Quote { empty } => (OpenKind::Quote, empty),
        };
        Self {
            kind,
            text: Builder::default(),
            breaks,
            is_resumed: true,
            is_at_joint: true,
        }
    }

    fn state(&self) -> OpenProse {
        match self.kind {
            OpenKind::Paragraph => OpenProse::Paragraph,
            OpenKind::Item { depth, .. } => OpenProse::Item { depth },
            OpenKind::Quote if self.has_words_before() => OpenProse::Quote { empty: self.breaks },
            OpenKind::Quote => OpenProse::Quote { empty: 0 },
        }
    }

    fn has_words_before(&self) -> bool {
        self.is_resumed || !self.text.text.is_empty()
    }

    fn carry_on(&mut self, line: Line<'_>, line_breaks: LineBreaks) {
        self.breaks += usize::from(!std::mem::take(&mut self.is_at_joint));
        if line.text.is_empty() {
            return;
        }
        let breaks = std::mem::take(&mut self.breaks);
        if self.has_words_before() {
            match line_breaks {
                LineBreaks::Kept => self.text.text.extend(std::iter::repeat_n('\n', breaks)),
                LineBreaks::Joined => self.text.text.push(' '),
            }
        }
        self.text.copy(line.text, line.start);
    }

    fn finish(self) -> Option<Block> {
        let text = self.text.finish();
        if self.is_resumed && text.is_empty() {
            return None;
        }
        match self.kind {
            OpenKind::Item { depth, marker } => Some(Block::Item {
                depth,
                marker,
                text,
            }),
            _ if text.is_empty() => None,
            OpenKind::Paragraph => Some(Block::Paragraph(text)),
            OpenKind::Quote => Some(Block::Quote(text)),
        }
    }
}

/// Builds prose blocks line by line.
#[derive(Debug)]
pub struct Prose {
    line_breaks: LineBreaks,
    /// The rest of the block that began in another text.
    resumed: Option<Block>,
    blocks: Vec<Block>,
    open: Option<OpenBlock>,
}

impl Prose {
    pub fn new(line_breaks: LineBreaks) -> Self {
        Self {
            line_breaks,
            resumed: None,
            blocks: Vec::new(),
            open: None,
        }
    }

    /// Goes on in a block of another text, with line breaks kept.
    pub fn resume(open: OpenProse) -> Self {
        Self {
            open: Some(OpenBlock::resume(open)),
            ..Self::new(LineBreaks::Kept)
        }
    }

    pub fn open(&self) -> Option<OpenProse> {
        self.open.as_ref().map(OpenBlock::state)
    }

    /// Whether `line` would go on with the open block.
    pub fn is_carried_on_by(&self, line: Line<'_>) -> bool {
        match (self.open(), line.kind()) {
            (Some(OpenProse::Quote { .. }), LineKind::Quote(_)) => true,
            (Some(OpenProse::Quote { .. }) | None, _) => false,
            (Some(_), kind) => matches!(kind, LineKind::Text(_)),
        }
    }

    pub fn push(&mut self, line: Line<'_>) {
        self.push_line(line, false);
    }

    /// The first part of a line whose rest stands in another text: spaces at its end count.
    pub fn push_unfinished(&mut self, line: Line<'_>) {
        self.push_line(line, true);
    }

    /// The rest of a line that began in another text; it belongs to the open block whatever it looks like.
    pub fn push_rest(&mut self, line: Line<'_>) {
        if let Some(open) = &mut self.open {
            open.is_at_joint = false;
            open.text.copy(line.text, line.start);
        }
    }

    fn push_line<'a>(&mut self, line: Line<'a>, is_unfinished: bool) {
        let up_to_end = |text: Line<'a>| {
            if is_unfinished {
                line.slice(text.start - line.start..line.text.len())
            } else {
                text
            }
        };
        let is_carried_on = self.is_carried_on_by(line);
        let open = self.open.as_mut().filter(|_| is_carried_on);
        match line.kind() {
            LineKind::Blank => self.close(),
            LineKind::Heading { level, text } => self.add(Block::Heading {
                level,
                text: up_to_end(text).into(),
            }),
            LineKind::Rule => self.add(Block::Rule),
            LineKind::Item {
                depth,
                marker,
                text,
            } => {
                let is_number = marker.ends_with('.');
                let marker = if is_number { marker } else { "•" }.to_owned();
                self.begin(OpenKind::Item { depth, marker }, up_to_end(text));
            }
            LineKind::Quote(text) => match open {
                Some(open) => open.carry_on(up_to_end(text), self.line_breaks),
                None => self.begin(OpenKind::Quote, up_to_end(text)),
            },
            LineKind::Text(line) => match open {
                Some(open) => {
                    let keeps_indent =
                        self.line_breaks == LineBreaks::Kept && open.kind == OpenKind::Paragraph;
                    let text = if keeps_indent {
                        line.trim_end()
                    } else {
                        line.trim()
                    };
                    open.carry_on(up_to_end(text), self.line_breaks);
                }
                None => self.begin(OpenKind::Paragraph, up_to_end(line.trim())),
            },
        }
    }

    /// Ends the open block and hands out what was built; a block of another kind follows, or nothing.
    pub fn take(&mut self) -> Vec<Block> {
        self.close();
        std::mem::take(&mut self.blocks)
    }

    /// The rest of the block this text began in, once that ended. It stands before all that `take` hands out.
    pub fn take_resumed(&mut self) -> Option<Block> {
        self.resumed.take()
    }

    fn add(&mut self, block: Block) {
        self.close();
        self.blocks.push(block);
    }

    fn begin(&mut self, kind: OpenKind, text: Line<'_>) {
        self.close();
        self.open = Some(OpenBlock::new(kind, text));
    }

    fn close(&mut self) {
        let Some(open) = self.open.take() else {
            return;
        };
        if open.is_resumed {
            self.resumed = open.finish();
        } else {
            self.blocks.extend(open.finish());
        }
    }
}
