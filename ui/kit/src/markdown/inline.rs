//! Bold, italic, strikethrough, code and links inside one block.

use std::ops::Range;

use gpui::SharedString;

use super::source::{Builder, SourceText};

/// Marks nested deeper than this stay as typed.
const MAX_DEPTH: usize = 8;
/// A longer label is no link.
const MAX_LABEL: usize = 1_024;
const MAX_TARGET: usize = 4 * MAX_LABEL;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkKind {
    Bold,
    Italic,
    Strikethrough,
    Code,
    /// Always a [`web_url`].
    Link(SharedString),
}

/// A styled part of the shown text. Marks nest and never cross.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub range: Range<usize>,
    pub kind: MarkKind,
}

/// The plain text of a block and its marks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inline {
    pub text: SourceText,
    pub marks: Vec<Mark>,
}

impl Inline {
    /// The web links with the URL each one opens.
    pub fn web_links(&self) -> Vec<(Range<usize>, String)> {
        let links = self.marks.iter().filter_map(|mark| match &mark.kind {
            MarkKind::Link(url) => Some((mark.range.clone(), url.to_string())),
            _ => None,
        });
        links.collect()
    }
}

/// `raw` when it is a complete `http` or `https` URL that hides none of its characters.
pub fn web_url(raw: &str) -> Option<&str> {
    let host = &raw[scheme_len(raw)?..];
    let has_host = host.starts_with(|c: char| c.is_alphanumeric() || c == '[');
    let is_clean = !raw.contains(|c: char| c.is_whitespace() || c.is_control() || is_invisible(c));
    (has_host && is_clean).then_some(raw)
}

fn scheme_len(raw: &str) -> Option<usize> {
    let schemes = ["https://", "http://"];
    let begins_with = |scheme: &&str| {
        let start = raw.get(..scheme.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    };
    schemes.into_iter().find(begins_with).map(str::len)
}

/// Characters that take no space or turn the reading direction.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

pub fn inline(text: &SourceText) -> Inline {
    let scan = Scan::of(text);
    Inline {
        text: scan.out.finish(),
        marks: scan.marks,
    }
}

/// Where the marks of a block stand in the source, to find a place that splits none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkPlaces {
    /// The outermost marks with their delimiters, in order.
    pub closed: Vec<Range<usize>>,
    /// The first delimiter whose partner may stand in text that is still to come.
    pub open: Option<usize>,
}

pub fn mark_places(text: &SourceText) -> MarkPlaces {
    let scan = Scan::of(text);
    let place =
        |range: Range<usize>| text.source_of(range.start)..text.source_of(range.end - 1) + 1;
    MarkPlaces {
        closed: scan.outermost.into_iter().map(place).collect(),
        open: scan.open.map(|at| text.source_of(at)),
    }
}

/// A part that no other mark may cut or read into.
struct Atom {
    outer: Range<usize>,
    /// The content of code; `None` for a bare URL.
    code: Option<Range<usize>>,
}

fn run_len(text: &str, mark: u8) -> usize {
    text.bytes().take_while(|b| *b == mark).count()
}

/// The atoms in order, and the first backticks without a partner.
fn atoms(raw: &str) -> (Vec<Atom>, Option<usize>) {
    let mut atoms = Vec::new();
    let mut first_unclosed = None;
    let mut unclosed: Vec<usize> = Vec::new();
    let mut at = 0;
    while let Some(next) = raw[at..].find(['`', 'h', 'H']) {
        at += next;
        let ticks = run_len(&raw[at..], b'`');
        if ticks == 0 {
            let url = bare_url(raw, at);
            if let Some(url) = url {
                atoms.push(Atom {
                    outer: at..at + url.len(),
                    code: None,
                });
            }
            at += url.map_or(1, str::len);
            continue;
        }
        let inner = at + ticks;
        let is_unclosed = unclosed.contains(&ticks);
        let close = (!is_unclosed).then(|| closing_ticks(raw, inner, ticks));
        if let Some(close) = close.flatten() {
            atoms.push(Atom {
                outer: at..close + ticks,
                code: Some(code_content(raw, inner..close, ticks)),
            });
            at = close + ticks;
        } else {
            if !is_unclosed {
                unclosed.push(ticks);
            }
            first_unclosed = first_unclosed.or(Some(at));
            at = inner;
        }
    }
    (atoms, first_unclosed)
}

