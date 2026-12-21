//! 18-color OLED project palette aligned with `akort_proto::PROJECT_COLORS`.

use gpui::Hsla;

use crate::theme::Token;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProjectColor {
    #[default]
    Gray,
    Red,
    Orange,
    Amber,
    Yellow,
    Lime,
    Green,
    Emerald,
    Teal,
    Cyan,
    Sky,
    Blue,
    Indigo,
    Violet,
    Purple,
    Fuchsia,
    Pink,
    Rose,
}

impl ProjectColor {
    pub const ALL: [ProjectColor; 18] = [
        ProjectColor::Gray,
        ProjectColor::Red,
        ProjectColor::Orange,
        ProjectColor::Amber,
        ProjectColor::Yellow,
        ProjectColor::Lime,
        ProjectColor::Green,
        ProjectColor::Emerald,
        ProjectColor::Teal,
        ProjectColor::Cyan,
        ProjectColor::Sky,
        ProjectColor::Blue,
        ProjectColor::Indigo,
        ProjectColor::Violet,
        ProjectColor::Purple,
        ProjectColor::Fuchsia,
        ProjectColor::Pink,
        ProjectColor::Rose,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Gray => "gray",
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Amber => "amber",
            Self::Yellow => "yellow",
            Self::Lime => "lime",
            Self::Green => "green",
            Self::Emerald => "emerald",
            Self::Teal => "teal",
            Self::Cyan => "cyan",
            Self::Sky => "sky",
            Self::Blue => "blue",
            Self::Indigo => "indigo",
            Self::Violet => "violet",
            Self::Purple => "purple",
            Self::Fuchsia => "fuchsia",
            Self::Pink => "pink",
            Self::Rose => "rose",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "gray" => Some(Self::Gray),
            "red" => Some(Self::Red),
            "orange" => Some(Self::Orange),
            "amber" => Some(Self::Amber),
            "yellow" => Some(Self::Yellow),
            "lime" => Some(Self::Lime),
            "green" => Some(Self::Green),
            "emerald" => Some(Self::Emerald),
            "teal" => Some(Self::Teal),
            "cyan" => Some(Self::Cyan),
            "sky" => Some(Self::Sky),
            "blue" => Some(Self::Blue),
            "indigo" => Some(Self::Indigo),
            "violet" => Some(Self::Violet),
            "purple" => Some(Self::Purple),
            "fuchsia" => Some(Self::Fuchsia),
            "pink" => Some(Self::Pink),
            "rose" => Some(Self::Rose),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Gray => "Gray",
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Amber => "Amber",
            Self::Yellow => "Yellow",
            Self::Lime => "Lime",
            Self::Green => "Green",
            Self::Emerald => "Emerald",
            Self::Teal => "Teal",
            Self::Cyan => "Cyan",
            Self::Sky => "Sky",
            Self::Blue => "Blue",
            Self::Indigo => "Indigo",
            Self::Violet => "Violet",
            Self::Purple => "Purple",
            Self::Fuchsia => "Fuchsia",
            Self::Pink => "Pink",
            Self::Rose => "Rose",
        }
    }

    pub const fn swatch(self) -> Token {
        match self {
            Self::Gray => Token(0xA1A1AA),
            Self::Red => Token(0xF87171),
            Self::Orange => Token(0xFB923C),
            Self::Amber => Token(0xFBBF24),
            Self::Yellow => Token(0xFACC15),
            Self::Lime => Token(0xA3E635),
            Self::Green => Token(0x4ADE80),
            Self::Emerald => Token(0x34D399),
            Self::Teal => Token(0x2DD4BF),
            Self::Cyan => Token(0x22D3EE),
            Self::Sky => Token(0x38BDF8),
            Self::Blue => Token(0x60A5FA),
            Self::Indigo => Token(0x818CF8),
            Self::Violet => Token(0xA78BFA),
            Self::Purple => Token(0xC084FC),
            Self::Fuchsia => Token(0xE879F9),
            Self::Pink => Token(0xF472B6),
            Self::Rose => Token(0xFB7185),
        }
    }

    pub fn tile_bg(self) -> Hsla {
        self.swatch().alpha(0.16)
    }

    pub fn tile_border(self) -> Hsla {
        self.swatch().alpha(0.32)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    const EXPECTED_KEYS: [&str; 18] = [
        "gray", "red", "orange", "amber", "yellow", "lime", "green", "emerald", "teal", "cyan",
        "sky", "blue", "indigo", "violet", "purple", "fuchsia", "pink", "rose",
    ];

    #[test]
    fn palette_matches_proto_order_and_round_trips() {
        let keys: Vec<&str> = ProjectColor::ALL.iter().map(|c| c.key()).collect();
        assert_eq!(keys.as_slice(), &EXPECTED_KEYS);

        let mut swatches = HashSet::with_capacity(ProjectColor::ALL.len());
        for color in ProjectColor::ALL {
            assert_eq!(ProjectColor::from_key(color.key()), Some(color));
            assert!(!color.label().is_empty());
            assert!(swatches.insert(color.swatch().hex()));
            assert!((color.tile_bg().a - 0.16).abs() < 1e-5);
            assert!((color.tile_border().a - 0.32).abs() < 1e-5);
        }

        assert_eq!(ProjectColor::from_key(""), None);
        assert_eq!(ProjectColor::from_key("GRAY"), None);
        assert_eq!(ProjectColor::from_key("magenta"), None);
    }
}
