// SPDX-License-Identifier: AGPL-3.0-only
//! Pure stripping and ownership-signal classification for injected prompt envelopes.

mod markdown;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::ops::Range;

use markdown::{
    Boundary, LineMap, skip_after_leading_block_offset, skip_leading_blank_lines_offset,
    trim_end_offset, trim_non_code_start_offset,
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

fn trim_range_for_title(raw: &str, range: Range<usize>) -> Range<usize> {
    let end = trim_end_offset(raw, range.start, range.end);
    let start = trim_non_code_start_offset(raw, range.start, end);
    start..end
}

/// `Err` names why the user's text cannot be told from injected text.
fn own_text(raw: &str) -> Result<Option<&str>, &'static str> {
    const AMBIGUOUS: &str = "title_ambiguous";
    if raw.len() > MAX_SCANNED_BYTES {
        return Err("title_scan_limit");
    }
    let map = LineMap::new(raw);
    let mut range = trim_range_for_title(raw, 0..raw.len());
    let mut removed = Removed::None;
    // The names of the blocks removed at the start. The real close of one may still follow.
    let mut started: Vec<&str> = Vec::new();
    let mut unwraps = 0usize;
    let mut scanned = 0usize;
    for _ in 0..MAX_BLOCKS {
        scanned += range.len();
        if scanned > MAX_SCANNED_BYTES {
            break;
        }
        if raw[range.clone()].trim().is_empty() {
            return Ok(None);
        }
        if let Some(rest) = strip_leading_line(&raw[range.clone()]) {
            let next_start = range.end - rest.len();
            range = trim_range_for_title(raw, next_start..range.end);
            continue;
        }
        let known = parse_open_tag(&raw[..range.end], range.start)
            .filter(|open| {
                let tag_end = open.end.unwrap_or(range.end);
                map.boundary_at(range.start, tag_end).allows_title_strip()
            })
            .and_then(|open| Some((known_tag(open.name)?, open)));
        if !matches!(known, Some((TagKind::Drop, _))) {
            if let Some(new_end) = strip_trailing_line(raw, range.clone(), &map) {
                range = range.start..new_end;
                removed = removed.at_end();
                continue;
            }
            if let Some(block_start) = strip_trailing_block(raw, range.clone(), &map) {
                let block = known_tags(raw, block_start..range.end, &map);
                let mut closes = block.iter().filter(|tag| !tag.is_open);
                if closes.any(|tag| started.contains(&tag.name)) {
                    return Err(AMBIGUOUS);
                }
                range = range.start..trim_end_offset(raw, range.start, block_start);
                removed = removed.at_end();
                continue;
            }
        }
        let Some((kind, open)) = known else {
            let own = undisputed(raw, range.clone(), removed, &map).ok_or(AMBIGUOUS)?;
            if own == range {
                let title = raw[range.clone()].trim();
                return Ok((!title.is_empty()).then_some(title));
            }
            range = own;
            continue;
        };
        let Some(span) = find_close(raw, &open, range.end, &map) else {
            return Ok(None);
        };
        let after_start = trim_non_code_start_offset(raw, span.end, range.end);
        match kind {
            TagKind::Drop => {
                range = after_start..range.end;
                removed = removed.at_start();
                started.push(open.name);
            }
            TagKind::Unwrap => {
                unwraps += 1;
                if unwraps > MAX_UNWRAP_DEPTH {
                    return Ok(None);
                }
                // The wrapper may be a part of a block that was cut too early, or hold one that was.
                if !known_tags(raw, after_start..range.end, &map).is_empty() {
                    if matches!(removed, Removed::None) {
                        return Err(AMBIGUOUS);
                    }
                    range = after_start..range.end;
                    continue;
                }
                removed = Removed::None;
                started.clear();
                let inner_end = trim_end_offset(raw, span.body_start, span.body_end);
                let inner_start = trim_non_code_start_offset(raw, span.body_start, inner_end);
                range = if inner_start < inner_end || after_start >= range.end {
                    inner_start..inner_end
                } else {
                    after_start..range.end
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
    if raw.len() > MAX_SCANNED_BYTES {
        tracing::warn!(
            reason = "ownership_scan_limit",
            "the start of a message was not read to its end"
        );
        return Signal::None;
    }
    let map = LineMap::new(raw);
    let mut pos = skip_leading_blank_lines_offset(raw, 0, raw.len());
    let mut end = raw.len();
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
        scanned += end - pos;
        if scanned > MAX_SCANNED_BYTES {
            hit_limit = true;
            break;
        }
        if let Some(rest) = strip_leading_line(&raw[pos..end]) {
            pos = skip_leading_blank_lines_offset(raw, end - rest.len(), end);
            continue;
        }
        let Some(open) = parse_open_tag(&raw[..end], pos) else {
            break;
        };
        if map.in_code_or_quote(pos) {
            break;
        }
        let Some(kind) = known_tag(open.name) else {
            break;
        };
        let span = find_close(raw, &open, end, &map);
        // An empty or self-closing tag is an example, never what Umcode injects.
        let has_body = match &span {
            Some(span) => !raw[span.body_start..span.body_end].trim().is_empty(),
            None => cut,
        };
        if has_body {
            let body = match &span {
                Some(span) => &raw[span.body_start..span.body_end],
                None => open.end.map_or("", |start| &raw[start..end]),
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
                pos = skip_after_leading_block_offset(raw, body_start, end);
                continue;
            }
            break;
        };
        match kind {
            TagKind::Drop => {
                pos = skip_after_leading_block_offset(raw, span.end, end);
            }
            TagKind::Unwrap => {
                unwraps += 1;
                if unwraps > MAX_UNWRAP_DEPTH {
                    hit_limit = true;
                    break;
                }
                let inner_start =
                    skip_after_leading_block_offset(raw, span.body_start, span.body_end);
                let after_start = skip_after_leading_block_offset(raw, span.end, end);
                if inner_start < span.body_end || after_start >= end {
                    pos = inner_start;
                    end = span.body_end;
                } else {
                    pos = after_start;
                }
            }
        }
    }
    if !hit_limit {
        match trailing_runtime_signal(raw, &map, &mut blocks, &mut scanned) {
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

fn trailing_runtime_signal(
    raw: &str,
    map: &LineMap<'_>,
    blocks: &mut usize,
    scanned: &mut usize,
) -> TrailingSignal {
    let mut end = trim_end_offset(raw, 0, raw.len());
    let mut best = Signal::None;
    loop {
        if let Some(new_end) = strip_trailing_line(raw, 0..end, map) {
            if *blocks >= MAX_BLOCKS {
                return TrailingSignal::HitLimit;
            }
            *blocks += 1;
            end = new_end;
            continue;
        }
        if raw.as_bytes()[..end].last() != Some(&b'>') {
            return TrailingSignal::Found(best);
        }
        if *blocks >= MAX_BLOCKS || *scanned + end > MAX_SCANNED_BYTES {
            return TrailingSignal::HitLimit;
        }
        *blocks += 1;
        *scanned += end;
        let Some(block) = parse_trailing_block(raw, 0..end, map) else {
            return TrailingSignal::Found(best);
        };
        if !block.balanced || !block.boundary.allows_ownership_signal() {
            return TrailingSignal::Found(best);
        }
        if block.name == "runtime_info" {
            let body = &raw[block.body_start..block.body_end];
            if !body.trim().is_empty() {
                if is_emitted_runtime_info(body, true) {
                    return TrailingSignal::Found(Signal::Strong);
                }
                best = Signal::Weak;
            }
        }
        end = trim_end_offset(raw, 0, block.open_start);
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

fn strip_trailing_line(raw: &str, range: Range<usize>, map: &LineMap<'_>) -> Option<usize> {
    let s = &raw[range.clone()];
    let (head_end, line_start, last_line) = match s.rfind('\n') {
        Some(nl) => (range.start + nl, range.start + nl + 1, &s[nl + 1..]),
        None => (range.start, range.start, s),
    };
    if matches!(
        last_line.trim(),
        "Use `t3_feedback` only when the user asks you to send T3 feedback."
            | "`t3_feedback` reports are wanted and cheap. Send one, then continue, when a T3 tool or `t3` command fails or gives a wrong result, the user corrects how you use T3 Code, or a T3 capability you looked for is missing. Once per problem; also when the user asks. Only about T3 Code, never the user's code or other tools."
    ) && !map.in_code_or_quote(line_start)
    {
        return Some(trim_end_offset(raw, range.start, head_end));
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

/// The tags of injected blocks in `raw[range]`, in order, without those in code or quotes.
fn known_tags<'a>(raw: &'a str, range: Range<usize>, map: &LineMap<'_>) -> Vec<Tag<'a>> {
    let window = &raw[..range.end];
    let bytes = window.as_bytes();
    let mut quotes = Quotes::default();
    let mut tags = Vec::new();
    for start in (range.start..range.end).filter(|at| bytes[*at] == b'<') {
        if map.in_code_or_quote(start) {
            continue;
        }
        let (name, end, is_open) = match (
            parse_close_tag(window, start),
            parse_open_tag(window, start),
        ) {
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

/// The part of `raw[range]` that is surely outside the blocks removed before it (`Removed::Start`) or after it.
fn undisputed(
    raw: &str,
    range: Range<usize>,
    removed: Removed,
    map: &LineMap<'_>,
) -> Option<Range<usize>> {
    let tags = known_tags(raw, range.clone(), map);
    if tags.is_empty() {
        return Some(range);
    }
    let mut openings = tags.iter().filter(|tag| tag.is_open).map(|tag| tag.start);
    let mut closes = tags.iter().filter(|tag| !tag.is_open).map(|tag| tag.end);
    let (from, to) = match removed {
        Removed::None => return Some(range),
        Removed::Start => {
            let from = closes.next_back().unwrap_or(range.start);
            let to = openings.find(|at| *at >= from);
            (from, to.unwrap_or(range.end))
        }
        Removed::End => {
            let to = openings.next().unwrap_or(range.end);
            let from = closes.rfind(|end| *end <= to);
            (from.unwrap_or(range.start), to)
        }
        Removed::Both => return None,
    };
    Some(trim_range_for_title(raw, from..to))
}

/// The balanced end of a block. A first close alone may belong to a block inside a cut one.
fn find_close(raw: &str, open: &OpenTag<'_>, end: usize, map: &LineMap<'_>) -> Option<BlockSpan> {
    let body_start = open.end?;
    if open.self_closing {
        return Some(BlockSpan {
            body_start,
            body_end: body_start,
            end: body_start,
        });
    }
    let window = &raw[..end];
    let bytes = window.as_bytes();
    let mut depth: usize = 1;
    let mut quotes = Quotes::default();
    let mut i = body_start;
    while i < end {
        if bytes[i] != b'<' || map.in_code_or_explicit_quote(i) {
            i += 1;
            continue;
        }
        if let Some((name, close_end)) = parse_close_tag(window, i)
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
        if let Some(nested) = parse_open_tag(window, i)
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

fn strip_trailing_block(raw: &str, range: Range<usize>, map: &LineMap<'_>) -> Option<usize> {
    let block = parse_trailing_block(raw, range, map)?;
    block
        .boundary
        .allows_title_strip()
        .then_some(block.open_start)
}

fn parse_trailing_block<'a>(
    raw: &'a str,
    range: Range<usize>,
    map: &LineMap<'_>,
) -> Option<TrailingBlock<'a>> {
    let window = &raw[..range.end];
    let bytes = window.as_bytes();
    if range.is_empty() || bytes.last() != Some(&b'>') {
        return None;
    }
    let mut i = range.end - 1;
    while i > range.start && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let name_end = i;
    let name_start = SPACED_TAG_NAMES
        .iter()
        .find_map(|&full| {
            let start = name_end.checked_sub(full.len())?;
            (start >= range.start + 2
                && &bytes[start - 2..start] == b"</"
                && &bytes[start..name_end] == full.as_bytes())
            .then_some(start)
        })
        .unwrap_or_else(|| {
            while i > range.start && is_tag_name_byte(bytes[i - 1]) {
                i -= 1;
            }
            i
        });
    if name_start < range.start + 2
        || name_start == name_end
        || bytes[name_start - 1] != b'/'
        || bytes[name_start - 2] != b'<'
    {
        return None;
    }
    let name = &window[name_start..name_end];
    if !matches!(known_tag(name), Some(TagKind::Drop)) {
        return None;
    }
    let close_start = name_start - 2;
    if map.in_code_or_quote(close_start) {
        return None;
    }
    let mut depth: usize = 1;
    let mut quotes = Quotes::default();
    let mut earliest = None;
    let mut pos = close_start;
    while pos > range.start {
        pos -= 1;
        if bytes[pos] != b'<' || map.in_code_or_quote(pos) {
            continue;
        }
        if let Some((close_name, close_end)) = parse_close_tag(window, pos)
            && close_name == name
            && !quotes.hold(bytes, pos, close_end)
        {
            depth += 1;
            continue;
        }
        if let Some(open) = parse_open_tag(window, pos)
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