fn closing_ticks(raw: &str, from: usize, ticks: usize) -> Option<usize> {
    let mut at = from;
    loop {
        at += raw[at..].find('`')?;
        let run = run_len(&raw[at..], b'`');
        if run == ticks {
            return Some(at);
        }
        at += run;
    }
}

/// Code between several backticks may be padded by one space, so that it can begin or end with a backtick.
fn code_content(raw: &str, inner: Range<usize>, ticks: usize) -> Range<usize> {
    let code = &raw[inner.clone()];
    let is_padded = code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty();
    if ticks > 1 && is_padded {
        inner.start + 1..inner.end - 1
    } else {
        inner
    }
}

fn bare_url(raw: &str, at: usize) -> Option<&str> {
    let rest = &raw[at..];
    scheme_len(rest)?;
    if raw[..at].ends_with(|c: char| c.is_ascii_alphanumeric()) {
        return None;
    }
    let ends_url = |c: char| {
        c.is_whitespace()
            || c.is_control()
            || is_invisible(c)
            || matches!(c, '<' | '>' | '"' | '`' | '\\' | '^' | '{' | '}' | '|')
            || matches!(
                c,
                '，' | '。' | '、' | '；' | '：' | '（' | '）' | '「' | '」' | '“' | '”'
            )
    };
    let mut url = &rest[..rest.find(ends_url).unwrap_or(rest.len())];
    let mut unopened = [('(', ')'), ('[', ']')].map(|(open, close)| {
        let closed = url.matches(close).count();
        closed.saturating_sub(url.matches(open).count())
    });
    // Punctuation after a URL belongs to the sentence.
    while let Some(last) = url.chars().next_back() {
        match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '_' | '~' => {}
            ')' if unopened[0] > 0 => unopened[0] -= 1,
            ']' if unopened[1] > 0 => unopened[1] -= 1,
            _ => break,
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    web_url(url)
}

/// `*`, `**`, `_`, `__` or `~~`.
#[derive(Clone, Copy)]
struct Delimiter {
    mark: u8,
    len: usize,
}

impl Delimiter {
    const COUNT: usize = 5;

    fn index(self) -> usize {
        match (self.mark, self.len) {
            (b'*', 1) => 0,
            (b'*', _) => 1,
            (b'_', 1) => 2,
            (b'_', _) => 3,
            _ => 4,
        }
    }

    fn kind(self) -> MarkKind {
        match (self.mark, self.len) {
            (b'~', _) => MarkKind::Strikethrough,
            (_, 1) => MarkKind::Italic,
            _ => MarkKind::Bold,
        }
    }

    /// `_` never counts inside a word, a lone `*` not inside `2*3` or `src/*.rs`.
    fn joins(self, c: char) -> bool {
        match (self.mark, self.len) {
            (b'_', _) => c.is_alphanumeric(),
            (b'*', 1) => c.is_ascii_alphanumeric(),
            _ => false,
        }
    }

    fn opens(self, before: &str, after: &str) -> bool {
        let has_edges = self.mark == b'_' || self.len == 1;
        let is_inside = before.ends_with(|c: char| self.joins(c) || (has_edges && c == '/'));
        !is_inside && after.starts_with(|c: char| !c.is_whitespace())
    }

    fn closes(self, before: &str, after: &str) -> bool {
        let mut next = after.chars();
        let is_inside = match next.next() {
            // As in `__init__.py`.
            Some('.' | '/') => next.next().is_some_and(|c| self.joins(c)),
            Some(c) => self.joins(c),
            None => false,
        };
        !is_inside && before.ends_with(|c: char| !c.is_whitespace())
    }
}

#[derive(Clone, Copy, Default)]
struct Scope {
    depth: usize,
    in_link: bool,
}

impl Scope {
    fn deeper(self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self
        }
    }
}

struct Link {
    label: Range<usize>,
    /// Behind the closing parenthesis.
    end: usize,
    /// `None` for a target the app does not open.
    url: Option<SharedString>,
}

