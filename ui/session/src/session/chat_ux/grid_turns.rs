//! Keeps the turns of pinned panes known while a grid shows them; a pane has no chat open to do it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use akort_client::{Collection, InterestSpec};

use super::super::DesktopSession;
use crate::composer::delivery;
use crate::v1;
use akort_ui_kit::theme::AgentState;

/// A pane shows its latest lines only.
const PANE_TRANSCRIPT_ROWS: u32 = 50;

/// `None` is the main window's grid; pop-outs are named by their mission.
pub(crate) type GridSurface = Option<String>;

struct FollowedPane {
    thread_id: String,
    interest_id: String,
}

/// The transcript interests each visible grid opened.
#[derive(Default)]
pub(in crate::session) struct GridTurns {
    surfaces: RefCell<HashMap<GridSurface, Vec<FollowedPane>>>,
    /// Makes every interest ID new, so a reopened pane never reads the state of its closed one.
    opened: Cell<u64>,
}

impl DesktopSession {
    /// Follows exactly the panes `surface` shows now; unchanged panes keep their interest.
    #[doc(hidden)]
    pub fn follow_grid_turns<'a>(
        &self,
        surface: GridSurface,
        panes: impl Iterator<Item = (&'a str, &'a str)>,
    ) {
        let wanted: Vec<(&str, &str)> = panes
            .filter(|(_, thread_id)| !thread_id.is_empty())
            .collect();
        let mut surfaces = self.grid_turns.surfaces.borrow_mut();
        let followed = surfaces.entry(surface).or_default();
        followed.retain(|pane| {
            let kept = wanted.iter().any(|(_, thread)| *thread == pane.thread_id);
            if !kept {
                self.close_turn_interest(&pane.interest_id);
            }
            kept
        });
        for (agent_id, thread_id) in wanted {
            if followed.iter().any(|pane| pane.thread_id == thread_id) {
                continue;
            }
            let opened = self.grid_turns.opened.get() + 1;
            self.grid_turns.opened.set(opened);
            let id = format!("grid-{opened}-transcript");
            self.store.open_interest(InterestSpec {
                interest_id: id.clone(),
                collection: Collection::Transcript,
                target: v1::Target {
                    mission_id: self.snapshot.agent_mission(agent_id),
                    thread_id: Some(thread_id.to_owned()),
                    ..Default::default()
                },
                filter: String::new(),
                page_size: PANE_TRANSCRIPT_ROWS,
            });
            self.turns.cover(&self.store, &id, thread_id);
            followed.push(FollowedPane {
                thread_id: thread_id.to_owned(),
                interest_id: id,
            });
        }
    }

    #[doc(hidden)]
    pub fn release_grid_turns(&self, surface: &GridSurface) {
        let released = self.grid_turns.surfaces.borrow_mut().remove(surface);
        for pane in released.into_iter().flatten() {
            self.close_turn_interest(&pane.interest_id);
        }
    }

    fn close_turn_interest(&self, id: &str) {
        self.turns.uncover(id);
        self.store.close_interest(id);
    }

    /// Why a pane cannot steer its agent now; `None` when the turn to steer is known.
    #[doc(hidden)]
    pub fn pane_steer_block(&self, agent_id: &str, thread_id: &str) -> Option<&'static str> {
        match self.agent(agent_id).and_then(Self::agent_state) {
            Some(AgentState::Running | AgentState::Waiting | AgentState::NeedsYou) => self
                .known_turn(thread_id)
                .is_none()
                .then_some(delivery::TURN_LOADING),
            _ => Some(delivery::NO_TURN),
        }
    }
}
