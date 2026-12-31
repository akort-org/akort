// SPDX-License-Identifier: AGPL-3.0-only
//! Pure stripping and ownership-signal classification for injected prompt envelopes.

mod markdown;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ops::Range;

use markdown::{
    Boundary, LineMap, leading_indent, skip_after_leading_block, skip_leading_blank_lines,
};

use super::snapshots::{MAX_TITLE_BYTES, clip_clean, scrub_title};

const MAX_UNWRAP_DEPTH: usize = 64;
/// Blocks looked at in one text; each may cost one pass over it.
const MAX_BLOCKS: usize = 256;
/// Text looked at for all blocks of one message together.
const MAX_SCANNED_BYTES: usize = 8 * 1024 * 1024;
const SPACED_TAG_NAMES: &[&str] = &["permissions instructions"];

/// Ownership signal from the leading injected envelope chain of a session message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::import) enum Signal {
    None,
    Weak,
    Strong,
}

#[derive(Clone, Copy)]
enum TagKind {
    Drop,
    Unwrap,
}

struct OpenTag<'a> {
    name: &'a str,
    attrs: &'a str,
    end: Option<usize>,
    self_closing: bool,
}

/// Where whole blocks were removed from a text.
#[derive(Clone, Copy)]
enum Removed {
    None,
    Start,
    End,
    Both,
}

impl Removed {
    fn at_start(self) -> Self {
        match self {
            Self::None | Self::Start => Self::Start,
            Self::End | Self::Both => Self::Both,
        }
    }

    fn at_end(self) -> Self {
        match self {
            Self::None | Self::End => Self::End,
            Self::Start | Self::Both => Self::Both,
        }
    }
}

struct BlockSpan {
    body_start: usize,
    body_end: usize,
    end: usize,
}

/// Returns the user's own text without leading/trailing injected envelopes, or `None`.
pub(in crate::import) fn title_text(raw: &str) -> Option<&str> {
    let text = own_text(raw);
    if let Err(reason) = text {
        tracing::info!(reason, "no title was taken from a message");
    }
    text.ok().flatten()
}

fn trim_non_code_start(s: &str) -> &str {
    let s = skip_leading_blank_lines(s);
    let (indent, rest) = leading_indent(s);
    if indent < 4 { rest } else { s }
}

/// `Err` names why the user's text cannot be told from injected text.
fn own_text(raw: &str) -> Result<Option<&str>, &'static str> {
    const AMBIGUOUS: &str = "title_ambiguous";
    let mut s = trim_non_code_start(raw).trim_end();
    let mut removed = Removed::None;
    // The names of the blocks removed at the start. The real close of one may still follow.
    let mut started: Vec<&str> = Vec::new();
    let mut unwraps = 0usize;
    let mut scanned = 0usize;
    for _ in 0..MAX_BLOCKS {
        scanned += s.len();
        if scanned > MAX_SCANNED_BYTES {
            break;
        }
        if s.trim().is_empty() {
            return Ok(None);
        }
        if let Some(rest) = strip_leading_line(s) {
            s = trim_non_code_start(rest).trim_end();
            continue;
        }
        let known = parse_open_tag(s, 0).and_then(|open| Some((known_tag(open.name)?, open)));
        if !matches!(known, Some((TagKind::Drop, _))) {
            if let Some(rest) = strip_trailing_line(s) {
                s = rest;
                removed = removed.at_end();
                continue;
            }
            if let Some(rest) = strip_trailing_block(s) {
                let block = known_tags(&s[rest.len()..]);
                let mut closes = block.iter().filter(|tag| !tag.is_open);
                if closes.any(|tag| started.contains(&tag.name)) {
                    return Err(AMBIGUOUS);
                }
                s = rest;
                removed = removed.at_end();
                continue;
            }
        }
        let Some((kind, open)) = known else {
            let own = undisputed(s, removed).ok_or(AMBIGUOUS)?;
            if own.len() == s.len() {
                return Ok(Some(s.trim()));
            }
            s = own;
            continue;
        };
        let Some(span) = find_close(s, &open) else {
            return Ok(None);
        };
        let after = trim_non_code_start(&s[span.end..]).trim_end();
        match kind {
            TagKind::Drop => {
                s = after;
                removed = removed.at_start();
                started.push(open.name);
            }
            TagKind::Unwrap => {
                unwraps += 1;
                if unwraps > MAX_UNWRAP_DEPTH {
                    return Ok(None);
                }
                // The wrapper may be a part of a block that was cut too early, or hold one that was.
                if !known_tags(after).is_empty() {
                    if matches!(removed, Removed::None) {
                        return Err(AMBIGUOUS);
                    }
                    s = after;
                    continue;
                }
                removed = Removed::None;
                started.clear();
                let inner = trim_non_code_start(&s[span.body_start..span.body_end]).trim_end();
                s = if !inner.is_empty() || after.is_empty() {
                    inner
                } else {
                    after
                };
            }
        }
    }
    Err("title_scan_limit")
}

