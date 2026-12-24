//! Semantic tokens, selectable dark themes, typography and the seven agent-state signals from `04-frontend-gpui.md`.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU8, Ordering};

use gpui::{App, Background, Fill, Hsla, Pixels, Rgba, px, rgb};

use crate::v1;

mod palette;

use palette::Slot;
pub use palette::{Palette, ThemeId};

static ACTIVE: AtomicU8 = AtomicU8::new(ThemeId::Oled as u8);

/// Marks a token that resolves through the active palette; literal sRGB never uses the high byte.
const THEMED: u32 = 1 << 31;

/// The theme every window currently paints with.
pub fn active() -> ThemeId {
    ThemeId::ALL[usize::from(ACTIVE.load(Ordering::Relaxed))]
}

/// Swaps the process-wide palette. Callers must refresh open windows.
pub fn set_active(theme: ThemeId) {
    ACTIVE.store(theme as u8, Ordering::Relaxed);
}

/// An opaque sRGB token; converts into every GPUI paint type so views write `.bg(theme::PANEL)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Token(pub u32);

impl Token {
    const fn themed(slot: Slot) -> Self {
        Self(THEMED | slot as u32)
    }

    /// The sRGB value under the active theme.
    pub fn hex(self) -> u32 {
        self.hex_in(active())
    }

    /// The sRGB value under `theme`, independent of the active one.
    pub fn hex_in(self, theme: ThemeId) -> u32 {
        if self.0 & THEMED == 0 {
            self.0
        } else {
            theme.palette().get(Slot::ALL[(self.0 & !THEMED) as usize])
        }
    }

    pub fn rgba(self) -> Rgba {
        rgb(self.hex())
    }

    pub fn hsla(self) -> Hsla {
        self.rgba().into()
    }

    pub fn alpha(self, alpha: f32) -> Hsla {
        let mut color = self.hsla();
        color.a = alpha;
        color
    }
}

impl From<Token> for Rgba {
    fn from(token: Token) -> Self {
        token.rgba()
    }
}

impl From<Token> for Hsla {
    fn from(token: Token) -> Self {
        token.hsla()
    }
}

impl From<Token> for Fill {
    fn from(token: Token) -> Self {
        Fill::from(token.hsla())
    }
}

impl From<Token> for Background {
    fn from(token: Token) -> Self {
        Background::from(token.hsla())
    }
}

// Seven exhaustive elevations, L0..L6.
pub const BG: Token = Token::themed(Slot::Bg);
pub const NAV: Token = Token::themed(Slot::Nav);
pub const PANEL: Token = Token::themed(Slot::Panel);
pub const COMPOSER: Token = PANEL;
pub const RAISED: Token = Token::themed(Slot::Raised);
pub const TRAY: Token = Token::themed(Slot::Tray);
pub const MENU: Token = Token::themed(Slot::Menu);
pub const PALETTE: Token = Token::themed(Slot::Palette);
pub const SURFACE_ACTIVE: Token = Token::themed(Slot::SurfaceActive);
pub const ELEVATIONS: [Token; 7] = [BG, NAV, PANEL, RAISED, TRAY, MENU, PALETTE];
pub const TILE: Token = Token::themed(Slot::Tile);
pub const DOTS: Token = Token::themed(Slot::Dots);

pub const HAIRLINE: Token = Token::themed(Slot::Hairline);
pub const LINE: Token = Token::themed(Slot::Line);
pub const CARD_EDGE: Token = Token::themed(Slot::CardEdge);
pub const HOVER_EDGE: Token = Token::themed(Slot::HoverEdge);
pub const TRACK: Token = Token::themed(Slot::Track);
pub const EDGE: Token = Token::themed(Slot::Edge);
pub const INPUT_EDGE: Token = Token::themed(Slot::InputEdge);
pub const EDGE_IDLE: Token = Token::themed(Slot::EdgeIdle);
pub const PATH: Token = Token::themed(Slot::Path);
pub const LIP: Token = Token::themed(Slot::Lip);
pub const HIGHLIGHT: Token = Token::themed(Slot::Highlight);
pub const BORDER_PRIMARY: Token = Token(0x4B7BF5);
pub const BORDER_AMBER: Token = Token(0x4D3A1B);
pub const BORDER_POSITIVE: Token = Token(0x1D5245);

