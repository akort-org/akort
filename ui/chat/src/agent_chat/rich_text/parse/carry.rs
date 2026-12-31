//! What one text of a message leaves open for the text that goes on from it.

use super::*;

/// What is open at the end of a row's shown text, for the next row of the same reply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Carry {
    pub(crate) open: Open,
    pub(crate) joint: Joint,
}

/// Nothing is open: a text that stands by itself.
pub(crate) static NOTHING_OPEN: Carry = Carry {
    open: Open::None,
    joint: Joint::BlankLine,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Open {
    #[default]
    None,
    Prose(OpenProse),
    /// Closed by a line of at least `ticks` backticks and nothing else.
    Fence {
        ticks: usize,
        language: Option<String>,
        /// The row that shows the opening line.
        opener: SharedString,
    },
    Svg {
        opener: SharedString,
    },
    /// A diff without a fence.
    Diff,
    Table {
        columns: Vec<TableAlign>,
    },
}

/// What stands between a row and the next one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Joint {
    #[default]
    BlankLine,
    LineBreak,
    MidLine,
}

/// What a line is to the open block that takes lines as they stand.
pub(super) enum Take {
    Line,
    /// Its last line.
    LastLine,
    /// The line that closes it and is no part of it.
    Fence,
    /// It ended before.
    No,
}

/// Languages drawn as a picture instead of as code.
fn is_picture_language(language: &str) -> bool {
    let languages = ["mermaid", "html", "svg", "akd", "akdesign"];
    languages.iter().any(|l| l.eq_ignore_ascii_case(language))
}

impl Open {
    /// Its lines are shown as they stand, without marks.
    pub(crate) fn is_verbatim(&self) -> bool {
        !matches!(self, Self::None | Self::Prose(_))
    }

    /// The row that opened a block which is drawn as a whole or not at all.
    pub(crate) fn picture_opener(&self) -> Option<&SharedString> {
        match self {
            Self::Svg { opener } => Some(opener),
            Self::Fence {
                language, opener, ..
            } => {
                let is_picture = language.as_deref().is_some_and(is_picture_language);
                is_picture.then_some(opener)
            }
            _ => None,
        }
    }

    pub(super) fn language(&self) -> Option<&str> {
        match self {
            Self::Fence { language, .. } => language.as_deref(),
            Self::Svg { .. } => Some("svg"),
            _ => None,
        }
    }

    pub(super) fn take(&self, line: Line<'_>) -> Take {
        let is_part = match self {
            Self::None | Self::Prose(_) => false,
            Self::Fence { ticks, .. } => {
                let fence = Fence {
                    ticks: *ticks,
                    language: None,
                };
                if fence.is_closed_by(line) {
                    return Take::Fence;
                }
                true
            }
            Self::Svg { .. } if closes_svg(line.text) => return Take::LastLine,
            Self::Svg { .. } => true,
            Self::Diff => is_diff_body_line(line.text),
            Self::Table { .. } => line.text.contains('|') && line.fence().is_none(),
        };
        if is_part { Take::Line } else { Take::No }
    }
}

pub(super) fn closes_svg(line: &str) -> bool {
    line.to_ascii_lowercase().contains("</svg>")
}