/// Strips envelopes, scrubs secrets, and clips to `MAX_TITLE_BYTES`; `None` when empty.
pub(in crate::import) fn thread_title(raw: &str) -> Option<String> {
    thread_title_bounded(raw, MAX_TITLE_BYTES)
}

/// Like `thread_title`, clipped to `max_bytes`; scrubs before clipping so secrets are never split.
pub(in crate::import) fn thread_title_bounded(raw: &str, max_bytes: usize) -> Option<String> {
    let text = title_text(raw)?;
    let scrubbed = scrub_title(text);
    let clipped = clip_clean(&scrubbed, max_bytes);
    (!clipped.is_empty()).then_some(clipped)
}

/// Classifies Umcode ownership from leading and trailing injected block chains; `cut` means read limit hit.
pub(in crate::import) fn managed_signal(raw: &str, cut: bool) -> Signal {
    let mut s = skip_leading_blank_lines(raw);
    let mut best = Signal::None;
    let mut unwraps = 0usize;
    let mut blocks = 0usize;
    let mut scanned = 0usize;
    let mut hit_limit = false;
    loop {
        if blocks >= MAX_BLOCKS {
            hit_limit = true;
            break;
        }
        blocks += 1;
        scanned += s.len();
        if scanned > MAX_SCANNED_BYTES {
            hit_limit = true;
            break;
        }
        if let Some(rest) = strip_leading_line(s) {
            s = skip_leading_blank_lines(rest);
            continue;
        }
        let Some(open) = parse_open_tag(s, 0) else {
            break;
        };
        let Some(kind) = known_tag(open.name) else {
            break;
        };
        let span = find_close(s, &open);
        // An empty or self-closing tag is an example, never what Umcode injects.
        let has_body = match &span {
            Some(span) => !s[span.body_start..span.body_end].trim().is_empty(),
            None => cut,
        };
        if has_body {
            let body = match &span {
                Some(span) => &s[span.body_start..span.body_end],
                None => open.end.map_or("", |start| &s[start..]),
            };
            if is_strong_block(&open, body, span.is_some()) {
                return Signal::Strong;
            }
            if is_weak_block(open.name) {
                best = Signal::Weak;
            }
        }
        let Some(span) = span else {
            if cut
                && matches!(kind, TagKind::Unwrap)
                && let Some(body_start) = open.end
                && unwraps < MAX_UNWRAP_DEPTH
            {
                unwraps += 1;
                s = skip_after_leading_block(&s[body_start..]);
                continue;
            }
            break;
        };
        match kind {
            TagKind::Drop => {
                s = skip_after_leading_block(&s[span.end..]);
            }
            TagKind::Unwrap => {
                unwraps += 1;
                if unwraps > MAX_UNWRAP_DEPTH {
                    hit_limit = true;
                    break;
                }
                let inner = skip_after_leading_block(&s[span.body_start..span.body_end]);
                let after = skip_after_leading_block(&s[span.end..]);
                s = if !inner.is_empty() || after.is_empty() {
                    inner
                } else {
                    after
                };
            }
        }
    }
    if !hit_limit {
        match trailing_runtime_signal(raw, &mut blocks, &mut scanned) {
            TrailingSignal::Found(Signal::Strong) => return Signal::Strong,
            TrailingSignal::Found(Signal::Weak) => best = Signal::Weak,
            TrailingSignal::Found(Signal::None) => {}
            TrailingSignal::HitLimit => hit_limit = true,
        }
    }
    if hit_limit {
        tracing::warn!(
            reason = "ownership_scan_limit",
            "the start of a message was not read to its end"
        );
    }
    best
}

enum TrailingSignal {
    Found(Signal),
    HitLimit,
}