struct Scan<'a> {
    raw: &'a str,
    source: &'a SourceText,
    atoms: Vec<Atom>,
    out: Builder,
    marks: Vec<Mark>,
    /// As in [`MarkPlaces`], by position in `raw`.
    outermost: Vec<Range<usize>>,
    open: Option<usize>,
}

impl<'a> Scan<'a> {
    fn of(text: &'a SourceText) -> Self {
        let (atoms, open) = atoms(text);
        let mut scan = Self {
            raw: text,
            source: text,
            atoms,
            out: Builder::default(),
            marks: Vec::new(),
            outermost: Vec::new(),
            open,
        };
        scan.spans(0..text.len(), Scope::default());
        scan
    }

    fn note_closed(&mut self, scope: Scope, range: Range<usize>) {
        if scope.depth == 0 {
            self.outermost.push(range);
        }
    }

    fn note_open(&mut self, scope: Scope, at: usize) {
        if scope.depth == 0 {
            self.open = Some(self.open.map_or(at, |open| open.min(at)));
        }
    }

    fn atom_at(&self, at: usize) -> Option<&Atom> {
        let ix = self
            .atoms
            .binary_search_by_key(&at, |atom| atom.outer.start);
        ix.ok().map(|ix| &self.atoms[ix])
    }

    fn copy(&mut self, range: Range<usize>) {
        self.out.copy_from(self.source, range);
    }

    fn mark(&mut self, start: usize, kind: MarkKind) {
        let range = start..self.out.text.len();
        self.marks.push(Mark { range, kind });
    }

    fn spans(&mut self, range: Range<usize>, scope: Scope) {
        let raw = self.raw;
        let mut hopeless = [false; Delimiter::COUNT];
        let (mut at, mut copied) = (range.start, range.start);
        while let Some(next) = raw[at..range.end].find(['`', 'h', 'H', '[', '*', '_', '~']) {
            at += next;
            let atom = self.atom_at(at).filter(|atom| atom.outer.end <= range.end);
            if let Some(atom) = atom {
                let (outer, code) = (atom.outer.clone(), atom.code.clone());
                self.copy(copied..at);
                self.note_closed(scope, outer.clone());
                let start = self.out.text.len();
                if let Some(code) = code {
                    self.copy(code);
                    self.mark(start, MarkKind::Code);
                } else {
                    self.copy(outer.clone());
                    if !scope.in_link {
                        self.mark(start, MarkKind::Link(raw[outer.clone()].to_owned().into()));
                    }
                }
                (at, copied) = (outer.end, outer.end);
                continue;
            }
            let mark = raw.as_bytes()[at];
            if mark == b'[' {
                let may_link = !scope.in_link && scope.depth < MAX_DEPTH;
                if let Some(link) = may_link.then(|| self.link_at(at, range.end)).flatten() {
                    self.copy(copied..at);
                    self.note_closed(scope, at..link.end);
                    (at, copied) = (link.end, link.end);
                    self.link(link, scope);
                } else {
                    if self.may_become_link(at, range.end) {
                        self.note_open(scope, at);
                    }
                    at += 1;
                }
                continue;
            }
            if !matches!(mark, b'*' | b'_' | b'~') {
                at += run_len(&raw[at..range.end], mark);
                continue;
            }
            let run = run_len(&raw[at..range.end], mark);
            let delimiter = Delimiter {
                mark,
                len: run.min(2),
            };
            let is_mark = if mark == b'~' { run == 2 } else { run <= 3 };
            let may_open = is_mark
                && scope.depth < MAX_DEPTH
                && !hopeless[delimiter.index()]
                && delimiter.opens(&raw[..at], &raw[at + run..range.end]);
            if !may_open {
                at += run;
                continue;
            }
            let inner = at + delimiter.len;
            let Some(close) = self.closing(delimiter, at + run, range.end) else {
                hopeless[delimiter.index()] = true;
                self.note_open(scope, at);
                at += run;
                continue;
            };
            self.copy(copied..at);
            self.note_closed(scope, at..close + delimiter.len);
            let start = self.out.text.len();
            self.spans(inner..close, scope.deeper());
            self.mark(start, delimiter.kind());
            at = close + delimiter.len;
            copied = at;
        }
        self.copy(copied..range.end);
    }

