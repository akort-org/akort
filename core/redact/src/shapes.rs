use std::ops::Range;

use crate::matcher::Offsets;

const MIN_LEN: usize = 8;
const TOKEN_PREFIXES: [&str; 11] = [
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AIza",
    "AKIA",
    "tok_",
];

/// Excludes `=`, so `KEY=sk-...` splits there and the value still shows its prefix.
const fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/')
}

/// Ranges of well-known token shapes, JWTs, and whatever follows `Bearer` or `Basic`.
///
/// A token may also start at one of the `breaks`, where a known secret ends, or `anywhere` in a word.
pub(crate) fn credential_spans(text: &str, breaks: &Offsets, anywhere: bool) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut after_scheme = false;
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        if !is_token_char(c) {
            after_scheme &= c.is_whitespace();
            at += c.len_utf8();
            continue;
        }
        let end = text[at..]
            .find(|c: char| !is_token_char(c))
            .map_or(text.len(), |len| at + len);
        let second_last_dot = text[at..end]
            .rmatch_indices('.')
            .nth(1)
            .map(|(dot, _)| at + dot);
        let hidden_from = if after_scheme {
            Some(at)
        } else {
            token_starts(text, at..end, breaks, anywhere).find(|&start| {
                let has_two_dots = second_last_dot.is_some_and(|dot| start <= dot);
                looks_secret(&text[start..end], has_two_dots)
            })
        };
        if let Some(from) = hidden_from {
            let padding = match after_scheme {
                true => text[end..].bytes().take_while(|b| *b == b'=').count(),
                false => 0,
            };
            spans.push(from..end + padding);
        }
        after_scheme = token_starts(text, at..end, breaks, anywhere).any(|start| {
            let word = &text[start..end];
            word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic")
        });
        at = end;
    }
    spans
}

/// Where a secret may start in `token`: at its start, after `/` or `+`, at each break inside it, or `anywhere`.
fn token_starts<'a>(
    text: &'a str,
    token: Range<usize>,
    breaks: &'a Offsets,
    anywhere: bool,
) -> impl Iterator<Item = usize> + 'a {
    let inside = (token.start + 1..token.end).filter(move |&at| {
        anywhere || matches!(text.as_bytes()[at - 1], b'/' | b'+') || breaks.contains(at)
    });
    std::iter::once(token.start).chain(inside)
}

fn looks_secret(token: &str, has_two_dots: bool) -> bool {
    token.len() >= MIN_LEN
        && (TOKEN_PREFIXES
            .iter()
            .any(|prefix| token.starts_with(prefix))
            || (token.starts_with("eyJ") && has_two_dots))
}