pub const INK: Token = Token(0xF4F5F8);
pub const BODY: Token = Token(0xD5D9E4);
pub const MUTED: Token = Token(0x9FA7B8);
pub const TERTIARY: Token = Token(0x8D96AA);
pub const DISABLED: Token = Token(0x727B90);

pub const PRIMARY: Token = Token::themed(Slot::Primary);
pub const ON_PRIMARY: Token = Token(0xFFFFFF);
pub const ACCENT: Token = Token::themed(Slot::Accent);
pub const FOCUS: Token = Token::themed(Slot::Focus);
pub const TINT: Token = Token::themed(Slot::Tint);
pub const DANGER: Token = Token(0xFDA4AF);
pub const BRAND: Token = Token(0xE5A93B);
pub const RECONNECT: Token = Token(0xF0A85B);
pub const WARN: Token = STATUS_WARN;

pub const STATUS_POSITIVE: Token = Token(0x11342C);
pub const STATUS_BLUE: Token = Token(0x162B4D);
pub const STATUS_WARN: Token = Token(0x2E2311);
pub const STATUS_PURPLE: Token = Token(0x271F3F);
pub const STATUS_RED: Token = Token(0x3A1B24);

/// The only corner radii views may use.
pub mod radius {
    pub const CARD: f32 = 14.0;
    pub const INPUT: f32 = 10.0;
    pub const BTN: f32 = 8.0;
    pub const CHIP: f32 = 6.0;
    pub const PILL: f32 = 999.0;
}

/// Palette scrim: 64% canvas colour over the work area.
pub const SCRIM_ALPHA: f32 = 0.64;
pub const POPOVER_SCRIM_ALPHA: f32 = 0.45;
pub const HAIRLINE_ALPHA: f32 = 0.06;

pub const RUNNING_DOT: Token = AgentState::Running.color();
pub const WAITING_DOT: Token = AgentState::Waiting.color();
pub const NEEDS_YOU_DOT: Token = AgentState::NeedsYou.color();

/// Translucent hairline (`rgba(255, 255, 255, 0.06)`).
pub fn hairline_rgba() -> Hsla {
    ON_PRIMARY.alpha(HAIRLINE_ALPHA)
}

pub const FONT_SANS: &str = "Inter";
pub const FONT_MONO: &str = "JetBrains Mono";

static INTER: &[u8] = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");
static JETBRAINS_MONO: &[u8] = include_bytes!("../../../assets/fonts/JetBrainsMono-Regular.ttf");
// GPUI's Linux text system only registers a variable face at its default weight, so the
// weights the UI uses ship as static instances of the same files.
static INTER_MEDIUM: &[u8] = include_bytes!("../../../assets/fonts/Inter-Medium.ttf");
static INTER_SEMIBOLD: &[u8] = include_bytes!("../../../assets/fonts/Inter-SemiBold.ttf");
static JETBRAINS_MONO_MEDIUM: &[u8] =
    include_bytes!("../../../assets/fonts/JetBrainsMono-Medium.ttf");
static JETBRAINS_MONO_SEMIBOLD: &[u8] =
    include_bytes!("../../../assets/fonts/JetBrainsMono-SemiBold.ttf");

/// Registers the bundled variable faces before first measure; capture fails if this errors.
pub fn load_bundled_fonts(cx: &App) -> gpui::Result<()> {
    cx.text_system().add_fonts(vec![
        Cow::Borrowed(INTER),
        Cow::Borrowed(INTER_MEDIUM),
        Cow::Borrowed(INTER_SEMIBOLD),
        Cow::Borrowed(JETBRAINS_MONO),
        Cow::Borrowed(JETBRAINS_MONO_MEDIUM),
        Cow::Borrowed(JETBRAINS_MONO_SEMIBOLD),
    ])
}

