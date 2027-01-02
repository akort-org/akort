//! Compares [`KnownValues`] with the code it replaced, which is kept here only for that.

use super::*;

const CASES: usize = 20_000;
const PIECES: [&str; 16] = [
    "a", "b", "gh", "p_", "ghp_", "ghp_abab", "sk-", "sk-abab", "eyJ.a.b", " ", "bearer ",
    "Basic ", "[", "]", "/", "1",
];

/// Xorshift with a fixed seed, so every run checks the same cases.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    fn text(&mut self) -> String {
        (0..3 + self.below(7))
            .map(|_| PIECES[self.below(PIECES.len())])
            .collect()
    }

    fn slice<'a>(&mut self, text: &'a str) -> &'a str {
        let start = self.below(text.len());
        let len = match self.below(2) {
            0 => 1 + self.below(5),
            _ => 8 + self.below(8),
        };
        &text[start..text.len().min(start + len)]
    }

    fn value(&mut self, text: &str) -> String {
        let marker = [REDACTED, REDACTED_UPPERCASE][self.below(2)];
        let cut = self.below(marker.len() + 1);
        let slice = self.slice(text);
        let other = self.slice(text);
        match self.below(8) {
            0 => format!("{slice}{}", &marker[..cut]),
            1 => format!("{}{slice}", &marker[cut..]),
            2 => format!("{slice}{marker}{other}"),
            3 => marker[cut / 2..marker.len() - cut / 3].to_owned(),
            _ => slice.to_owned(),
        }
    }
}

impl Random {
    /// A value, a few letters and a token, with values that overlap the first two or a marker in their place.
    fn seam(&mut self) -> (String, Vec<String>) {
        const VALUE: &str = "value-abab-value-abab";
        let letters = ["gh", "ghgh", "aa", "aaa", "b", " a"][self.below(6)];
        let token = ["ghp_abab", "sk-ababa", "bearer ab"][self.below(3)];
        let after_marker = &letters[..self.below(letters.len() + 1)];
        let tail = &VALUE[1 + self.below(12)..];
        let after_tail = &letters[..self.below(letters.len() + 1)];
        let values = vec![
            VALUE.to_owned(),
            format!("{REDACTED_UPPERCASE}{after_marker}"),
            format!("{tail}{after_tail}"),
        ];
        (format!("{VALUE}{letters}{token}"), values)
    }

    fn case(&mut self, index: usize) -> (String, Vec<String>) {
        if index.is_multiple_of(4) {
            return self.seam();
        }
        let text = self.text();
        let values = (0..1 + self.below(4)).map(|_| self.value(&text)).collect();
        (text, values)
    }
}

/// Bytes with their offset in the original text; a marker's bytes have none.
type Traced = Vec<(u8, Option<usize>)>;

fn traced(text: &str) -> Traced {
    text.bytes().zip((0..).map(Some)).collect()
}

fn text_of(traced: &Traced) -> String {
    traced.iter().map(|(byte, _)| char::from(*byte)).collect()
}

/// Puts one marker for each run of bytes in `hidden`.
fn cover_runs(text: &Traced, hidden: &[Range<usize>], marker: &str) -> Traced {
    let mut out = Traced::new();
    let mut after_marker = false;
    for (at, byte) in text.iter().enumerate() {
        let is_hidden = hidden.iter().any(|range| range.contains(&at));
        if is_hidden && !after_marker {
            out.extend(marker.bytes().map(|byte| (byte, None)));
        } else if !is_hidden {
            out.push(*byte);
        }
        after_marker = is_hidden;
    }
    out
}

/// Every occurrence of `value`, found the slow way.
fn occurrences(text: &str, value: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let alone = |at: Option<&u8>| at.is_none_or(|byte| !byte.is_ascii_alphanumeric());
    (0..text.len())
        .filter(|&at| text[at..].starts_with(value))
        .map(|at| at..at + value.len())
        .filter(|span| {
            value.len() >= 6
                || (alone(span.start.checked_sub(1).and_then(|at| bytes.get(at)))
                    && alone(bytes.get(span.end)))
        })
        .collect()
}

