//! OLED colour, icon and badge helpers shared by the T3 Plan DAG, Tree, Findings and Inspector.
//!
//! Every colour is built from `theme.rs` tokens or a hex that is legible on `#121214`.
//! Every icon name lives in [`icons`] so a single test proves they all ship in `assets/icons/`.

use gpui::{AnyElement, Div, ElementId, FontWeight, Hsla, ParentElement, Styled, div, px};

use super::graph::{PlanEdgeKind, PlanNodeKind, PlanNodeStatus};
use crate::components;
use crate::theme::{self, Token};

/// Every bundled Lucide glyph the Plan views reference.
pub mod icons {
    #[cfg(test)]
    pub const SCAN: &str = "scan";
    #[cfg(test)]
    pub const MINUS: &str = "minus";
    #[cfg(test)]
    pub const PLUS: &str = "plus";
    #[cfg(test)]
    pub const FOCUS: &str = "focus";
    #[cfg(test)]
    pub const LIST_FILTER: &str = "list-filter";
    pub const NETWORK: &str = "network";
    pub const WORKFLOW: &str = "workflow";
    pub const GIT_FORK: &str = "git-fork";
    pub const LIST_CHECKS: &str = "list-checks";
    pub const CHEVRON_DOWN: &str = "chevron-down";
    pub const CHEVRON_RIGHT: &str = "chevron-right";
    pub const CIRCLE_CHECK: &str = "circle-check";
    pub const CIRCLE_X: &str = "circle-x";
    pub const LOADER: &str = "loader";
    pub const PAUSE: &str = "pause";
    pub const DIAMOND_PLUS: &str = "diamond-plus";
    #[cfg(test)]
    pub const SQUARE: &str = "square";
    #[cfg(test)]
    pub const SHIELD_CHECK: &str = "shield-check";
    pub const FLAG: &str = "flag";
    pub const CODE_XML: &str = "code-xml";
    pub const SCAN_EYE: &str = "scan-eye";
    pub const LAYERS: &str = "layers";
    #[cfg(test)]
    pub const BLOCKS: &str = "blocks";
    pub const EXTERNAL_LINK: &str = "external-link";
    pub const X: &str = "x";
    #[cfg(test)]
    pub const INFO: &str = "info";
    pub const PLAY: &str = "play";
    pub const ZAP: &str = "zap";

    /// Every name above; the asset test loads each one.
    #[cfg(test)]
    pub const ALL: &[&str] = &[
        SCAN,
        MINUS,
        PLUS,
        FOCUS,
        LIST_FILTER,
        NETWORK,
        WORKFLOW,
        GIT_FORK,
        LIST_CHECKS,
        CHEVRON_DOWN,
        CHEVRON_RIGHT,
        CIRCLE_CHECK,
        CIRCLE_X,
        LOADER,
        PAUSE,
        DIAMOND_PLUS,
        SQUARE,
        SHIELD_CHECK,
        FLAG,
        CODE_XML,
        SCAN_EYE,
        LAYERS,
        BLOCKS,
        EXTERNAL_LINK,
        X,
        INFO,
        PLAY,
        ZAP,
    ];
}

/// Muted teal: crisp on `#121214` and clearly distinct from the mint `Running` green.
pub const DONE_COLOR: Token = Token(0x4B9E82);
/// Dark tinted pill fill for `Done`.
pub const DONE_FILL: Token = Token(0x12261F);
pub const TRANSITIVE_COLOR: Token = Token(0x8F7BD6);

pub const fn status_color(status: PlanNodeStatus) -> Token {
    match status {
        PlanNodeStatus::Running => Token(0x72E0B0),
        PlanNodeStatus::Ready => Token(0x93BBFF),
        PlanNodeStatus::Pending => Token(0xA1A1AA),
        PlanNodeStatus::Blocked => Token(0xFFCA6A),
        PlanNodeStatus::Failed => Token(0xFF9292),
        PlanNodeStatus::Done => DONE_COLOR,
    }
}

