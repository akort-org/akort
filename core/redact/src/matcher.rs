use std::ops::Range;

/// A shorter value is hidden only where it stands alone, so that ordinary words stay intact.
const MIN_LEN_INSIDE_WORDS: usize = 6;

/// A set of text offsets, one bit each, so its size depends on the text and not on the number of matches.
#[derive(Default)]
pub(crate) struct Offsets {
    words: Vec<u64>,
}

impl Offsets {
    pub(crate) fn insert(&mut self, at: usize) {
        let word = at / 64;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1 << (at % 64);
    }

    pub(crate) fn contains(&self, at: usize) -> bool {
        self.words
            .get(at / 64)
            .is_some_and(|word| word & (1 << (at % 64)) != 0)
    }
}

/// What the matches of `value` cover in `text`, merged where they overlap or touch; every match end goes to `ends`.
pub(crate) fn cover(text: &str, value: &str, ends: &mut Offsets) -> Vec<Range<usize>> {
    let mut covered: Vec<Range<usize>> = Vec::new();
    let Some(first) = text.find(value) else {
        return covered;
    };
    let matcher = Matcher::new(value.as_bytes());
    let mut matched = 0;
    for (at, byte) in text.bytes().enumerate().skip(first) {
        matched = matcher.advance(matched, byte);
        if matched < value.len() {
            continue;
        }
        let span = at + 1 - value.len()..at + 1;
        if value.len() < MIN_LEN_INSIDE_WORDS && !stands_alone(text, &span) {
            continue;
        }
        ends.insert(span.end);
        match covered.last_mut() {
            Some(last) if span.start <= last.end => last.end = span.end,
            _ => covered.push(span),
        }
    }
    covered
}

#[cfg(test)]
thread_local! {
    /// The byte comparisons of this thread's searches.
    pub(crate) static STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Knuth-Morris-Pratt: finds overlapping matches without going back in the text.
struct Matcher<'a> {
    value: &'a [u8],
    /// For each prefix of `value`, the length of its longest proper suffix that is a prefix too.
    fallback: Vec<usize>,
}

impl<'a> Matcher<'a> {
    fn new(value: &'a [u8]) -> Self {
        let mut matcher = Self {
            value,
            fallback: vec![0],
        };
        for at in 1..value.len() {
            let next = matcher.advance(matcher.fallback[at - 1], value[at]);
            matcher.fallback.push(next);
        }
        matcher
    }

    fn advance(&self, mut matched: usize, byte: u8) -> usize {
        #[cfg(test)]
        STEPS.set(STEPS.get() + 1);
        while matched > 0 && self.value.get(matched) != Some(&byte) {
            #[cfg(test)]
            STEPS.set(STEPS.get() + 1);
            matched = self.fallback[matched - 1];
        }
        matched + usize::from(self.value.get(matched) == Some(&byte))
    }
}

fn stands_alone(text: &str, span: &Range<usize>) -> bool {
    let before = text[..span.start].chars().next_back();
    let after = text[span.end..].chars().next();
    [before, after]
        .into_iter()
        .flatten()
        .all(|c| !c.is_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_matches_keep_one_range_and_one_bit_per_offset() {
        let text = "a".repeat(1 << 20);
        let mut ends = Offsets::default();
        let covered = cover(&text, &"a".repeat(64), &mut ends);
        assert_eq!(covered.len(), 1);
        assert_eq!(covered[0], 0..text.len());
        assert!(covered.capacity() <= 8, "{}", covered.capacity());
        assert!(ends.words.len() <= text.len() / 64 + 1);
        assert!(!ends.contains(63) && ends.contains(64) && ends.contains(text.len()));
    }

    #[test]
    fn every_match_is_found_with_its_end() {
        for (text, value, ranges, match_ends) in [
            ("xabababaay", "ababab", vec![(1, 7)], vec![7]),
            ("xabcabcabcabcy", "abcabcabc", vec![(1, 13)], vec![10, 13]),
            ("aabaaabaaac", "aabaaac", vec![(4, 11)], vec![11]),
            ("secretsecret", "secret", vec![(0, 12)], vec![6, 12]),
            ("ab ab1 ab", "ab", vec![(0, 2), (7, 9)], vec![2, 9]),
        ] {
            let mut ends = Offsets::default();
            let covered: Vec<_> = cover(text, value, &mut ends)
                .into_iter()
                .map(|span| (span.start, span.end))
                .collect();
            assert_eq!(covered, ranges, "{text}");
            let found: Vec<_> = (0..=text.len()).filter(|at| ends.contains(*at)).collect();
            assert_eq!(found, match_ends, "{text}");
        }
    }
}
