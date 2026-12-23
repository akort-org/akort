//! The selectable palettes. Only surfaces, edges and accents vary: ink, brand brass and agent-state
//! colors stay fixed so their meaning survives a theme change.

/// A user-selectable theme. `Oled` is the default and the visual-contract reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ThemeId {
    #[default]
    Oled,
    Graphite,
    Midnight,
    Ember,
}

impl ThemeId {
    pub const ALL: [ThemeId; 4] = [Self::Oled, Self::Graphite, Self::Midnight, Self::Ember];

    /// Stable identifier used for persistence and element ids.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Oled => "oled",
            Self::Graphite => "graphite",
            Self::Midnight => "midnight",
            Self::Ember => "ember",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|theme| theme.key() == key)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Oled => "OLED",
            Self::Graphite => "Graphite",
            Self::Midnight => "Midnight",
            Self::Ember => "Ember",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Oled => "Softened black",
            Self::Graphite => "Soft neutral gray",
            Self::Midnight => "Deep navy",
            Self::Ember => "Warm charcoal",
        }
    }

    pub const fn palette(self) -> &'static Palette {
        match self {
            Self::Oled => &OLED,
            Self::Graphite => &GRAPHITE,
            Self::Midnight => &MIDNIGHT,
            Self::Ember => &EMBER,
        }
    }
}

macro_rules! palette {
    ($($field:ident => $slot:ident),+ $(,)?) => {
        /// The themeable sRGB values of one theme.
        #[derive(Debug)]
        pub struct Palette {
            $(pub $field: u32,)+
        }

        #[derive(Clone, Copy)]
        pub(super) enum Slot {
            $($slot,)+
        }

        impl Slot {
            pub(super) const ALL: &'static [Slot] = &[$(Self::$slot,)+];
        }

        impl Palette {
            pub(super) const fn get(&self, slot: Slot) -> u32 {
                match slot {
                    $(Slot::$slot => self.$field,)+
                }
            }
        }
    };
}

palette! {
    bg => Bg,
    nav => Nav,
    panel => Panel,
    raised => Raised,
    tray => Tray,
    menu => Menu,
    palette => Palette,
    surface_active => SurfaceActive,
    tile => Tile,
    dots => Dots,
    hairline => Hairline,
    line => Line,
    card_edge => CardEdge,
    hover_edge => HoverEdge,
    track => Track,
    edge => Edge,
    input_edge => InputEdge,
    edge_idle => EdgeIdle,
    path => Path,
    lip => Lip,
    highlight => Highlight,
    primary => Primary,
    accent => Accent,
    focus => Focus,
    tint => Tint,
}

static OLED: Palette = Palette {
    bg: 0x09090B,
    nav: 0x0D0E12,
    panel: 0x13151B,
    raised: 0x181B23,
    tray: 0x1B1F29,
    menu: 0x1E222D,
    palette: 0x222735,
    surface_active: 0x252B3B,
    tile: 0x181B23,
    dots: 0x12141B,
    hairline: 0x1B1E28,
    line: 0x232836,
    card_edge: 0x282E3D,
    hover_edge: 0x32394B,
    track: 0x232836,
    edge: 0x3D465B,
    input_edge: 0x5F6980,
    edge_idle: 0x6E7890,
    path: 0x76809A,
    lip: 0x32394B,
    highlight: 0x2C3345,
    primary: 0x3064E8,
    accent: 0xA78BFA,
    focus: 0xA689F1,
    tint: 0x17233D,
};

static GRAPHITE: Palette = Palette {
    bg: 0x101012,
    nav: 0x151518,
    panel: 0x1A1A1D,
    raised: 0x1F1F23,
    tray: 0x232428,
    menu: 0x27282C,
    palette: 0x2B2C31,
    surface_active: 0x303138,
    tile: 0x1D1D20,
    dots: 0x1C1C1F,
    hairline: 0x222224,
    line: 0x2E2E32,
    card_edge: 0x323236,
    hover_edge: 0x46464B,
    track: 0x323236,
    edge: 0x4E4F59,
    input_edge: 0x707180,
    edge_idle: 0x7E808C,
    path: 0x848595,
    lip: 0x3F4046,
    highlight: 0x393A41,
    primary: 0x3064E8,
    accent: 0xAD8DFD,
    focus: 0xA689F1,
    tint: 0x27344F,
};

static MIDNIGHT: Palette = Palette {
    bg: 0x070B14,
    nav: 0x0C111D,
    panel: 0x111827,
    raised: 0x172033,
    tray: 0x1A2438,
    menu: 0x1D283E,
    palette: 0x212D45,
    surface_active: 0x26334E,
    tile: 0x141C2E,
    dots: 0x121A2B,
    hairline: 0x172033,
    line: 0x243049,
    card_edge: 0x29354F,
    hover_edge: 0x3B4A6B,
    track: 0x29354F,
    edge: 0x435478,
    input_edge: 0x61739B,
    edge_idle: 0x7083AB,
    path: 0x7789B0,
    lip: 0x344260,
    highlight: 0x2F3D5C,
    primary: 0x2563EB,
    accent: 0x8FB4FF,
    focus: 0x7AA7FF,
    tint: 0x1C315A,
};

static EMBER: Palette = Palette {
    bg: 0x0F0C0A,
    nav: 0x151110,
    panel: 0x1B1614,
    raised: 0x221C19,
    tray: 0x261F1C,
    menu: 0x2A231F,
    palette: 0x2F2723,
    surface_active: 0x352C27,
    tile: 0x1E1916,
    dots: 0x1C1714,
    hairline: 0x241E1B,
    line: 0x322A25,
    card_edge: 0x372E29,
    hover_edge: 0x4C4039,
    track: 0x372E29,
    edge: 0x55473F,
    input_edge: 0x7A6A61,
    edge_idle: 0x89776C,
    path: 0x8F7D72,
    lip: 0x443933,
    highlight: 0x3F3530,
    primary: 0xB4501E,
    accent: 0xF2A27C,
    focus: 0xE8916A,
    tint: 0x3D2A20,
};