pub const fn card_bg(status: PlanNodeStatus) -> Token {
    match status {
        PlanNodeStatus::Running => Token(0x091A15),
        PlanNodeStatus::Ready => Token(0x0B1324),
        PlanNodeStatus::Pending => Token(0x121216),
        PlanNodeStatus::Blocked => Token(0x1C150A),
        PlanNodeStatus::Failed => Token(0x1E0E12),
        PlanNodeStatus::Done => Token(0x0C1714),
    }
}

pub fn card_border(status: PlanNodeStatus, selected: bool) -> Hsla {
    if selected {
        status_color(status).hsla()
    } else {
        status_color(status).alpha(0.34)
    }
}

pub const fn status_pill_label(status: PlanNodeStatus) -> &'static str {
    match status {
        PlanNodeStatus::Running => "running",
        PlanNodeStatus::Ready => "ready",
        PlanNodeStatus::Pending => "pending",
        PlanNodeStatus::Blocked => "blocked",
        PlanNodeStatus::Failed => "failed",
        PlanNodeStatus::Done => "done",
    }
}

pub const fn status_fill(status: PlanNodeStatus) -> Token {
    match status {
        PlanNodeStatus::Running => theme::STATUS_POSITIVE,
        PlanNodeStatus::Ready => theme::STATUS_BLUE,
        PlanNodeStatus::Pending => theme::RAISED,
        PlanNodeStatus::Blocked => theme::STATUS_WARN,
        PlanNodeStatus::Failed => theme::STATUS_RED,
        PlanNodeStatus::Done => DONE_FILL,
    }
}

pub const fn status_icon_name(status: PlanNodeStatus) -> &'static str {
    match status {
        PlanNodeStatus::Running => icons::LOADER,
        PlanNodeStatus::Ready => icons::PLAY,
        PlanNodeStatus::Pending => icons::PAUSE,
        PlanNodeStatus::Blocked => icons::DIAMOND_PLUS,
        PlanNodeStatus::Failed => icons::CIRCLE_X,
        PlanNodeStatus::Done => icons::CIRCLE_CHECK,
    }
}

pub const fn kind_color(kind: PlanNodeKind) -> Token {
    match kind {
        PlanNodeKind::Seam => Token(0xC3ACFF),
        PlanNodeKind::Lane => Token(0x7CC4F4),
        PlanNodeKind::Build => Token(0xD4D4DC),
        PlanNodeKind::Review => Token(0xAD8DFD),
        PlanNodeKind::Decision => Token(0xF0A85B),
        PlanNodeKind::Hotfix => Token(0xF89CA8),
        PlanNodeKind::Milestone => Token(0xE5A93B),
        PlanNodeKind::Step => Token(0x8E8E98),
    }
}

pub const fn kind_fill(kind: PlanNodeKind) -> Token {
    match kind {
        PlanNodeKind::Seam | PlanNodeKind::Review => theme::STATUS_PURPLE,
        PlanNodeKind::Lane => theme::STATUS_BLUE,
        PlanNodeKind::Decision | PlanNodeKind::Milestone => theme::STATUS_WARN,
        PlanNodeKind::Hotfix => theme::STATUS_RED,
        PlanNodeKind::Build | PlanNodeKind::Step => theme::RAISED,
    }
}

pub const fn kind_icon_name(kind: PlanNodeKind) -> &'static str {
    match kind {
        PlanNodeKind::Seam => icons::GIT_FORK,
        PlanNodeKind::Lane => icons::WORKFLOW,
        PlanNodeKind::Build => icons::CODE_XML,
        PlanNodeKind::Review => icons::SCAN_EYE,
        PlanNodeKind::Decision => icons::DIAMOND_PLUS,
        PlanNodeKind::Hotfix => icons::ZAP,
        PlanNodeKind::Milestone => icons::FLAG,
        PlanNodeKind::Step => icons::LIST_CHECKS,
    }
}

pub const fn edge_token(kind: PlanEdgeKind) -> Token {
    match kind {
        PlanEdgeKind::Satisfied => DONE_COLOR,
        PlanEdgeKind::Live => Token(0x72E0B0),
        PlanEdgeKind::Waiting => Token(0x93BBFF),
        PlanEdgeKind::Blocked => Token(0xFFCA6A),
        PlanEdgeKind::Failed => Token(0xFF9292),
        PlanEdgeKind::Transitive => TRANSITIVE_COLOR,
    }
}