mod old_evals {
    use super::*;

    const MARKER: &str = "[REDACTED]";
    const PREFIXES: [&str; 11] = [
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

    pub(super) fn forms(values: &[String]) -> Vec<String> {
        let mut secrets: Vec<String> = Vec::new();
        for value in values.iter().filter(|value| value.len() >= 8) {
            let quoted = serde_json::to_string(value).unwrap();
            let escaped = quoted.trim_matches('"').to_owned();
            let slashed = escaped.replace('/', "\\/");
            for form in [value.to_owned(), escaped, slashed] {
                if !secrets.contains(&form) {
                    secrets.push(form);
                }
            }
            secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        }
        secrets
    }

    pub(super) fn scrub(secrets: &[String], text: &str) -> String {
        let mut out = text.to_owned();
        for secret in secrets {
            out = out.replace(secret.as_str(), MARKER);
        }
        scrub_shapes(&out)
    }

    const fn is_token_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
    }

    fn looks_secret(token: &str) -> bool {
        if token.len() < 8 {
            return false;
        }
        PREFIXES.iter().any(|prefix| token.starts_with(prefix))
            || (token.starts_with("eyJ") && token.matches('.').count() >= 2)
    }

    fn scrub_shapes(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut token = String::new();
        let mut after_bearer = false;
        let flush = |token: &mut String, out: &mut String, after_bearer: &mut bool| {
            if token.is_empty() {
                return;
            }
            if *after_bearer || looks_secret(token) {
                out.push_str(MARKER);
            } else {
                out.push_str(token);
            }
            *after_bearer = token.eq_ignore_ascii_case("bearer");
            token.clear();
        };
        for c in text.chars() {
            if is_token_char(c) {
                token.push(c);
            } else {
                flush(&mut token, &mut out, &mut after_bearer);
                if !c.is_whitespace() {
                    after_bearer = false;
                }
                out.push(c);
            }
        }
        flush(&mut token, &mut out, &mut after_bearer);
        out
    }

    /// The same two passes with offsets: the result, and the original bytes of each token they hid.
    pub(super) fn traced_scrub(secrets: &[String], text: &str) -> (Traced, Vec<usize>) {
        let mut view = traced(text);
        for secret in secrets {
            let current = text_of(&view);
            let mut next = Traced::new();
            let mut copied = 0;
            for (at, _) in current.match_indices(secret.as_str()) {
                next.extend(&view[copied..at]);
                next.extend(traced_marker());
                copied = at + secret.len();
            }
            next.extend(&view[copied..]);
            view = next;
        }
        let mut out = Traced::new();
        let mut tokens = Vec::new();
        let mut after_bearer = false;
        for run in view.chunk_by(|a, b| is_token_byte(a) && is_token_byte(b)) {
            let token = text_of(&run.to_vec());
            if !is_token_byte(&run[0]) {
                after_bearer &= token.chars().all(char::is_whitespace);
                out.extend(run);
                continue;
            }
            if after_bearer || looks_secret(&token) {
                tokens.extend(run.iter().filter_map(|(_, origin)| *origin));
                out.extend(traced_marker());
            } else {
                out.extend(run);
            }
            after_bearer = token.eq_ignore_ascii_case("bearer");
        }
        (out, tokens)
    }

    fn is_token_byte(byte: &(u8, Option<usize>)) -> bool {
        is_token_char(char::from(byte.0))
    }

    fn traced_marker() -> impl Iterator<Item = (u8, Option<usize>)> {
        MARKER.bytes().map(|byte| (byte, None))
    }
}

mod old_mcp {
    use super::*;

