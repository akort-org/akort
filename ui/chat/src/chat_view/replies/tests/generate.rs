//! Random replies with every construct a cut can fall into.

use crate::chat_view::replies::cut::MAX_MOVED;
use crate::chat_view::test_rows::Random;

/// The longest inline mark a cut promises to keep whole.
const MAX_MARK: usize = 1_000;

pub(super) struct Generator {
    random: Random,
    /// Lines and marks longer than the limits a cut keeps whole.
    is_hostile: bool,
}

impl Generator {
    pub(super) fn new(seed: usize, is_hostile: bool) -> Self {
        let mut random = Random::new(seed as u64 + 1);
        random.below(2);
        Self { random, is_hostile }
    }

    pub(super) fn below(&mut self, end: usize) -> usize {
        self.random.below(end)
    }

    fn between(&mut self, from: usize, to: usize) -> usize {
        from + self.below(to.saturating_sub(from) + 1)
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }

    fn word(&mut self) -> String {
        let letters = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'é', '界'];
        let len = self.between(1, 7);
        (0..len).map(|_| self.pick(&letters)).collect()
    }

    fn marked(&mut self) -> String {
        let mut inner = self.word();
        let max = if self.random.one_in(4) {
            MAX_MARK - 60
        } else {
            60
        };
        let len = self.between(1, max);
        while inner.len() < len {
            inner = format!("{inner} {}", self.word());
        }
        match self.below(5) {
            0 => format!("**{inner}**"),
            1 => format!("`{inner}`"),
            2 => format!("*{inner}*"),
            3 => format!("~~{inner}~~"),
            _ => format!("[{inner}](https://a.b/{})", self.below(100)),
        }
    }

    fn words(&mut self, len: usize) -> String {
        let mut out = String::new();
        while out.len() < len {
            if !out.is_empty() {
                out.push(' ');
            }
            let next = match self.below(30) {
                0..=6 if len - out.len() > MAX_MARK => self.marked(),
                7 => "2 * 3".to_owned(),
                8 => "a|b".to_owned(),
                _ => self.word(),
            };
            out.push_str(&next);
        }
        out
    }

    /// One line of prose; half of them are long.
    fn text(&mut self) -> String {
        let max = if self.random.one_in(2) {
            3 * MAX_MOVED
        } else {
            300
        };
        let len = self.between(3, max);
        self.words(len)
    }

    fn cells(&mut self, len: usize) -> String {
        let letters = self.word().repeat(len / 7 + 1);
        format!(
            "{} | {}",
            self.word(),
            &letters[..letters.floor_char_boundary(len.max(3))]
        )
    }

    fn lines(&mut self, max: usize, line: impl Fn(&mut Self) -> String) -> String {
        let count = self.between(1, max);
        let lines: Vec<String> = (0..count).map(|_| line(self)).collect();
        lines.join("\n")
    }

    /// A block, and whether only an empty line ends it.
    fn block(&mut self) -> (String, bool) {
        let limit = if self.is_hostile { 4 * MAX_MOVED } else { 600 };
        match self.below(10) {
            0..=2 => (self.lines(4, Self::text), false),
            3 | 4 => {
                let item = |g: &mut Self| {
                    let indent = "  ".repeat(g.below(3));
                    format!("{indent}{} {}", g.pick(&["-", "1."]), g.text())
                };
                (self.lines(6, item), false)
            }
            5 => (self.lines(4, |g| format!("> {}", g.text())), false),
            6 => {
                let len = self.between(3, if self.is_hostile { 3 * MAX_MOVED } else { 200 });
                let title = self.words(len);
                (format!("{} {title}", "#".repeat(self.between(1, 3))), false)
            }
            7 => {
                let line = |g: &mut Self| match g.below(7) {
                    0 => String::new(),
                    1 => "a | b".to_owned(),
                    2 => "- x".to_owned(),
                    3 => "--- a".to_owned(),
                    4 => "# no".to_owned(),
                    5 => "```rust".to_owned(),
                    _ => format!("    {}", g.word().repeat(g.between(1, limit / 21))),
                };
                let ticks = "`".repeat(self.between(3, 4));
                let language = self.pick(&["rust", "", "diff"]);
                let code = self.lines(40, line);
                (format!("{ticks}{language}\n{code}\n{ticks}"), false)
            }
            8 => {
                let line = |g: &mut Self| {
                    let len = g.between(1, limit);
                    format!("{}{}", g.pick(&["+", "-", " "]), g.cells(len))
                };
                let lines = self.lines(40, line);
                let head = "diff --git a b\n--- a\n+++ b\n@@ -1 +1 @@";
                (format!("{head}\n{lines}"), true)
            }
            _ => {
                let len = self.between(
                    1,
                    if self.is_hostile {
                        limit
                    } else {
                        MAX_MOVED - 60
                    },
                );
                let head = self.cells(len);
                let rows = self.lines(20, |g| {
                    let len = g.between(1, limit);
                    g.cells(len)
                });
                (format!("{head}\n--- | :---:\n{rows}"), true)
            }
        }
    }

    pub(super) fn reply(&mut self, blocks: usize) -> String {
        let mut out = String::new();
        for _ in 0..blocks {
            let (block, needs_empty_line) = self.block();
            out.push_str(&block);
            let ends = ["\n\n", "\n\n", "\n", "\n  \n"];
            out.push_str(if needs_empty_line {
                "\n\n"
            } else {
                self.pick(&ends)
            });
        }
        out
    }

    /// The same text with `\n`, `\r\n`, `\r` or the first two mixed.
    pub(super) fn with_line_ends(&mut self, text: &str) -> String {
        let style = self.below(5);
        let mut out = String::with_capacity(text.len());
        for (ix, line) in text.split('\n').enumerate() {
            if ix > 0 {
                out.push_str(match style {
                    0 | 1 => "\n",
                    2 => "\r\n",
                    3 => "\r",
                    _ if self.random.one_in(2) => "\n",
                    _ => "\r\n",
                });
            }
            out.push_str(line);
        }
        out
    }
}

/// `len` bytes of prose that end in an empty line, to shift what follows.
pub(super) fn filler(len: usize) -> String {
    let Some(words) = len.checked_sub(2) else {
        return "\n".repeat(len);
    };
    let mut out: String = "pad pad pad pad\n".chars().cycle().take(words).collect();
    out.push_str("\n\n");
    out
}