/// Edge stroke colour as an `Hsla`, so painters can scale `a` for dimmed or bridged edges.
pub fn edge_color(kind: PlanEdgeKind) -> Hsla {
    edge_token(kind).hsla()
}

/// Everything a card, pill or minimap swatch needs to render one status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusStyle {
    pub accent: Token,
    pub fill: Token,
    pub icon: &'static str,
    pub label: &'static str,
}

pub const fn status_style(status: PlanNodeStatus) -> StatusStyle {
    StatusStyle {
        accent: status_color(status),
        fill: status_fill(status),
        icon: status_icon_name(status),
        label: match status {
            PlanNodeStatus::Failed => "Failed",
            PlanNodeStatus::Blocked => "Blocked",
            PlanNodeStatus::Running => "Running",
            PlanNodeStatus::Ready => "Ready",
            PlanNodeStatus::Pending => "Pending",
            PlanNodeStatus::Done => "Done",
        },
    }
}

/// Everything a card or pill needs to render one node kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindStyle {
    pub fg: Token,
    pub fill: Token,
    pub icon: &'static str,
}

pub const fn kind_style(kind: PlanNodeKind) -> KindStyle {
    KindStyle {
        fg: kind_color(kind),
        fill: kind_fill(kind),
        icon: kind_icon_name(kind),
    }
}
/// `(label, text colour, fill)` for a finding severity (`P0`, `P1`, `P2`, anything else is info).
pub fn severity_style(severity: &str) -> (&'static str, Token, Token) {
    match severity.trim().to_ascii_lowercase().as_str() {
        "p0" => (
            "P0",
            status_color(PlanNodeStatus::Failed),
            theme::STATUS_RED,
        ),
        "p1" => (
            "P1",
            status_color(PlanNodeStatus::Blocked),
            theme::STATUS_WARN,
        ),
        "p2" => (
            "P2",
            status_color(PlanNodeStatus::Ready),
            theme::STATUS_BLUE,
        ),
        _ => ("info", theme::MUTED, theme::RAISED),
    }
}

/// `(text colour, fill)` for a finding or decision workflow status.
pub fn workflow_status_style(status: &str) -> (Token, Token) {
    match status.trim().to_ascii_lowercase().as_str() {
        "open" | "pending" => (status_color(PlanNodeStatus::Blocked), theme::STATUS_WARN),
        "assigned" | "in_progress" | "in-progress" => {
            (status_color(PlanNodeStatus::Ready), theme::STATUS_BLUE)
        }
        "resolved" | "closed" | "done" | "answered" | "fixed" => (DONE_COLOR, DONE_FILL),
        _ => (theme::MUTED, theme::RAISED),
    }
}

/// Whether a finding status still needs attention.
pub fn finding_is_open(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "open" | "assigned"
    )
}

/// Whether a decision is still awaiting an answer.
pub fn decision_is_pending(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("pending")
}

/// Status glyph; `Running` spins through [`components::running_icon`].
pub fn status_icon(id: impl Into<ElementId>, status: PlanNodeStatus, size_px: f32) -> AnyElement {
    let color = status_color(status);
    if status == PlanNodeStatus::Running {
        components::any(components::running_icon(id, size_px, color))
    } else {
        components::any(components::icon(status_icon_name(status), size_px, color))
    }
}

/// Generic rounded pill: `fill` background, 1px tinted border, `text` label.
pub fn pill(label: impl Into<gpui::SharedString>, text: Token, fill: Token, bump: f32) -> Div {
    pill_shell(text, fill, bump).child(label.into())
}