/// Type sizes in logical pixels at 1×, before the wide-display bump.
pub mod size {
    pub const CHROME: f32 = 12.5;
    pub const CHROME_SMALL: f32 = 12.0;
    pub const NODE_TITLE: f32 = 13.0;
    pub const CONVERSATION: f32 = 13.5;
    pub const CONVERSATION_LINE: f32 = 20.0;
    pub const TRAY_LABEL: f32 = 11.5;
    pub const MONO_COUNTER: f32 = 11.0;
    pub const MONO_COUNTER_LINE: f32 = 16.0;
    pub const MONO_LOG: f32 = 12.0;
    pub const MONO_LOG_LINE: f32 = 18.0;
    pub const SECTION: f32 = 11.0;
    pub const HEADING: f32 = 15.0;
}

/// Wide displays (>= 2400 logical px) add 1px to every type size; geometry is unchanged.
pub const WIDE_TYPE_BUMP: f32 = 1.0;

/// Applies the layout's type bump to a base size.
pub fn type_px(base: f32, bump: f32) -> Pixels {
    px(base + bump)
}

/// The seven exhaustive agent states, in wire order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AgentState {
    Running,
    Waiting,
    NeedsYou,
    Queued,
    Done,
    Failed,
    Stopped,
}

impl AgentState {
    pub const ALL: [AgentState; 7] = [
        AgentState::Running,
        AgentState::Waiting,
        AgentState::NeedsYou,
        AgentState::Queued,
        AgentState::Done,
        AgentState::Failed,
        AgentState::Stopped,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub fn from_wire(state: Option<i32>) -> Option<Self> {
        let state = v1::AgentState::try_from(state?).ok()?;
        Some(match state {
            v1::AgentState::Running => Self::Running,
            v1::AgentState::Waiting => Self::Waiting,
            v1::AgentState::NeedsYou => Self::NeedsYou,
            v1::AgentState::Queued => Self::Queued,
            v1::AgentState::Done => Self::Done,
            v1::AgentState::Failed => Self::Failed,
            v1::AgentState::Stopped => Self::Stopped,
        })
    }

    pub const fn color(self) -> Token {
        match self {
            Self::Running => Token(0x6EE7B7),
            Self::Waiting => Token(0x93C5FD),
            Self::NeedsYou => Token(0xFCD34D),
            Self::Queued => Token(0xC3ACFF),
            Self::Done => Token(0x94A3B8),
            Self::Failed => Token(0xFDA4AF),
            Self::Stopped => Token(0xBCC3CC),
        }
    }

    /// Tinted pill fill paired with [`Self::color`].
    pub const fn fill(self) -> Token {
        match self {
            Self::Running => STATUS_POSITIVE,
            Self::Waiting => STATUS_BLUE,
            Self::NeedsYou => STATUS_WARN,
            Self::Queued => STATUS_PURPLE,
            Self::Done | Self::Stopped => RAISED,
            Self::Failed => STATUS_RED,
        }
    }

    /// Lucide glyph name from the visual contract.
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Running => "loader",
            Self::Waiting => "git-fork",
            Self::NeedsYou => "diamond-plus",
            Self::Queued => "pause",
            Self::Done => "circle-check",
            Self::Failed => "circle-x",
            Self::Stopped => "square",
        }
    }

    /// Lucide SVG icon name matching `assets/icons/<name>.svg`.
    pub const fn icon_name(self) -> &'static str {
        self.glyph()
    }

    /// Static text glyph used until vector icons land in `assets/icons/`.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Running => "◉",
            Self::Waiting => "⇄",
            Self::NeedsYou => "◆",
            Self::Queued => "‖",
            Self::Done => "✓",
            Self::Failed => "×",
            Self::Stopped => "■",
        }
    }

    /// Accessible state name.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Waiting => "Waiting",
            Self::NeedsYou => "Needs you",
            Self::Queued => "Queued",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
        }
    }

    /// Only Running, Waiting and Queued can carry the Reconnecting overlay.
    pub const fn accepts_reconnecting(self) -> bool {
        matches!(self, Self::Running | Self::Waiting | Self::Queued)
    }
}