    pub(super) fn needles(headers: &[String]) -> Vec<&str> {
        let mut needles = Vec::new();
        for raw in headers {
            if !raw.is_empty() {
                needles.push(raw.as_str());
            }
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                needles.push(trimmed);
            }
            if let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace)
                && ["bearer", "basic", "token", "apikey", "api-key"]
                    .iter()
                    .any(|known| scheme.eq_ignore_ascii_case(known))
            {
                let cred = rest.trim();
                if !cred.is_empty() && !cred.contains(char::is_whitespace) {
                    needles.push(cred);
                }
            }
        }
        needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        needles.dedup();
        needles
    }

    /// What the old left-to-right scan replaced.
    pub(super) fn hidden(text: &str, needles: &[&str]) -> Vec<Range<usize>> {
        let mut hidden = Vec::new();
        let mut i = 0;
        while i < text.len() {
            if let Some(needle) = needles
                .iter()
                .find(|needle| matches_needle(text, i, needle))
            {
                hidden.push(i..i + needle.len());
                i += needle.len();
            } else {
                i += 1;
            }
        }
        hidden
    }

    fn matches_needle(text: &str, at: usize, needle: &str) -> bool {
        if !text[at..].starts_with(needle) {
            return false;
        }
        if needle.len() >= 6 {
            return true;
        }
        let before = text[..at].chars().next_back();
        let after = text[at + needle.len()..].chars().next();
        before.is_none_or(|ch| !ch.is_alphanumeric())
            && after.is_none_or(|ch| !ch.is_alphanumeric())
    }
}

/// Checks one text and returns whether it was hidden whole; `old_hidden` must stay hidden.
fn check(
    known: &KnownValues,
    text: &str,
    marker: &str,
    with_shapes: bool,
    old_hidden: &[usize],
) -> bool {
    let shown = known.hide(text, marker, with_shapes);
    let context = || format!("{text:?} with {:?} gives {shown:?}", known.forms);

    let mut expected = cover_runs(&traced(text), &known.find(text, with_shapes), marker);
    if with_shapes {
        let again = known.find_shapes(&text_of(&expected), &Offsets::default());
        expected = cover_runs(&expected, &again, marker);
    }
    if shown == marker {
        return text_of(&expected) != marker;
    }
    assert_eq!(shown, text_of(&expected), "{}", context());

    for form in &known.forms {
        assert!(
            occurrences(&shown, form).is_empty(),
            "{form:?}: {}",
            context()
        );
    }
    let is_shown = |at: usize| expected.iter().any(|(_, origin)| *origin == Some(at));
    for form in &known.forms {
        for at in occurrences(text, form).into_iter().flatten() {
            assert!(!is_shown(at), "byte {at} of {form:?}: {}", context());
        }
    }
    for &at in old_hidden {
        assert!(!is_shown(at), "byte {at}, hidden before: {}", context());
    }
    false
}

#[test]
fn nothing_the_old_code_hid_is_shown() {
    let mut random = Random(0x5EED_CAFE_F00D_1234);
    let (mut whole_evals, mut whole_mcp, mut tokens_hidden) = (0, 0, 0);
    for index in 0..CASES {
        let (text, values) = random.case(index);

        let mut evals = KnownValues::default();
        for value in values.iter().filter(|value| value.len() >= 8) {
            evals.add(value);
        }
        let old_forms = old_evals::forms(&values);
        let (old_view, old_tokens) = old_evals::traced_scrub(&old_forms, &text);
        assert_eq!(text_of(&old_view), old_evals::scrub(&old_forms, &text));
        tokens_hidden += usize::from(!old_tokens.is_empty());
        whole_evals += usize::from(check(&evals, &text, REDACTED_UPPERCASE, true, &old_tokens));

        let mut mcp = KnownValues::default();
        for value in &values {
            mcp.add_header_value(value);
        }
        let old_hidden: Vec<usize> = old_mcp::hidden(&text, &old_mcp::needles(&values))
            .into_iter()
            .flatten()
            .collect();
        whole_mcp += usize::from(check(&mcp, &text, REDACTED, false, &old_hidden));
    }
    println!(
        "of {CASES} texts, hidden whole: {whole_evals} by evals, {whole_mcp} by MCP; with an old token: {tokens_hidden}"
    );
    assert!(whole_evals > 0 && whole_mcp > 0 && tokens_hidden > CASES / 10);
}
