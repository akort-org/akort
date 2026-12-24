pub const MAX_SECTION_BYTES: usize = 3_800;

pub const MAX_DELTA_PREAMBLE_TOKENS: usize = 512;

/// ASCII letters and whitespace tokenize at ~4 bytes/token in practice; counting 2 keeps the estimate above any real tokenizer.
pub(crate) const PROSE_BYTES_PER_TOKEN: usize = 2;

/// Additive, pessimistic token meter: digits, punctuation and every byte of non-ASCII text cost one token each.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TokenMeter {
    fixed: usize,
    prose_bytes: usize,
}

impl TokenMeter {
    pub(crate) fn push(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_ascii_alphabetic() || ch.is_ascii_whitespace() {
                self.prose_bytes += 1;
            } else {
                self.fixed += ch.len_utf8();
            }
        }
    }

    pub(crate) fn with(mut self, text: &str) -> Self {
        self.push(text);
        self
    }

    pub(crate) const fn tokens(&self) -> usize {
        self.fixed + self.prose_bytes.div_ceil(PROSE_BYTES_PER_TOKEN)
    }
}

pub fn estimate_tokens(text: &str) -> usize {
    TokenMeter::default().with(text).tokens()
}