/// The Reconnecting overlay badge: decorates a state, never an eighth bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectingStyle {
    pub fill: Token,
    pub text: Token,
    pub glyph: &'static str,
    pub symbol: &'static str,
    pub label: &'static str,
}

pub const RECONNECTING: ReconnectingStyle = ReconnectingStyle {
    fill: STATUS_WARN,
    text: RECONNECT,
    glyph: "rotate-cw",
    symbol: "↻",
    label: "Reconnecting",
};

/// Returns the overlay style when `state` may carry it and the wire overlay is present.
pub fn reconnecting_overlay(
    state: AgentState,
    overlay: Option<&v1::ReconnectingOverlay>,
) -> Option<ReconnectingStyle> {
    (state.accepts_reconnecting() && overlay.is_some()).then_some(RECONNECTING)
}

/// Lucide SVG icon name for a role key; roles never borrow state colors.
pub fn role_icon_name(role_key: &str) -> &'static str {
    match role_key {
        "coordinator" | "root" => "orbit",
        "lead" | "tech_lead" | "mission_lead" => "flag",
        "implementer" | "coder" | "engineer" | "dev" | "build" | "builder" => "code-xml",
        "tester" | "qa" | "verifier" | "verify" | "test" => "flask-conical",
        "reviewer" | "auditor" | "critic" | "review" => "scan-eye",
        "watcher" | "monitor" | "observer" => "radar",
        "speccer" | "planner" | "architect" => "drafting-compass",
        "researcher" | "explorer" | "research" => "telescope",
        _ => "workflow",
    }
}