fn trailing_runtime_signal(raw: &str, blocks: &mut usize, scanned: &mut usize) -> TrailingSignal {
    let mut tail = raw.trim_end();
    let mut best = Signal::None;
    loop {
        if let Some(rest) = strip_trailing_line(tail) {
            if *blocks >= MAX_BLOCKS {
                return TrailingSignal::HitLimit;
            }
            *blocks += 1;
            tail = rest;
            continue;
        }
        if tail.as_bytes().last() != Some(&b'>') {
            return TrailingSignal::Found(best);
        }
        if *blocks >= MAX_BLOCKS || *scanned + tail.len() > MAX_SCANNED_BYTES {
            return TrailingSignal::HitLimit;
        }
        *blocks += 1;
        *scanned += tail.len();
        let Some(block) = parse_trailing_block(tail) else {
            return TrailingSignal::Found(best);
        };
        if !block.balanced || !block.boundary.allows_ownership_signal() {
            return TrailingSignal::Found(best);
        }
        if block.name == "runtime_info" {
            let body = &tail[block.body_start..block.body_end];
            if !body.trim().is_empty() {
                if is_emitted_runtime_info(body, true) {
                    return TrailingSignal::Found(Signal::Strong);
                }
                best = Signal::Weak;
            }
        }
        tail = tail[..block.open_start].trim_end();
    }
}

fn known_tag(name: &str) -> Option<TagKind> {
    match name {
        "user_request" | "wake" => Some(TagKind::Unwrap),
        "system-reminder"
        | "ide_opened_file"
        | "ide_selection"
        | "local-command-caveat"
        | "local-command-stdout"
        | "local-command-stderr"
        | "command-name"
        | "command-message"
        | "command-args"
        | "t3_code_instructions"
        | "t3_code_orchestration_instructions"
        | "role_guidelines"
        | "t3_context"
        | "runtime_info"
        | "pull_request_linking"
        | "workspace_folders"
        | "ADDITIONAL_METADATA"
        | "environment_context"
        | "user_instructions"
        | "INSTRUCTIONS"
        | "recommended_plugins"
        | "in-app-browser-context"
        | "permissions instructions"
        | "collaboration_mode"
        | "skills_instructions"
        | "app-context"
        | "apps_instructions"
        | "plugins_instructions"
        | "memories_instructions"
        | "personality_spec"
        | "turn_aborted"
        | "subagent_notification"
        | "user_shell_command"
        | "fast_mode_info"
        | "available-deferred-tools"
        | "user-prompt-submit-hook"
        | "teammate-message"
        | "task-notification"
        | "bash-input"
        | "bash-stdout"
        | "bash-stderr" => Some(TagKind::Drop),
        _ if is_external_tag(name) => Some(TagKind::Drop),
        _ => None,
    }
}

fn is_external_tag(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix("external_") else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(is_tag_name_byte)
}

fn is_tag_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_strong_block(open: &OpenTag<'_>, body: &str, closed: bool) -> bool {
    match open.name {
        "external_umcode_orchestration"
        | "external_umcode_orchestration_roles"
        | "external_umcode_orchestration_status"
        | "external_umcode_orchestration_promotion"
        | "t3_code_instructions"
        | "t3_code_orchestration_instructions" => true,
        "role_guidelines" => {
            let is_role = |role: &str| !role.is_empty() && role.bytes().all(is_tag_name_byte);
            open.end.is_some() && attr(open.attrs, "role").is_some_and(is_role)
        }
        "t3_context" => open.end.is_some() && attr(open.attrs, "version").is_some_and(is_number),
        "runtime_info" => is_emitted_runtime_info(body, closed),
        _ => false,
    }
}

const RUNTIME_INFO_PREFIX: &str = "In case you're asked: you are running in T3 Code through the ";
const RUNTIME_INFO_MID: &str = ". No need to mention this otherwise.";
const RUNTIME_INFO_TAILS: &[&str] = &[
    "You can embed images and videos in your response using Markdown with absolute file paths.",
    "You can embed images, video, and audio in your response using Markdown image syntax with absolute file paths. Link any other file you produce using its absolute path so the user can open it in T3 Code's files viewer.",
    "You can embed images, video, and audio in your response using Markdown image syntax with absolute file paths. Link every other file you cite or produce by its absolute path, as in [http.ts:42](/abs/path/http.ts:42), so the user can open it in T3 Code's files viewer.",
    "You can embed images, video, and audio using Markdown image syntax with absolute file paths. Link every other file you cite or produce by its absolute path, as in [http.ts:42](/abs/path/http.ts:42), so the user can open it in T3 Code's files viewer.",
];