/// A pill without content, for callers that add an icon and a label themselves.
fn pill_shell(text: Token, fill: Token, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(4.0))
        .h(px(18.0))
        .px(px(6.0))
        .rounded_full()
        .bg(fill)
        .border_1()
        .border_color(text.alpha(0.35))
        .font_family(theme::FONT_SANS)
        .text_size(px(theme::size::TRAY_LABEL + bump - 1.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(text)
}

/// Monospaced pill for ids, revisions and short SHAs.
pub fn mono_pill(label: impl Into<gpui::SharedString>, text: Token, fill: Token, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .h(px(18.0))
        .px(px(6.0))
        .rounded(px(5.0))
        .bg(fill)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .font_family(theme::FONT_MONO)
        .text_size(px(theme::size::MONO_COUNTER + bump - 0.5))
        .text_color(text)
        .child(label.into())
}

/// Status pill: tinted fill, status colour glyph and label.
pub fn status_pill(status: PlanNodeStatus, bump: f32) -> Div {
    let look = status_style(status);
    pill_shell(look.accent, look.fill, bump)
        .gap(px(4.0))
        .child(components::icon(look.icon, 10.0, look.accent))
        .child(look.label)
}

/// Kind pill: icon plus kind label.
pub fn kind_pill(kind: PlanNodeKind, bump: f32) -> Div {
    let look = kind_style(kind);
    pill_shell(look.fg, look.fill, bump)
        .child(components::icon(look.icon, 10.0, look.fg))
        .child(kind.label())
}

/// Amber `Review pending` badge.
pub fn review_pending_pill(bump: f32) -> Div {
    pill(
        "Review pending",
        status_color(PlanNodeStatus::Blocked),
        theme::STATUS_WARN,
        bump,
    )
}

/// Severity pill (`P0`, `P1`, `P2`, `info`).
pub fn severity_pill(severity: &str, bump: f32) -> Div {
    let (label, text, fill) = severity_style(severity);
    pill(label, text, fill, bump)
}

/// Finding or decision workflow status pill.
pub fn workflow_pill(status: &str, bump: f32) -> Div {
    let (text, fill) = workflow_status_style(status);
    pill(status.to_owned(), text, fill, bump)
}

/// A small coloured dot used in front of counters and chips.
pub fn dot(color: Token) -> Div {
    div().flex_none().size(px(7.0)).rounded_full().bg(color)
}

/// Section caption inside the inspector and findings view.
pub fn caption(text: impl Into<gpui::SharedString>, bump: f32) -> Div {
    components::section_label(text).text_size(px(theme::size::SECTION + bump))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_referenced_icon_ships_in_the_asset_bundle() {
        use gpui::AssetSource;

        let assets = crate::AkortAssets;
        for name in icons::ALL {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing plan icon: {path}"
            );
        }
        for status in PlanNodeStatus::ALL.iter().copied() {
            assert!(icons::ALL.contains(&status_icon_name(status)));
        }
        for kind in PlanNodeKind::ALL.iter().copied() {
            assert!(icons::ALL.contains(&kind_icon_name(kind)));
        }
    }

    #[test]
    fn status_colours_are_distinct_and_match_the_contract() {
        assert_eq!(status_color(PlanNodeStatus::Running).hex(), 0x72E0B0);
        assert_eq!(status_color(PlanNodeStatus::Ready).hex(), 0x93BBFF);
        assert_eq!(status_color(PlanNodeStatus::Pending).hex(), 0xA1A1AA);
        assert_eq!(status_color(PlanNodeStatus::Blocked).hex(), 0xFFCA6A);
        assert_eq!(status_color(PlanNodeStatus::Failed).hex(), 0xFF9292);
        let mut seen = std::collections::HashSet::new();
        for status in PlanNodeStatus::ALL.iter().copied() {
            assert!(seen.insert(status_color(status).hex()), "{status:?}");
        }
    }

    #[test]
    fn severity_and_workflow_styles_classify_case_insensitively() {
        assert_eq!(severity_style("P0").0, "P0");
        assert_eq!(severity_style(" p1 ").0, "P1");
        assert_eq!(severity_style("P2").0, "P2");
        assert_eq!(severity_style("note").0, "info");
        assert!(finding_is_open("Open"));
        assert!(finding_is_open("assigned"));
        assert!(!finding_is_open("resolved"));
        assert!(decision_is_pending("PENDING"));
        assert!(!decision_is_pending("answered"));
        assert_eq!(workflow_status_style("resolved").0, DONE_COLOR);
    }
}
