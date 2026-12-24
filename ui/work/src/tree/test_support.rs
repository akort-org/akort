//! What window tests need of the tree's cards, hover and camera.

use gpui::{Context, Window};

use super::{TreeInteractionTarget, TreeViewState, display, effective_camera};
use crate::v1;
use akort_ui_kit::layout::{LayoutRects, Rect};
use akort_ui_kit::perf::Camera;
use akort_ui_session::session::DesktopSession;

/// What a card says about an agent.
#[doc(hidden)]
pub struct CardFacts {
    #[doc(hidden)]
    pub summary: String,
    #[doc(hidden)]
    pub tokens: Option<String>,
    #[doc(hidden)]
    pub progress: Option<f32>,
}

#[doc(hidden)]
pub fn card_facts(
    agent_id: &str,
    agent: &v1::Agent,
    session: &DesktopSession,
    compact: bool,
) -> CardFacts {
    let display::AgentDisplay {
        summary,
        tokens,
        progress,
        ..
    } = display::agent_display(agent_id, agent, session, compact);
    CardFacts {
        summary,
        tokens,
        progress,
    }
}

#[doc(hidden)]
pub fn wave_status_label(session: &DesktopSession, root_id: &str) -> String {
    display::wave_status_label(session, root_id)
}

/// The camera of the main window's tree.
#[doc(hidden)]
pub fn main_camera(session: &DesktopSession, layout: &LayoutRects, world: Rect) -> Camera {
    effective_camera(&TreeViewState::from_session(session), layout, world)
}

#[doc(hidden)]
pub fn handle_surface_hover(
    session: &DesktopSession,
    target: &TreeInteractionTarget,
    agent_id: &str,
    is_card: bool,
    is_hovered: bool,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    super::handle_surface_hover(session, target, agent_id, is_card, is_hovered, window, cx);
}