/// Neutral role glyphs; roles never borrow state colors.
pub fn role_symbol(role_key: &str) -> &'static str {
    match role_key {
        "coordinator" | "root" => "◆",
        "lead" => "▲",
        "build" | "builder" | "implementer" => "■",
        "review" | "reviewer" => "◎",
        "verify" | "tester" | "test" => "✓",
        "watcher" => "●",
        "probe" => "▸",
        "research" => "◇",
        "architect" => "◈",
        "release" => "↑",
        "docs" => "≡",
        "security" => "❖",
        _ => "●",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seven_states_in_wire_order() {
        for (index, state) in AgentState::ALL.iter().enumerate() {
            assert_eq!(state.index(), index);
            assert_eq!(AgentState::from_wire(Some(index as i32)), Some(*state));
        }
        assert_eq!(AgentState::from_wire(Some(7)), None);
    }

    #[test]
    fn reconnecting_only_overlays_live_states() {
        let overlay = v1::ReconnectingOverlay::default();
        assert!(reconnecting_overlay(AgentState::Running, Some(&overlay)).is_some());
        assert!(reconnecting_overlay(AgentState::Done, Some(&overlay)).is_none());
        assert!(reconnecting_overlay(AgentState::Waiting, None).is_none());
    }

    #[test]
    fn elevations_are_strictly_brighter() {
        for theme in ThemeId::ALL {
            let luma = |t: Token| {
                let [_, r, g, b] = t.hex_in(theme).to_be_bytes();
                u32::from(r) + u32::from(g) + u32::from(b)
            };
            assert!(
                ELEVATIONS.windows(2).all(|w| luma(w[0]) < luma(w[1])),
                "{theme:?}"
            );
        }
    }

    fn contrast(a: Token, b: Token, theme: ThemeId) -> f32 {
        let luminance = |t: Token| {
            let [_, r, g, b] = t.hex_in(theme).to_be_bytes();
            let linear = |c: u8| {
                let c = f32::from(c) / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_theme_keeps_text_and_controls_legible() {
        for theme in ThemeId::ALL {
            for surface in ELEVATIONS {
                for text in [INK, BODY, MUTED] {
                    assert!(contrast(text, surface, theme) >= 4.5, "{theme:?} text");
                }
                assert!(contrast(FOCUS, surface, theme) >= 3.0, "{theme:?} focus");
            }
            for surface in [BG, NAV, PANEL, RAISED] {
                assert!(
                    contrast(TERTIARY, surface, theme) >= 4.5,
                    "{theme:?} tertiary"
                );
                assert!(contrast(EDGE_IDLE, surface, theme) >= 3.0, "{theme:?} edge");
            }
            assert!(
                contrast(ON_PRIMARY, PRIMARY, theme) >= 4.5,
                "{theme:?} primary"
            );
        }
    }

    #[test]
    fn theme_keys_round_trip() {
        for theme in ThemeId::ALL {
            assert_eq!(ThemeId::from_key(theme.key()), Some(theme));
        }
        assert_eq!(ThemeId::from_key("unknown"), None);
    }

    #[test]
    fn text_tokens_meet_wcag_aa_on_every_resting_surface() {
        for theme in ThemeId::ALL {
            let text = [
                ("ink", INK),
                ("body", BODY),
                ("muted", MUTED),
                ("tertiary", TERTIARY),
                ("accent", ACCENT),
                ("danger", DANGER),
                ("reconnect", RECONNECT),
                ("brand", BRAND),
            ];
            let states = AgentState::ALL.map(|s| (s.label(), s.color()));
            for (surface_name, surface) in [
                ("bg", BG),
                ("nav", NAV),
                ("panel", PANEL),
                ("raised", RAISED),
            ] {
                for (name, token) in text.into_iter().chain(states) {
                    let ratio = contrast(token, surface, theme);
                    assert!(
                        ratio >= 4.5,
                        "{theme:?}: {name} on {surface_name}: {ratio:.2}"
                    );
                }
                let ratio = contrast(DISABLED, surface, theme);
                assert!(ratio >= 3.0, "disabled on {surface_name}: {ratio:.2}");
            }
            assert!(contrast(ON_PRIMARY, PRIMARY, theme) >= 4.5);
        }
    }

    #[test]
    fn status_text_meets_wcag_aa_on_its_tinted_fill() {
        for state in AgentState::ALL {
            let ratio = contrast(state.color(), state.fill(), ThemeId::Oled);
            assert!(ratio >= 4.5, "{}: {ratio:.2}", state.label());
        }
        assert!(contrast(RECONNECTING.text, RECONNECTING.fill, ThemeId::Oled) >= 4.5);
    }

    #[test]
    fn all_state_and_role_icons_exist_in_assets() {
        use gpui::AssetSource;

        let assets = crate::assets::AkortAssets;
        for state in AgentState::ALL {
            let path = crate::components::icon_path(state.icon_name());
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing state icon: {path}"
            );
        }

        let reconnecting_path = crate::components::icon_path(RECONNECTING.glyph);
        assert!(
            assets.load(&reconnecting_path).unwrap().is_some(),
            "missing reconnecting icon: {reconnecting_path}"
        );

        let role_keys = [
            "coordinator",
            "root",
            "lead",
            "tech_lead",
            "mission_lead",
            "implementer",
            "coder",
            "engineer",
            "dev",
            "build",
            "builder",
            "tester",
            "qa",
            "verifier",
            "verify",
            "test",
            "reviewer",
            "auditor",
            "critic",
            "review",
            "watcher",
            "monitor",
            "observer",
            "speccer",
            "planner",
            "architect",
            "researcher",
            "explorer",
            "research",
            "unknown-role",
        ];
        for role_key in role_keys {
            let path = crate::components::icon_path(role_icon_name(role_key));
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing role icon for {role_key}: {path}"
            );
        }
    }
}
