//! Parsed blocks with all that drawing them needs, worked out once for each text.

use super::*;

/// One block of prose without its marks.
#[derive(Debug)]
pub(super) struct ProseText {
    pub(super) inline: Inline,
    /// Tokens that look like `file:line`; the workspace decides whether they are links.
    pub(super) files: Vec<(Range<usize>, String)>,
    pub(super) may_name_design: bool,
}

impl ProseText {
    fn new(text: &SourceText) -> Self {
        let inline = markdown::inline(text);
        Self {
            files: links::extract_file_line_tokens(&inline.text),
            may_name_design: links::may_name_design(&inline.text),
            inline,
        }
    }

    fn is_plain(&self) -> bool {
        self.inline.marks.is_empty() && self.files.is_empty() && !self.may_name_design
    }
}

#[derive(Debug)]
pub(super) enum ProseKind {
    Paragraph,
    Heading { level: usize },
    Item { depth: usize, marker: SharedString },
    Quote,
}

#[derive(Debug)]
pub(super) struct PreparedCode {
    pub(super) edges: Edges,
    pub(super) language: Option<String>,
    pub(super) code: SourceText,
    pub(super) tokens: Vec<(Range<usize>, SyntaxTokenKind)>,
    /// What Copy takes: the lines exactly as they stand in the message.
    pub(super) source: SharedString,
}

impl PreparedCode {
    fn new(language: Option<String>, code: SourceText, source: &str, edges: Edges) -> Self {
        let mut tokens = Vec::new();
        let mut start = 0;
        for line in code.split('\n') {
            let of_line = highlight_code_line(language.as_deref(), line);
            let placed =
                |(range, kind): (Range<usize>, _)| (start + range.start..start + range.end, kind);
            tokens.extend(of_line.into_iter().map(placed));
            start += line.len() + 1;
        }
        Self {
            edges,
            source: source.to_owned().into(),
            language,
            code,
            tokens,
        }
    }
}

/// Neighbouring lines of one kind.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct DiffStretch {
    pub(super) kind: DiffLineKind,
    pub(super) lines: Range<usize>,
    /// Its bytes in the text of the whole diff.
    pub(super) bytes: Range<usize>,
}

#[derive(Debug)]
pub(super) struct PreparedDiff {
    pub(super) edges: Edges,
    pub(super) text: SourceText,
    pub(super) stretches: Vec<DiffStretch>,
    pub(super) source: SharedString,
}

impl PreparedDiff {
    fn new(lines: &[DiffLine], source: &str, edges: Edges) -> Self {
        let text = SourceText::from_lines(lines.iter().map(|line| Line {
            text: &line.text,
            start: line.source,
        }));
        let mut stretches: Vec<DiffStretch> = Vec::new();
        let mut start = 0;
        for (ix, line) in lines.iter().enumerate() {
            let end = start + line.text.len();
            match stretches.last_mut().filter(|last| last.kind == line.kind) {
                Some(last) => {
                    last.lines.end = ix + 1;
                    last.bytes.end = end;
                }
                None => stretches.push(DiffStretch {
                    kind: line.kind,
                    lines: ix..ix + 1,
                    bytes: start..end,
                }),
            }
            start = end + 1;
        }
        Self {
            edges,
            source: source.to_owned().into(),
            text,
            stretches,
        }
    }
}

#[derive(Debug)]
pub(super) struct PreparedTable {
    pub(super) edges: Edges,
    /// Empty in a part that goes on from the row before.
    pub(super) headers: Vec<SourceText>,
    pub(super) alignments: Vec<TableAlign>,
    pub(super) rows: Vec<Vec<SourceText>>,
}

#[derive(Debug)]
pub(super) enum PreparedRichBlock {
    Prose(ProseKind, ProseText),
    Rule,
    Code(PreparedCode),
    Diff(PreparedDiff),
    Table(PreparedTable),
    MermaidOk(MermaidDiagram),
    MermaidBlocked(String),
    Html(InertHtmlResult),
    SvgSanitized(Arc<sanitize::SanitizedSvg>),
    SvgBlocked(String),
    AkDesign(AkDesignSource),
}

#[derive(Debug)]
pub(super) struct PreparedRichMessage {
    pub(super) from: PreparedFrom,
    pub(super) blocks: Vec<PreparedRichBlock>,
    /// An earlier row draws all of it.
    is_empty: bool,
}

impl PreparedRichMessage {
    pub(super) fn source(&self) -> &SharedString {
        &self.from.source
    }

    /// The text of a message that is one paragraph without marks or links.
    pub(super) fn plain(&self) -> Option<Cow<'_, SourceText>> {
        match self.blocks.as_slice() {
            [] if self.is_empty => None,
            [] => Some(Cow::Owned(SourceText::from(&**self.source()))),
            [PreparedRichBlock::Prose(ProseKind::Paragraph, text)] if text.is_plain() => {
                Some(Cow::Borrowed(&text.inline.text))
            }
            _ => None,
        }
    }
}

fn prepare_rich_block(block: RichBlock, source: &str, edges: Edges) -> PreparedRichBlock {
    let prose = |kind, text: &SourceText| PreparedRichBlock::Prose(kind, ProseText::new(text));
    match block {
        RichBlock::Paragraph(text) => prose(ProseKind::Paragraph, &text),
        RichBlock::Heading { level, text } => prose(ProseKind::Heading { level }, &text),
        RichBlock::Item {
            depth,
            marker,
            text,
        } => {
            let marker = marker.into();
            prose(ProseKind::Item { depth, marker }, &text)
        }
        RichBlock::Quote(text) => prose(ProseKind::Quote, &text),
        RichBlock::Rule => PreparedRichBlock::Rule,
        RichBlock::CodeBlock { language, code } => {
            PreparedRichBlock::Code(PreparedCode::new(language, code, source, edges))
        }
        RichBlock::DiffBlock { lines } => {
            PreparedRichBlock::Diff(PreparedDiff::new(&lines, source, edges))
        }
        RichBlock::TableBlock {
            headers,
            alignments,
            rows,
        } => PreparedRichBlock::Table(PreparedTable {
            edges,
            headers,
            alignments,
            rows,
        }),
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
    }
}

pub(super) fn prepare_rich_message<'a>(body: impl Into<BodyText<'a>>) -> PreparedRichMessage {
    let body = body.into();
    let from = PreparedFrom::from(body);
    if body.is_source {
        return PreparedRichMessage {
            from,
            blocks: Vec::new(),
            is_empty: false,
        };
    }
    let text = &from.source;
    let reading = read_text(text, body.carry, &SharedString::default(), body.goes_on);
    let mut parts = reading.parts;
    if body.is_drawn_above && parts.first().is_some_and(|part| part.joint.is_some()) {
        parts.remove(0);
    }
    let picture = body.picture;
    let picture = picture.and_then(|source| parse::whole_picture(&reading.open, source));
    if let Some((last, block)) = parts.last_mut().zip(picture) {
        last.block = block;
    }
    let last = parts.len().checked_sub(1);
    let is_open = body.goes_on && reading.open.is_verbatim();
    let blocks = parts.into_iter().enumerate().map(|(ix, part)| {
        let edges = Edges {
            is_cut_above: part.joint.is_some(),
            is_cut_below: is_open && Some(ix) == last,
        };
        prepare_rich_block(part.block, &text[part.source], edges)
    });
    let blocks: Vec<PreparedRichBlock> = blocks.collect();
    PreparedRichMessage {
        is_empty: body.is_drawn_above && blocks.is_empty(),
        blocks,
        from,
    }
}

#[cfg(test)]
#[path = "prepare_tests.rs"]
mod tests;