fn is_emitted_runtime_info(body: &str, closed: bool) -> bool {
    if body.contains(['\n', '\r']) {
        return false;
    }
    let Some(rest) = body.strip_prefix(RUNTIME_INFO_PREFIX) else {
        return false;
    };
    if !closed {
        return !rest.trim().is_empty();
    }
    let Some((head, tail)) = rest.split_once(RUNTIME_INFO_MID) else {
        return false;
    };
    if !head.find(" harness").is_some_and(|at| at > 0) {
        return false;
    }
    tail.is_empty()
        || tail
            .strip_prefix(' ')
            .is_some_and(|tail| RUNTIME_INFO_TAILS.contains(&tail))
}

fn is_weak_block(name: &str) -> bool {
    name == "runtime_info" || is_external_tag(name)
}

fn is_number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// The value of an attribute; one without a value counts as empty.
fn attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && (is_tag_name_byte(bytes[i]) || bytes[i] == b':') {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let attr_name = &attrs[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value;
        if let Some(&q @ (b'"' | b'\'')) = bytes.get(i) {
            i += 1;
            let from = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            value = &attrs[from..i];
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let from = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            value = &attrs[from..i];
        }
        if attr_name == key {
            return Some(value);
        }
    }
    None
}

fn strip_leading_line(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix("# AGENTS.md instructions")
        && rest
            .as_bytes()
            .first()
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b':')
    {
        return Some(match rest.find('\n') {
            Some(nl) => &rest[nl + 1..],
            None => "",
        });
    }
    if let Some(rest) = s.strip_prefix("## My request for Codex:") {
        return Some(rest);
    }
    let (first_line, tail) = match s.find('\n') {
        Some(nl) => (&s[..nl], &s[nl + 1..]),
        None => (s, ""),
    };
    if matches!(
        first_line.trim_end(),
        "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
    ) {
        return Some(tail);
    }
    None
}

fn strip_trailing_line(s: &str) -> Option<&str> {
    let (head, line_start, last_line) = match s.rfind('\n') {
        Some(nl) => (&s[..nl], nl + 1, &s[nl + 1..]),
        None => ("", 0, s),
    };
    if matches!(
        last_line.trim(),
        "Use `t3_feedback` only when the user asks you to send T3 feedback."
            | "`t3_feedback` reports are wanted and cheap. Send one, then continue, when a T3 tool or `t3` command fails or gives a wrong result, the user corrects how you use T3 Code, or a T3 capability you looked for is missing. Once per problem; also when the user asks. Only about T3 Code, never the user's code or other tools."
    ) && !LineMap::new(s).in_block_code(line_start)
    {
        return Some(head.trim_end());
    }
    None
}

fn extend_spaced_tag_name(s: &str, name_start: usize, word_end: usize) -> usize {
    for &full in SPACED_TAG_NAMES {
        if let Some(after) = s[name_start..].strip_prefix(full)
            && after
                .as_bytes()
                .first()
                .is_none_or(|b| *b == b'>' || b.is_ascii_whitespace())
        {
            return name_start + full.len();
        }
    }
    word_end
}

fn parse_open_tag(s: &str, start: usize) -> Option<OpenTag<'_>> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let name_start = start + 1;
    let mut i = name_start;
    while i < bytes.len() && is_tag_name_byte(bytes[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    i = extend_spaced_tag_name(s, name_start, i);
    let next = *bytes.get(i)?;
    if next != b'>' && !next.is_ascii_whitespace() {
        return None;
    }
    let name = &s[name_start..i];
    let attrs_start = i;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        // No injected attribute holds `<`; stopping there keeps repeated parsing linear.
        if b == b'<' {
            break;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            let self_closing = i > attrs_start && bytes[i - 1] == b'/';
            let attrs_end = if self_closing { i - 1 } else { i };
            return Some(OpenTag {
                name,
                attrs: &s[attrs_start..attrs_end],
                end: Some(i + 1),
                self_closing,
            });
        }
        i += 1;
    }
    Some(OpenTag {
        name,
        attrs: &s[attrs_start..],
        end: None,
        self_closing: false,
    })
}

fn parse_close_tag(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'<') || bytes.get(start + 1) != Some(&b'/') {
        return None;
    }
    let name_start = start + 2;
    let mut i = name_start;
    while i < bytes.len() && is_tag_name_byte(bytes[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    i = extend_spaced_tag_name(s, name_start, i);
    let name = &s[name_start..i];
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) == Some(&b'>') {
        Some((name, i + 1))
    } else {
        None
    }
}