    /// Where the partner of a mark stands whose content begins at `from`.
    fn closing(&self, delimiter: Delimiter, from: usize, end: usize) -> Option<usize> {
        let Delimiter { mark, len } = delimiter;
        let mut at = from;
        while at < end {
            let byte = self.raw.as_bytes()[at];
            if matches!(byte, b'`' | b'h' | b'H')
                && let Some(atom) = self.atom_at(at)
            {
                at = atom.outer.end;
                continue;
            }
            if byte != mark {
                at += 1;
                continue;
            }
            let run = run_len(&self.raw[at..end], mark);
            // Three close an inner mark first, then this one.
            let close = match run {
                _ if run == len => Some(at),
                3 if mark != b'~' => Some(at + 3 - len),
                _ => None,
            };
            let is_partner = |close: &usize| {
                let after = &self.raw[close + len..];
                *close > from && delimiter.closes(&self.raw[..at], after)
            };
            if let Some(close) = close.filter(is_partner) {
                return Some(close);
            }
            at += run;
        }
        None
    }

    /// `[label](target)` at `at`.
    fn link_at(&self, at: usize, end: usize) -> Option<Link> {
        let raw = self.raw;
        let label = at + 1..self.label_end(at + 1, end)?;
        let target_start = label.end + 2;
        let rest = raw[label.end + 1..end].strip_prefix('(')?;
        let target = &rest[..closing_parenthesis(rest)?];
        if raw[label.clone()].trim().is_empty() || target.trim().is_empty() {
            return None;
        }
        let url = destination(target).and_then(web_url);
        // `list[0](a)` is code, `[notes](docs/notes.md)` a link.
        let is_inside = raw[..at].ends_with(char::is_alphanumeric);
        if url.is_none() && (is_inside || !target.contains([':', '/', '.', '#'])) {
            return None;
        }
        Some(Link {
            label,
            end: target_start + target.len() + 1,
            url: url.map(|url| url.to_owned().into()),
        })
    }

    /// Whether more text behind `end` could complete a link that begins at `at`.
    fn may_become_link(&self, at: usize, end: usize) -> bool {
        let Some(bracket) = self.label_end(at + 1, end) else {
            return end < at + 1 + MAX_LABEL;
        };
        let after = &self.raw[bracket + 1..end];
        after.is_empty()
            || after.strip_prefix('(').is_some_and(|target| {
                let is_cut_off = target.len() < MAX_TARGET && !target.contains('\n');
                is_cut_off && closing_parenthesis(target).is_none()
            })
    }

    fn label_end(&self, from: usize, end: usize) -> Option<usize> {
        let end = end.min(from + MAX_LABEL);
        let (mut at, mut depth) = (from, 0usize);
        while at < end {
            match self.raw.as_bytes()[at] {
                b'`' => {
                    if let Some(atom) = self.atom_at(at) {
                        at = atom.outer.end;
                        continue;
                    }
                }
                b'[' => depth += 1,
                b']' if depth == 0 => return Some(at),
                b']' => depth -= 1,
                _ => {}
            }
            at += 1;
        }
        None
    }

    fn link(&mut self, link: Link, scope: Scope) {
        let start = self.out.text.len();
        let in_link = link.url.is_some();
        let inside = Scope {
            in_link,
            ..scope.deeper()
        };
        let bracket = link.label.end;
        self.spans(link.label, inside);
        if let Some(url) = link.url {
            self.mark(start, MarkKind::Link(url));
            return;
        }
        // Shown as `label (target)`: a space stands in for the bracket.
        self.out.copy(" ", self.source.source_of(bracket));
        self.copy(bracket + 1..link.end);
    }
}

fn closing_parenthesis(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (at, byte) in text.bytes().enumerate().take(MAX_TARGET) {
        match byte {
            b'\n' => return None,
            b'(' => depth += 1,
            b')' if depth == 0 => return Some(at),
            b')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// The target of a link without its optional title.
fn destination(target: &str) -> Option<&str> {
    let target = target.trim();
    let (url, title) = target
        .split_once(char::is_whitespace)
        .unwrap_or((target, ""));
    let title = title.trim_start();
    let is_title = title.is_empty() || title.starts_with(['"', '\'', '(']);
    let bare = url.strip_prefix('<').and_then(|url| url.strip_suffix('>'));
    is_title.then(|| bare.unwrap_or(url))
}