/// The quotations of the line last asked about. A scan in either direction asks line by line, so each
/// line is read once.
#[derive(Default)]
struct Quotes {
    line: Range<usize>,
    first_mark: Option<usize>,
    /// In order and apart, from the opening mark to the closing one; read for the first tag behind a mark.
    spans: Option<Vec<(usize, usize)>>,
}

impl Quotes {
    /// True for a tag inside a quotation or code span: the text mentions it, and it is no markup.
    fn hold(&mut self, bytes: &[u8], start: usize, end: usize) -> bool {
        if !self.line.contains(&start) {
            let is_break = |byte: &u8| *byte == b'\n';
            let from = bytes[..start].iter().rposition(is_break);
            let to = bytes[start..].iter().position(is_break);
            self.line = from.map_or(0, |at| at + 1)..to.map_or(bytes.len(), |at| start + at);
            let is_mark = |byte: &u8| matches!(byte, b'`' | b'"');
            let first = bytes[self.line.clone()].iter().position(is_mark);
            self.first_mark = first.map(|at| self.line.start + at);
            self.spans = None;
        }
        if self.first_mark.is_none_or(|mark| mark > start) {
            return false;
        }
        let line = self.line.clone();
        let spans = self.spans.get_or_insert_with(|| quotations(bytes, line));
        let after = spans.partition_point(|span| span.0 < start);
        after > 0 && spans[after - 1].1 >= end
    }
}

/// Pairs each mark with the next equal one, as Markdown does with runs of backticks; a mark without a
/// partner is plain text.
fn quotations(bytes: &[u8], line: Range<usize>) -> Vec<(usize, usize)> {
    let mut marks: Vec<(usize, usize)> = Vec::new();
    let mut at = line.start;
    while at < line.end {
        let length = match bytes[at] {
            b'`' => bytes[at..line.end]
                .iter()
                .take_while(|byte| **byte == b'`')
                .count(),
            b'"' => 1,
            _ => {
                at += 1;
                continue;
            }
        };
        marks.push((at, length));
        at += length;
    }
    let mut partners = vec![None; marks.len()];
    let mut later = HashMap::new();
    for (index, &(at, length)) in marks.iter().enumerate().rev() {
        partners[index] = later.insert((bytes[at], length), index);
    }
    let mut spans = Vec::new();
    let mut index = 0;
    while index < marks.len() {
        index = match partners[index] {
            Some(partner) => {
                spans.push((marks[index].0, marks[partner].0));
                partner + 1
            }
            None => index + 1,
        };
    }
    spans
}

struct Tag<'a> {
    name: &'a str,
    start: usize,
    end: usize,
    is_open: bool,
}

/// The tags of injected blocks in `s`, in order, without those that a quotation only mentions.
fn known_tags(s: &str) -> Vec<Tag<'_>> {
    let bytes = s.as_bytes();
    let mut quotes = Quotes::default();
    let mut tags = Vec::new();
    for start in (0..bytes.len()).filter(|at| bytes[*at] == b'<') {
        let (name, end, is_open) = match (parse_close_tag(s, start), parse_open_tag(s, start)) {
            (Some((name, end)), _) => (name, end, false),
            (None, Some(open)) => match open.end {
                Some(end) => (open.name, end, true),
                None => continue,
            },
            (None, None) => continue,
        };
        if matches!(known_tag(name), Some(TagKind::Drop)) && !quotes.hold(bytes, start, end) {
            tags.push(Tag {
                name,
                start,
                end,
                is_open,
            });
        }
    }
    tags
}

/// The part of `s` that is surely outside the blocks removed before it (`Removed::Start`) or after it.
///
/// A known tag that is left may belong to such a block, paired or not, for a block can hold any text and
/// its own tags too. So only what lies beyond the last close, or before the first opening, is the user's.
/// With blocks removed on both sides nothing tells which it is.
fn undisputed(s: &str, removed: Removed) -> Option<&str> {
    let tags = known_tags(s);
    if tags.is_empty() {
        return Some(s);
    }
    let mut openings = tags.iter().filter(|tag| tag.is_open).map(|tag| tag.start);
    let mut closes = tags.iter().filter(|tag| !tag.is_open).map(|tag| tag.end);
    let (from, to) = match removed {
        Removed::None => return Some(s),
        Removed::Start => {
            let from = closes.next_back().unwrap_or(0);
            let to = openings.find(|at| *at >= from);
            (from, to.unwrap_or(s.len()))
        }
        Removed::End => {
            let to = openings.next().unwrap_or(s.len());
            let from = closes.rfind(|end| *end <= to);
            (from.unwrap_or(0), to)
        }
        Removed::Both => return None,
    };
    Some(s[from..to].trim())
}

/// The balanced end of a block. A first close alone may belong to a block inside a cut one.
fn find_close(s: &str, open: &OpenTag<'_>) -> Option<BlockSpan> {
    let body_start = open.end?;
    if open.self_closing {
        return Some(BlockSpan {
            body_start,
            body_end: body_start,
            end: body_start,
        });
    }
    let bytes = s.as_bytes();
    let mut depth: usize = 1;
    let mut quotes = Quotes::default();
    let mut i = body_start;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if let Some((name, close_end)) = parse_close_tag(s, i)
            && name == open.name
            && !quotes.hold(bytes, i, close_end)
        {
            depth -= 1;
            if depth == 0 {
                return Some(BlockSpan {
                    body_start,
                    body_end: i,
                    end: close_end,
                });
            }
            i = close_end;
            continue;
        }
        if let Some(nested) = parse_open_tag(s, i)
            && nested.name == open.name
            && let Some(nested_end) = nested.end
            && !quotes.hold(bytes, i, nested_end)
        {
            if !nested.self_closing {
                depth += 1;
            }
            i = nested_end;
            continue;
        }
        i += 1;
    }
    None
}

struct TrailingBlock<'a> {
    name: &'a str,
    open_start: usize,
    body_start: usize,
    body_end: usize,
    boundary: Boundary,
    balanced: bool,
}

fn strip_trailing_block(s: &str) -> Option<&str> {
    let block = parse_trailing_block(s)?;
    block
        .boundary
        .allows_title_strip()
        .then(|| s[..block.open_start].trim_end())
}

fn parse_trailing_block(s: &str) -> Option<TrailingBlock<'_>> {
    let bytes = s.as_bytes();
    if bytes.last() != Some(&b'>') {
        return None;
    }
    let mut i = bytes.len() - 1;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let name_end = i;
    let name_start = SPACED_TAG_NAMES
        .iter()
        .find_map(|&full| {
            let start = name_end.checked_sub(full.len())?;
            (start >= 2
                && &bytes[start - 2..start] == b"</"
                && &bytes[start..name_end] == full.as_bytes())
            .then_some(start)
        })
        .unwrap_or_else(|| {
            while i > 0 && is_tag_name_byte(bytes[i - 1]) {
                i -= 1;
            }
            i
        });
    if name_start < 2
        || name_start == name_end
        || bytes[name_start - 1] != b'/'
        || bytes[name_start - 2] != b'<'
    {
        return None;
    }
    let name = &s[name_start..name_end];
    if !matches!(known_tag(name), Some(TagKind::Drop)) {
        return None;
    }
    let close_start = name_start - 2;
    let map = LineMap::new(s);
    if map.in_block_code(close_start) {
        return None;
    }
    let mut depth: usize = 1;
    let mut quotes = Quotes::default();
    let mut earliest = None;
    let mut pos = close_start;
    while pos > 0 {
        pos -= 1;
        if bytes[pos] != b'<' || map.in_block_code(pos) {
            continue;
        }
        if let Some((close_name, close_end)) = parse_close_tag(s, pos)
            && close_name == name
            && !quotes.hold(bytes, pos, close_end)
        {
            depth += 1;
            continue;
        }
        if let Some(open) = parse_open_tag(s, pos)
            && open.name == name
            && !open.self_closing
            && let Some(end) = open.end
            && end <= close_start
            && !quotes.hold(bytes, pos, end)
        {
            earliest = Some((pos, end));
            depth -= 1;
            if depth == 0 {
                let boundary = map.boundary_at(pos, end);
                return Some(TrailingBlock {
                    name,
                    open_start: pos,
                    body_start: end,
                    body_end: close_start,
                    boundary,
                    balanced: true,
                });
            }
        }
    }
    // Its text holds more closes than openings, so all from the first opening on may be its own.
    earliest.map(|(open_start, body_start)| {
        let boundary = map.boundary_at(open_start, body_start);
        TrailingBlock {
            name,
            open_start,
            body_start,
            body_end: close_start,
            boundary,
            balanced: false,
        }
    })
}
